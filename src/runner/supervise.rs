use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::fd::AsFd;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

use crate::model::{BuildError, ErrorCode};
use crate::profile::JobLimits;

use super::image::Runtime;
use super::{Cancellation, runner_error, storage_error};

const CONTROL_BUDGET: Duration = Duration::from_secs(5);
const SCOPE_SCRIPT: &str = include_str!("scope.sh");

pub(super) struct Stream {
    pub(super) data: Vec<u8>,
    pub(super) truncated: bool,
    done: bool,
    limit: usize,
    hash: Option<(Sha256, u64)>,
}

impl Stream {
    fn new(limit: usize) -> Self {
        Self {
            data: Vec::new(),
            truncated: false,
            done: false,
            limit,
            hash: None,
        }
    }

    pub(super) fn digest(self) -> Option<([u8; 32], u64)> {
        self.hash
            .map(|(hash, bytes)| (hash.finalize().into(), bytes))
    }

    fn drain(&mut self, input: &mut impl Read) -> io::Result<bool> {
        let mut buffer = [0; 32 * 1024];
        let mut progressed = false;
        // Check the deadline even when a stream remains continuously readable.
        for _ in 0..4 {
            if self.done {
                break;
            }
            match input.read(&mut buffer) {
                Ok(0) => self.done = true,
                Ok(n) => {
                    progressed = true;
                    if let Some((hash, bytes)) = &mut self.hash {
                        hash.update(&buffer[..n]);
                        *bytes += n as u64;
                    } else {
                        let keep = (self.limit - self.data.len()).min(n);
                        self.data.extend_from_slice(&buffer[..keep]);
                        self.truncated |= keep < n;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(progressed)
    }
}

pub(super) enum Stop {
    Exited(ExitStatus),
    Deadline,
    Cancelled,
}

pub(super) struct Captured {
    pub(super) stop: Stop,
    pub(super) stdout: Stream,
    pub(super) stderr: Stream,
}

pub(super) fn capture(
    command: &mut Command,
    deadline: Instant,
    cancellation: &Cancellation,
    stdout_cap: usize,
    stderr_cap: usize,
    abort: Option<&mut dyn FnMut()>,
    mut tick: impl FnMut(),
) -> Result<Captured, BuildError> {
    capture_stream(
        command.stdin(Stdio::null()),
        deadline,
        cancellation,
        Stream::new(stdout_cap),
        stderr_cap,
        abort,
        |_| tick(),
    )
}

pub(super) fn hash_stdout(
    command: &mut Command,
    deadline: Instant,
    cancellation: &Cancellation,
) -> Result<Captured, BuildError> {
    let mut stdout = Stream::new(0);
    stdout.hash = Some((Sha256::new(), 0));
    capture_stream(
        command.stdin(Stdio::null()),
        deadline,
        cancellation,
        stdout,
        8192,
        None,
        |_| {},
    )
}

fn capture_stream(
    command: &mut Command,
    deadline: Instant,
    cancellation: &Cancellation,
    mut stdout: Stream,
    stderr_cap: usize,
    mut abort: Option<&mut dyn FnMut()>,
    mut tick: impl FnMut(&[u8]),
) -> Result<Captured, BuildError> {
    cancellation.check()?;
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(storage_error)?;
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");
    let mut stderr = Stream::new(stderr_cap);
    if stdout.hash.is_some() {
        // Let tar read ahead while the parent hashes the full archive stream.
        // Restricted hosts may keep the default pipe size.
        let _ = rustix::pipe::fcntl_setpipe_size(&stdout_pipe, 1024 * 1024);
    }

    let outcome: io::Result<Stop> = (|| {
        nonblocking(&stdout_pipe)?;
        nonblocking(&stderr_pipe)?;
        loop {
            let progressed = stdout.drain(&mut stdout_pipe)? | stderr.drain(&mut stderr_pipe)?;
            tick(&stdout.data);
            if cancellation.is_cancelled() {
                return Ok(Stop::Cancelled);
            }
            if Instant::now() >= deadline {
                return Ok(Stop::Deadline);
            }
            if let Some(status) = child.try_wait()?
                && stdout.done
                && stderr.done
            {
                return Ok(Stop::Exited(status));
            }
            if !progressed {
                // Wake as soon as either pipe can be drained. Keep the wait
                // short even if the child has no output so cancellation and
                // the scope's resource counters are still checked.
                let timeout = Some(&Timespec {
                    tv_sec: 0,
                    tv_nsec: 5_000_000,
                });
                let ready = match (stdout.done, stderr.done) {
                    (false, false) => poll(
                        &mut [
                            PollFd::new(&stdout_pipe, PollFlags::IN),
                            PollFd::new(&stderr_pipe, PollFlags::IN),
                        ],
                        timeout,
                    ),
                    (false, true) => poll(&mut [PollFd::new(&stdout_pipe, PollFlags::IN)], timeout),
                    (true, false) => poll(&mut [PollFd::new(&stderr_pipe, PollFlags::IN)], timeout),
                    (true, true) => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                };
                match ready {
                    Ok(_) | Err(rustix::io::Errno::INTR) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
    })();
    if !matches!(outcome, Ok(Stop::Exited(_))) {
        if let Some(stop_scope) = abort.as_mut() {
            stop_scope();
        }
        let _ = child.kill();
        child.wait().map_err(storage_error)?;
    }
    Ok(Captured {
        stop: outcome.map_err(storage_error)?,
        stdout,
        stderr,
    })
}

fn nonblocking(fd: impl AsFd) -> io::Result<()> {
    let flags = fcntl_getfl(&fd)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK)?;
    Ok(())
}

pub(super) struct JobResult {
    pub(super) captured: Captured,
    pub(super) oom: bool,
    pub(super) task_limit: bool,
}

pub(super) struct Job<'a> {
    pub(super) runtime: &'a Runtime,
    pub(super) bundle: &'a Path,
    pub(super) unit: &'a str,
    pub(super) limits: JobLimits,
}

impl Job<'_> {
    fn command(&self, deadline: Instant) -> Command {
        let state = self.bundle.join("state");
        let scope_file = self.bundle.join("scope");
        let unit = format!("{}.scope", self.unit);
        let mut runsc = self.runtime.command(&state);
        runsc
            .args(["run", "--bundle"])
            .arg(self.bundle)
            .arg(self.unit);
        let mut command = host_command("/usr/bin/systemd-run");
        // The extra host tasks cover Go threads and shim processes. The OCI
        // RLIMIT_NPROC applies the separate, lower guest process budget.
        let host_tasks = self.limits.processes + 96;
        let watchdog_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            + 1000;
        command
            .args(["--user", "--scope", "--quiet"])
            .arg(format!("--unit={unit}"))
            .args(["-p", "CPUQuotaPeriodSec=100ms"])
            .arg("-p")
            .arg(format!("CPUQuota={}%", self.limits.cpus * 100))
            .arg("-p")
            .arg(format!("MemoryMax={}", self.limits.memory_bytes))
            .arg("-p")
            .arg("MemorySwapMax=0")
            .arg("-p")
            .arg(format!("TasksMax={host_tasks}"))
            .args([
                "-p",
                "KillMode=control-group",
                "-p",
                "TimeoutStopSec=75ms",
                "-p",
            ])
            .arg(format!("RuntimeMaxSec={watchdog_ms}ms"))
            .args(["--", "/bin/sh", "-ec", SCOPE_SCRIPT, "hlatex-scope", &unit])
            .arg((self.limits.cpus * 100_000).to_string())
            .arg(self.limits.memory_bytes.to_string())
            .arg(host_tasks.to_string())
            .arg(&scope_file)
            .arg(runsc.get_program())
            .args(runsc.get_args());
        command
    }

    pub(super) fn run(
        &self,
        deadline: Instant,
        cancellation: &Cancellation,
        (stdout_cap, mut observe): (usize, Option<super::OutputObserver<'_>>),
        stderr_cap: usize,
        stdin: Stdio,
    ) -> Result<JobResult, BuildError> {
        let state = self.bundle.join("state");
        let scope_file = self.bundle.join("scope");
        let unit = format!("{}.scope", self.unit);
        let mut command = self.command(deadline);
        let mut cgroup = None;
        let mut oom = false;
        let mut task_limit = false;
        let mut cpu_us = 0u64;
        let mut memory_peak = 0u64;
        let mut sampled = false;
        let mut stop_scope = || {
            let _ = systemctl("stop", &unit);
        };
        let outcome = capture_stream(
            command.stdin(stdin),
            deadline,
            cancellation,
            Stream::new(stdout_cap),
            stderr_cap,
            Some(&mut stop_scope),
            |stdout| {
                if let Some(observe) = &mut observe {
                    observe(stdout);
                }
                if cgroup.is_none() {
                    cgroup = scope_path(&scope_file, &unit);
                }
                if let Some(path) = &cgroup {
                    oom |= exceeded(path, "memory.events", "oom_kill");
                    task_limit |= exceeded(path, "pids.events", "max");
                    if let Some(value) = counter(path, "cpu.stat", "usage_usec") {
                        sampled = true;
                        cpu_us = cpu_us.max(value);
                    }
                    if let Ok(peak) = fs::read_to_string(path.join("memory.peak"))
                        && let Ok(value) = peak.trim().parse::<u64>()
                    {
                        memory_peak = memory_peak.max(value);
                    }
                }
            },
        );
        if cgroup.is_none() {
            cgroup = scope_path(&scope_file, &unit);
        }
        cancellation.record_scope(cpu_us, memory_peak, sampled);
        // A successful runsc run normally tears itself down. Keep the same
        // confirmation checks and skip the forced stop and delete if they pass.
        let exited_cleanly = outcome.as_ref().is_ok_and(succeeded);
        if !(exited_cleanly
            && cgroup.as_deref().is_some_and(scope_empty)
            && self.sandbox_empty(&state))
        {
            self.finish(&state, &unit, cgroup.as_deref())?;
        }
        let captured = outcome?;
        if cgroup.is_none() && matches!(captured.stop, Stop::Exited(_)) {
            return Err(runner_error(
                ErrorCode::IsolationUnavailable,
                format!(
                    "systemd did not start a scope with the required limits: {}",
                    String::from_utf8_lossy(&captured.stderr.data),
                ),
            ));
        }
        Ok(JobResult {
            captured,
            oom,
            task_limit,
        })
    }

    fn finish(&self, state: &Path, unit: &str, cgroup: Option<&Path>) -> Result<(), BuildError> {
        let _ = systemctl("stop", unit);
        if state.try_exists().unwrap_or(true) {
            let mut remove = self.runtime.command(state);
            remove.args(["delete", "--force", self.unit]);
            let _ = control(&mut remove);
        }
        if !self.sandbox_empty(state) {
            return Err(runner_error(
                ErrorCode::CleanupFailed,
                "could not confirm gVisor sandbox removal",
            ));
        }
        if cgroup.is_some_and(|path| !scope_empty(path)) {
            return Err(runner_error(
                ErrorCode::CleanupFailed,
                "job cgroup teardown could not be confirmed",
            ));
        }
        Ok(())
    }

    fn sandbox_empty(&self, state: &Path) -> bool {
        match fs::read_dir(state) {
            Ok(mut entries) => {
                if entries.next().is_none() {
                    return true;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return true,
            Err(_) => return false,
        }
        let mut list = self.runtime.command(state);
        list.args(["list", "--format=json"]);
        control(&mut list).ok().is_some_and(|result| {
            succeeded(&result)
                && serde_json::from_slice::<Option<Vec<serde_json::Value>>>(&result.stdout.data)
                    .ok()
                    .is_some_and(|items| items.is_none_or(|items| items.is_empty()))
        })
    }
}

/// A checked scope kept open across short, individually bounded requests.
pub(super) struct Resident {
    runtime: Arc<Runtime>,
    work: Option<TempDir>,
    limits: JobLimits,
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    diagnostics: ChildStderr,
    diagnostics_open: bool,
    diagnostic_tail: Vec<u8>,
    request: Option<Cancellation>,
}

impl Resident {
    pub(super) fn start(
        runtime: Arc<Runtime>,
        work: TempDir,
        limits: JobLimits,
    ) -> Result<Self, BuildError> {
        let mut child = Job {
            runtime: &runtime,
            bundle: work.path(),
            unit: bundle_name(work.path()),
            limits,
        }
        .command(Instant::now() + Duration::from_secs(120))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(storage_error)?;
        let input = child.stdin.take().expect("resident stdin");
        let output = child.stdout.take().expect("resident stdout");
        let diagnostics = child.stderr.take().expect("resident stderr");
        let resident = Self {
            runtime,
            work: Some(work),
            limits,
            child,
            input: Some(input),
            output: BufReader::with_capacity(64 * 1024, output),
            diagnostics,
            diagnostics_open: true,
            diagnostic_tail: Vec::new(),
            request: None,
        };
        nonblocking(resident.input.as_ref().expect("resident stdin")).map_err(storage_error)?;
        nonblocking(resident.output.get_ref()).map_err(storage_error)?;
        nonblocking(&resident.diagnostics).map_err(storage_error)?;
        Ok(resident)
    }

    pub(super) fn send(
        &mut self,
        mut bytes: &[u8],
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<(), BuildError> {
        while !bytes.is_empty() {
            resident_deadline(deadline, cancellation)?;
            self.drain_diagnostics();
            let mut input = self.input.as_ref().expect("resident stdin");
            match input.write(bytes) {
                Ok(n) if n > 0 => bytes = &bytes[n..],
                Ok(_) => return Err(self.pipe_closed()),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.wait_io(input.as_fd(), PollFlags::OUT, deadline)?;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(storage_error(error)),
            }
        }
        Ok(())
    }

    pub(super) fn read(
        &mut self,
        mut bytes: &mut [u8],
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<(), BuildError> {
        while !bytes.is_empty() {
            resident_deadline(deadline, cancellation)?;
            self.signal_superseded()?;
            self.drain_diagnostics();
            match self.output.read(bytes) {
                Ok(0) => return Err(self.pipe_closed()),
                Ok(n) => bytes = &mut bytes[n..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    self.wait_io(self.output.get_ref().as_fd(), PollFlags::IN, deadline)?;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(storage_error(error)),
            }
        }
        Ok(())
    }

    pub(super) fn observe_request(&mut self, request: Option<&Cancellation>) {
        self.request = request.cloned();
    }

    pub(super) fn trace_checkpoint_timings(&mut self) {
        if !crate::timing::enabled() {
            return;
        }
        self.drain_diagnostics();
        let tail = String::from_utf8_lossy(&self.diagnostic_tail);
        if let Some((tex, raster)) = tail.lines().rev().find_map(|line| {
            let (tex, raster) = line
                .strip_prefix("HLATEX timings tex=")?
                .split_once(" render=")?;
            Some((tex.parse::<u32>().ok()?, raster.parse::<u32>().ok()?))
        }) {
            crate::timing::milliseconds("checkpoint.guest_tex", f64::from(tex));
            crate::timing::milliseconds("checkpoint.guest_raster", f64::from(raster));
        }
        self.diagnostic_tail.clear();
    }

    fn signal_superseded(&mut self) -> Result<(), BuildError> {
        if !self
            .request
            .as_ref()
            .is_some_and(Cancellation::is_cancelled)
        {
            return Ok(());
        }
        // The entire control word fits in one atomic pipe write. Retry a busy
        // pipe on the next read iteration without delaying frame consumption.
        let mut input = self.input.as_ref().expect("resident stdin");
        match input.write(&0_u32.to_ne_bytes()) {
            Ok(4) => self.request = None,
            Ok(_) => return Err(self.pipe_closed()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(storage_error(error)),
        }
        Ok(())
    }

    fn drain_diagnostics(&mut self) {
        if !self.diagnostics_open {
            return;
        }
        let mut chunk = [0; 4096];
        for _ in 0..4 {
            let Ok(size) = self.diagnostics.read(&mut chunk) else {
                break;
            };
            if size == 0 {
                self.diagnostics_open = false;
                break;
            }
            let keep = self
                .diagnostic_tail
                .len()
                .saturating_add(size)
                .saturating_sub(chunk.len());
            self.diagnostic_tail.drain(..keep);
            self.diagnostic_tail.extend_from_slice(&chunk[..size]);
        }
    }

    fn wait_io(
        &self,
        fd: std::os::fd::BorrowedFd<'_>,
        interest: PollFlags,
        deadline: Instant,
    ) -> Result<(), BuildError> {
        let mut fds = [
            PollFd::from_borrowed_fd(fd, interest),
            PollFd::new(&self.diagnostics, PollFlags::IN),
        ];
        let count = if self.diagnostics_open { 2 } else { 1 };
        // A bounded poll also checks the cancellation flag while the worker is quiet.
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(10));
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: i64::from(wait.subsec_nanos()),
        };
        match poll(&mut fds[..count], Some(&timeout)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
            Err(error) => Err(storage_error(io::Error::from(error))),
        }
    }

    fn pipe_closed(&mut self) -> BuildError {
        self.drain_diagnostics();
        let tail = String::from_utf8_lossy(&self.diagnostic_tail);
        let detail = tail
            .lines()
            .rev()
            .take(6)
            .find(|line| {
                line.starts_with("HLATEX checkpoint")
                    || line.contains("Permission denied")
                    || line.contains("fatal")
            })
            .or_else(|| tail.lines().rev().find(|line| !line.trim().is_empty()));
        runner_error(
            ErrorCode::SandboxFailed,
            detail.map_or_else(
                || "checkpoint worker closed its protocol pipe".to_owned(),
                |line| {
                    format!(
                        "checkpoint worker closed its protocol pipe: {}",
                        line.chars().take(320).collect::<String>()
                    )
                },
            ),
        )
    }
}

impl Drop for Resident {
    fn drop(&mut self) {
        self.input.take();
        let work = self.work.take().expect("resident bundle");
        let job = Job {
            runtime: &self.runtime,
            bundle: work.path(),
            unit: bundle_name(work.path()),
            limits: self.limits,
        };
        let unit = format!("{}.scope", job.unit);
        let cgroup = scope_path(&work.path().join("scope"), &unit);
        if job
            .finish(&work.path().join("state"), &unit, cgroup.as_deref())
            .is_err()
        {
            self.runtime.preserve();
            let _ = work.keep();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn bundle_name(path: &Path) -> &str {
    path.file_name()
        .and_then(|name| name.to_str())
        .expect("generated bundle name")
}

fn resident_deadline(deadline: Instant, cancellation: &Cancellation) -> Result<(), BuildError> {
    cancellation.check()?;
    if Instant::now() >= deadline {
        return Err(runner_error(
            ErrorCode::TimeLimit,
            "checkpoint request deadline reached",
        ));
    }
    Ok(())
}

pub(super) fn recover_jobs(jobs: &Path) -> Result<(), BuildError> {
    let mut stale = Vec::new();
    for path in fs::read_dir(jobs).map_err(storage_error)? {
        let entry = path.map_err(storage_error)?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| {
            runner_error(ErrorCode::CleanupFailed, "invalid private job directory")
        })?;
        let kind = [
            "hlatex-pass-",
            "hlatex-source-",
            "hlatex-helper-",
            "hlatex-pdf-",
            "hlatex-page-input-",
            "hlatex-checkpoint-",
            "hlatex-texyon-",
            "hlatex-runtime-",
        ]
        .into_iter()
        .find(|prefix| {
            name.strip_prefix(prefix).is_some_and(|suffix| {
                suffix.len() == 6 && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            })
        });
        if !entry.file_type().map_err(storage_error)?.is_dir() || kind.is_none() {
            return Err(runner_error(
                ErrorCode::CleanupFailed,
                "unexpected entry in private job directory",
            ));
        }
        if kind != Some("hlatex-runtime-") && entry.path().join("config.json").is_file() {
            let unit = format!("{name}.scope");
            let stopped = systemctl("stop", &unit)?;
            if !succeeded(&stopped)
                && !String::from_utf8_lossy(&stopped.stderr.data).contains("not loaded")
            {
                return Err(runner_error(
                    ErrorCode::CleanupFailed,
                    "could not stop a scope left by the previous daemon",
                ));
            }
            if let Some(path) = scope_path(&entry.path().join("scope"), &unit) {
                match fs::read_to_string(path.join("cgroup.events")) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Ok(events) if events.lines().any(|line| line == "populated 0") => {}
                    _ => {
                        return Err(runner_error(
                            ErrorCode::CleanupFailed,
                            "previous daemon still has a live sandbox scope",
                        ));
                    }
                }
            }
        }
        stale.push(entry.path());
    }
    for path in stale {
        fs::remove_dir_all(path).map_err(storage_error)?;
    }
    Ok(())
}

fn counter(scope: &Path, file: &str, counter: &str) -> Option<u64> {
    let events = fs::read_to_string(scope.join(file)).ok()?;
    events
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find_map(|(name, count)| (name == counter).then(|| count.parse().ok()).flatten())
}

fn exceeded(scope: &Path, file: &str, name: &str) -> bool {
    counter(scope, file, name).is_some_and(|count| count > 0)
}

fn scope_empty(scope: &Path) -> bool {
    match fs::read_to_string(scope.join("cgroup.events")) {
        Err(error) => error.kind() == io::ErrorKind::NotFound,
        Ok(events) => events.lines().any(|line| line == "populated 0"),
    }
}

fn scope_path(file: &Path, unit: &str) -> Option<PathBuf> {
    let text = fs::read_to_string(file).ok()?;
    let path = Path::new(text.strip_suffix('\n')?);
    if path.file_name()? != unit
        || !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        return None;
    }
    Some(Path::new("/sys/fs/cgroup").join(path.strip_prefix("/").ok()?))
}

fn systemctl(operation: &str, unit: &str) -> Result<Captured, BuildError> {
    control(host_command("/usr/bin/systemctl").args(["--user", operation, unit]))
}

fn succeeded(output: &Captured) -> bool {
    matches!(&output.stop, Stop::Exited(status) if status.success()) && !output.stdout.truncated
}

fn control(command: &mut Command) -> Result<Captured, BuildError> {
    capture(
        command,
        Instant::now() + CONTROL_BUDGET,
        &Cancellation::default(),
        8192,
        8192,
        None,
        || {},
    )
}

fn host_command(program: &str) -> Command {
    let user = rustix::process::geteuid().as_raw();
    let runtime_dir = format!("/run/user/{user}");
    let mut command = Command::new(program);
    command
        .env_clear()
        .current_dir("/")
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime_dir}/bus"),
        )
        .env("GOMAXPROCS", "2");
    command
}
