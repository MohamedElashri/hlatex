use std::env;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::fs::{self as unix, CWD, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;
use serde::Serialize;

use crate::fs::{directory, read_regular};
use crate::model::{BuildError, ErrorCode, Sha256Digest, Stage};
use crate::profile::{LIMITS, Limits, Profile};

const FINGERPRINT_LIMIT: u64 = 64 * 1024 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Serialize)]
pub struct DoctorReport<'a> {
    pub profile: &'a str,
    pub profile_sha256: Sha256Digest,
    pub expected_image: &'a str,
    pub platform: &'a str,
    pub limits: Limits,
    pub runtime: RuntimeReport,
    pub isolation: IsolationReport<'a>,
    pub ready: bool,
}

#[derive(Debug, Serialize)]
pub struct RuntimeReport {
    pub root: Option<String>,
    pub files: Vec<Check>,
    pub error: Option<BuildError>,
}

#[derive(Debug, Serialize)]
pub struct IsolationReport<'a> {
    pub backend: &'a str,
    pub platform: &'a str,
    pub release: &'a str,
    pub checks: Vec<Check>,
}

#[derive(Debug, Serialize)]
pub struct Check {
    pub name: String,
    pub status: CheckStatus,
    pub expected_sha256: Option<Sha256Digest>,
    pub actual_sha256: Option<Sha256Digest>,
    pub error: Option<BuildError>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ready,
    Missing,
    Incompatible,
    Unavailable,
    NotChecked,
}

impl DoctorReport<'_> {
    pub fn exit_code(&self) -> u8 {
        if self.ready { 0 } else { 3 }
    }
}

pub fn inspect<'a>(
    profile: &'a Profile,
    runtime_root: Option<&Path>,
    runsc: Option<&Path>,
) -> DoctorReport<'a> {
    let runtime = inspect_runtime(profile, runtime_root);
    let isolation = inspect_isolation(profile, runsc);
    let ready = runtime.error.is_none()
        && runtime
            .files
            .iter()
            .all(|check| check.status == CheckStatus::Ready)
        && isolation
            .checks
            .iter()
            .all(|check| check.status == CheckStatus::Ready);
    DoctorReport {
        profile: profile.id(),
        profile_sha256: profile.digest(),
        expected_image: profile.image_manifest(),
        platform: profile.platform(),
        limits: LIMITS,
        runtime,
        isolation,
        ready,
    }
}

fn inspect_runtime(profile: &Profile, root: Option<&Path>) -> RuntimeReport {
    let opened = match root {
        Some(path) => directory(path).map_err(|error| {
            diagnostic(
                ErrorCode::RuntimeNotConfigured,
                format!("cannot open the runtime root directory: {error}"),
            )
        }),
        None => Err(diagnostic(
            ErrorCode::RuntimeNotConfigured,
            "provide --runtime-root with the unpacked pinned image",
        )),
    };
    let files = profile
        .files()
        .iter()
        .copied()
        .map(|path| {
            let expected = profile.runtime_digest(path);
            match &opened {
                Ok(directory) => check_file(
                    path,
                    expected,
                    path != profile.format_path(),
                    false,
                    open_runtime_file(directory, path),
                ),
                Err(_) => Check {
                    name: path.into(),
                    status: CheckStatus::NotChecked,
                    expected_sha256: Some(expected),
                    actual_sha256: None,
                    error: None,
                },
            }
        })
        .collect();
    RuntimeReport {
        root: root.map(|path| path.display().to_string()),
        files,
        error: opened.err(),
    }
}

fn open_runtime_file(root: &OwnedFd, path: &str) -> rustix::io::Result<OwnedFd> {
    unix::openat2(
        root,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS | ResolveFlags::NO_XDEV,
    )
}

fn inspect_isolation<'a>(profile: &'a Profile, runsc: Option<&Path>) -> IsolationReport<'a> {
    let gvisor = profile.gvisor();
    let platform = capability(
        "linux/amd64",
        cfg!(target_arch = "x86_64")
            .then_some(())
            .ok_or("the pinned profile requires Linux amd64"),
    );
    let resolved = runsc.map(Path::to_owned).or_else(find_runsc);
    let runsc_check = check_file(
        "runsc",
        gvisor.runsc_sha256,
        true,
        true,
        resolved
            .as_deref()
            .map_or(Err(Errno::NOENT), open_host_file),
    );
    let mut checks = vec![platform, runsc_check];
    if let Some(binary) = resolved.and_then(|path| fs::canonicalize(path).ok()) {
        let sidecars = binary.with_file_name("gvisor-bin");
        for (name, digest) in &gvisor.sidecars {
            checks.push(check_file(
                name,
                *digest,
                true,
                true,
                open_host_file(&sidecars.join(name)),
            ));
        }
    }
    checks.push(capability("cgroup_v2", cgroup_controllers()));
    checks.push(capability(
        "user_and_network_namespaces",
        run_probe(
            "/usr/bin/unshare",
            &["--user", "--map-root-user", "--net", "--", "/usr/bin/true"],
        ),
    ));
    checks.push(capability(
        "systemd_user_scope",
        run_probe(
            "/usr/bin/systemd-run",
            &[
                "--user",
                "--scope",
                "--quiet",
                "-p",
                "CPUQuota=100%",
                "-p",
                "MemoryMax=1G",
                "-p",
                "TasksMax=64",
                "--",
                "/usr/bin/true",
            ],
        ),
    ));
    IsolationReport {
        backend: "gvisor",
        platform: &gvisor.platform,
        release: &gvisor.release,
        checks,
    }
}

fn open_host_file(path: &Path) -> rustix::io::Result<OwnedFd> {
    unix::openat2(
        CWD,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_MAGICLINKS,
    )
}

fn find_runsc() -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join("runsc"))
        .find(|candidate| candidate.is_file())
}

fn check_file(
    name: &str,
    expected: Sha256Digest,
    executable: bool,
    sandbox_tool: bool,
    handle: rustix::io::Result<OwnedFd>,
) -> Check {
    let mut check = Check {
        name: name.into(),
        status: CheckStatus::Ready,
        expected_sha256: Some(expected),
        actual_sha256: None,
        error: None,
    };
    let handle = match handle {
        Ok(handle) => handle,
        Err(Errno::NOENT | Errno::NOTDIR) => {
            let missing = if executable { "tool" } else { "format" };
            let code = if sandbox_tool {
                ErrorCode::IsolationUnavailable
            } else if executable {
                ErrorCode::MissingTool
            } else {
                ErrorCode::IncompatibleProfile
            };
            check.status = CheckStatus::Missing;
            check.error = Some(diagnostic(
                code,
                format!("required {missing} {name} is absent"),
            ));
            return check;
        }
        Err(error) => {
            check.status = CheckStatus::Unavailable;
            let code = if sandbox_tool {
                ErrorCode::IsolationUnavailable
            } else {
                ErrorCode::IncompatibleProfile
            };
            check.error = Some(diagnostic(code, format!("cannot inspect {name}: {error}")));
            return check;
        }
    };
    let fingerprint = (|| {
        let stat = unix::fstat(&handle).map_err(std::io::Error::from)?;
        if executable && stat.st_mode & 0o111 == 0 {
            return Err(std::io::Error::other("executable permissions are absent"));
        }
        let file = read_regular(&handle).map_err(std::io::Error::from)?;
        Sha256Digest::read_bounded(file, FINGERPRINT_LIMIT)
    })();
    let detail = match fingerprint {
        Ok(actual) => {
            check.actual_sha256 = Some(actual);
            if actual == expected {
                return check;
            }
            "SHA-256 differs from the profile lock".into()
        }
        Err(error) => error.to_string(),
    };
    check.status = CheckStatus::Incompatible;
    let code = if sandbox_tool {
        ErrorCode::IsolationUnavailable
    } else {
        ErrorCode::IncompatibleProfile
    };
    check.error = Some(diagnostic(code, format!("{name}: {detail}")));
    check
}

fn capability(name: &str, result: Result<(), &str>) -> Check {
    let error = result
        .err()
        .map(|message| diagnostic(ErrorCode::IsolationUnavailable, message));
    let status = if error.is_none() {
        CheckStatus::Ready
    } else {
        CheckStatus::Unavailable
    };
    Check {
        name: name.into(),
        status,
        expected_sha256: None,
        actual_sha256: None,
        error,
    }
}

fn cgroup_controllers() -> Result<(), &'static str> {
    let found = fs::read_to_string("/sys/fs/cgroup/cgroup.controllers")
        .map_err(|_| "cannot read cgroup v2 controllers")?;
    ["cpu", "memory", "pids"]
        .into_iter()
        .all(|name| found.split_whitespace().any(|entry| entry == name))
        .then_some(())
        .ok_or("CPU, memory or PID cgroup v2 controller is unavailable")
}

fn run_probe(program: &str, args: &[&str]) -> Result<(), &'static str> {
    let runtime_dir = format!("/run/user/{}", rustix::process::geteuid().as_raw());
    let mut child = Command::new(program)
        .args(args)
        .current_dir("/")
        .env_clear()
        .env("LC_ALL", "C")
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={runtime_dir}/bus"),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "could not launch the fixed host capability probe")?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return status
                    .success()
                    .then_some(())
                    .ok_or("host rejected the capability probe");
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("host capability probe failed to finish");
            }
        }
    }
}

fn diagnostic(code: ErrorCode, message: impl Into<String>) -> BuildError {
    BuildError::new(Stage::Doctor, code, message)
}
