use std::env;
use std::path::PathBuf;
use std::thread;

use super::*;
use crate::profile::DEFAULT_PROFILE;

fn native(profile: &Profile) -> Runner {
    let path = |name| PathBuf::from(env::var_os(name).expect("native gVisor test input required"));
    Runner::prepare(
        profile,
        &path("HLATEX_TEST_RUNTIME_ARCHIVE"),
        &path("HLATEX_TEST_RUNSC"),
        &Cancellation::default(),
    )
    .expect("prepare the locked runtime")
}

fn fixture(source: &Path, profile: &Profile, text: &str) -> Snapshot {
    fs::write(source.join("main.tex"), text).unwrap();
    Snapshot::capture(source, "main.tex", profile).unwrap()
}

#[test]
#[ignore = "requires the locked academic XeLaTeX runtime and rootless gVisor"]
fn native_xelatex_first_page_matches_the_complete_pdf() {
    let profile = Profile::resolve("tl-xe-academic-1").unwrap();
    let runner = native(&profile);
    let project = tempfile::tempdir().unwrap();
    let snapshot = fixture(
        project.path(),
        &profile,
        r"\documentclass{article}
\usepackage{fontspec}
\setmainfont{TeX Gyre Pagella}
\begin{document}
The first page contains text and \(x^2\).
\newpage
The second page is part of the complete document.
\end{document}
",
    );
    let token = Cancellation::default();
    let limits = JobLimits {
        wall_ms: 8_000,
        ..LIMITS.preview
    };
    let draft = match runner
        .initial_preview_image(&snapshot, limits, &token)
        .unwrap()
    {
        preview::PreviewImage::Png(png) => png,
        preview::PreviewImage::Rgb {
            pixels,
            width,
            height,
        } => preview::encode_rgb_image(width, height, &pixels).unwrap(),
        #[cfg(feature = "texyon-preview")]
        preview::PreviewImage::Rgba { .. } => panic!("expected a XeLaTeX raster"),
    };
    let complete = runner
        .run_pass(&snapshot, Budget::Verification, &token)
        .unwrap();
    assert_eq!(complete.pages.len(), 2);
    let pdf = complete
        .artifacts
        .iter()
        .find(|artifact| artifact.name == "pdf")
        .unwrap();
    let first = runner
        .raster_page_number(
            pdf.bytes(),
            1,
            Instant::now() + Duration::from_secs(8),
            &token,
        )
        .unwrap()
        .png;
    assert!(
        draft == first,
        "first-page pixels differ from the complete XeLaTeX PDF"
    );
    let mut resident = runner.raster_worker(pdf.bytes()).unwrap();
    for (page, expected) in [(2, None), (1, Some(first))] {
        let deadline = Instant::now() + Duration::from_secs(8);
        let expected = expected.unwrap_or_else(|| {
            runner
                .raster_page_number(pdf.bytes(), page, deadline, &token)
                .unwrap()
                .png
        });
        let actual = resident.page(page, deadline, &token).unwrap();
        assert_eq!(actual.physical_page, page);
        assert!(
            actual.png == expected,
            "resident page {page} differs from a standalone render"
        );
    }
}

#[test]
#[ignore = "requires the locked image and a host with rootless gVisor and cgroup v2"]
fn native_pass_reports_real_artifacts_and_document_errors() {
    let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
    let runner = native(&profile);
    let work = runner.job_dir("hlatex-fixture-").unwrap();
    let source = work.path();
    fs::write(source.join("chapter 1.tex"), "The square is \\(x^2\\).\n").unwrap();
    let good = fixture(
        source,
        &profile,
        r#"%&intentionally-unavailable
\documentclass{article}
\begin{document}
\immediate\write18{touch /out/disabled}
\input{"chapter 1.tex"}
\end{document}
"#,
    );
    let token = Cancellation::default();
    let report = runner.run_pass(&good, Budget::Preview, &token).unwrap();
    assert_eq!(report.pages.len(), 1);
    assert!(matches!(report.quality, Quality::Provisional));
    assert!(
        report
            .dependencies
            .iter()
            .any(|entry| entry.origin == Origin::Project && entry.path == "chapter 1.tex")
    );
    let find = |name| {
        report
            .artifacts
            .iter()
            .find(|artifact| artifact.name == name)
            .unwrap()
            .bytes()
    };
    assert!(find("pdf").starts_with(b"%PDF-"));
    assert!(find("synctex").starts_with(&[0x1f, 0x8b]));
    assert!(find("fls").starts_with(b"PWD /src\n"));
    assert!(String::from_utf8_lossy(find("log")).contains("disabled"));
    println!(
        "one page, PDF/log/recorder/SyncTeX returned, first-line format override and shell escape disabled"
    );

    fs::write(source.join("chapter 1.tex"), "\\unknowncommand\n").unwrap();
    let undefined = fixture(
        source,
        &profile,
        r#"\documentclass{article}
\begin{document}
\input{"chapter 1.tex"}
\end{document}
"#,
    );
    let error = runner
        .run_pass(&undefined, Budget::Verification, &token)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::UndefinedControlSequence, "{error}");
    let location = error.location.unwrap();
    assert_eq!(location.path, "chapter 1.tex");
    assert_eq!(location.line, Some(1));
    let brace = fixture(
        source,
        &profile,
        "\\documentclass{article}\n\\begin{document}\n\\textbf{unclosed",
    );
    let error = runner
        .run_pass(&brace, Budget::Verification, &token)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::TexFailed, "{error}");
    let missing = fixture(
        source,
        &profile,
        "\\documentclass{article}\n\\begin{document}\n\\input{not-there}\n\\end{document}\n",
    );
    let error = runner
        .run_pass(&missing, Budget::Verification, &token)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::MissingInput, "{error}");

    let big = fixture(
        source,
        &profile,
        "\\documentclass{article}\n\\pdfpagewidth=10000pt\n\\pdfpageheight=10000pt\n\\begin{document}Large page.\\end{document}\n",
    );
    let error = runner
        .run_pass(&big, Budget::Verification, &token)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::OutputLimit, "{error}");
    assert_eq!(error.stage, Stage::Pdf);
    println!(
        "TeX errors retained their cause and source location; oversized PDFs failed isolated inspection"
    );
}

#[test]
#[ignore = "requires the locked image and a host with rootless gVisor and cgroup v2"]
fn native_isolation_limits_and_teardown() {
    let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
    let runner = native(&profile);
    let source = runner.job_dir("hlatex-fixture-").unwrap();
    fs::set_permissions(source.path(), Permissions::from_mode(0o755)).unwrap();
    fs::write(source.path().join("sentinel"), b"original").unwrap();
    let token = Cancellation::default();
    let limits = JobLimits {
        scratch_bytes: 17 * MIB,
        ..LIMITS.preview
    };
    let run = |script: &str, seconds, cancellation: &Cancellation| {
        let bundle = runner.job_dir("hlatex-scope-test-").unwrap();
        let path = bundle.path().to_owned();
        let spec = runner.spec(source.path(), None, &["/bin/sh", "-ec", script], limits);
        let result = runner.launch(
            bundle,
            spec,
            limits,
            Instant::now() + Duration::from_secs(seconds),
            cancellation,
            8192,
        );
        assert!(!path.exists(), "bundle survived: {path:?}");
        result
    };
    let first = completed(run(r#"
test "$(/usr/bin/id -u)" = 65534
/usr/bin/awk 'NR > 2 && $1 != "lo:" { exit 1 }' /proc/net/dev
/usr/bin/awk '$2 == "/" || $2 == "/src" { if ($4 !~ /(^|,)ro(,|$)/) exit 1; count++ } END { if (count != 2) exit 1 }' /proc/mounts
/usr/bin/grep -Eq '^Max processes +32 +32 +processes' /proc/self/limits
test ! -e /run/docker.sock
if touch /src/forbidden || touch /forbidden; then exit 1; fi
test ! -e /out/marker
touch /out/marker
if head -c 2097152 /dev/zero > /out/capped; then exit 1; fi
test "$(stat -c '%s' /out/capped)" -le 1048576
echo ISOLATION_OK
"#, 5, &token).unwrap()).unwrap();
    assert!(first.stdout.data.ends_with(b"ISOLATION_OK\n"));
    assert_eq!(
        fs::read(source.path().join("sentinel")).unwrap(),
        b"original"
    );
    assert!(!source.path().join("forbidden").exists());
    completed(run("test ! -e /out/marker", 5, &token).unwrap()).unwrap();

    let task_bundle = runner.job_dir("hlatex-scope-test-").unwrap();
    let task_path = task_bundle.path().to_owned();
    let task_limits = JobLimits {
        processes: 4,
        ..limits
    };
    let task_spec = runner.spec(
        source.path(),
        None,
        &[
            "/bin/sh",
            "-ec",
            r#"
/usr/bin/grep -Eq '^Max processes +4 +4 +processes' /proc/self/limits
echo GUEST_LIMIT_INSTALLED
i=0
while [ "$i" -lt 8 ]; do
    sleep 10 &
    i=$((i + 1))
done
echo PROCESS_LIMIT_MISSING
"#,
        ],
        task_limits,
    );
    let pids = runner
        .launch(
            task_bundle,
            task_spec,
            task_limits,
            Instant::now() + Duration::from_secs(5),
            &token,
            8192,
        )
        .unwrap()
        .captured;
    assert!(!task_path.exists());
    assert!(matches!(pids.stop, Stop::Exited(status) if !status.success()));
    assert!(
        pids.stdout.data.ends_with(b"GUEST_LIMIT_INSTALLED\n"),
        "stdout: {}; stderr: {}",
        String::from_utf8_lossy(&pids.stdout.data),
        String::from_utf8_lossy(&pids.stderr.data),
    );
    let error = String::from_utf8_lossy(&pids.stderr.data);
    assert!(
        error.contains("Cannot fork")
            || error.contains("Resource temporarily unavailable")
            || error.contains("Cannot allocate memory"),
        "{error}"
    );
    println!(
        "loopback only, read-only mounts, no persisted scratch, bounded tmpfs and guest process count"
    );

    let sleep = "setsid /usr/bin/sleep 30 & echo CHILD_STARTED; wait";
    let timed = run(sleep, 1, &token).unwrap();
    assert!(timed.captured.stdout.data.ends_with(b"CHILD_STARTED\n"));
    assert_eq!(check_stop(timed).err().unwrap().code, ErrorCode::TimeLimit);
    let cancellation = Cancellation::default();
    thread::scope(|scope| {
        scope.spawn(|| {
            thread::sleep(Duration::from_millis(650));
            cancellation.cancel();
        });
        let cancelled = run(sleep, 5, &cancellation).unwrap();
        assert!(cancelled.captured.stdout.data.ends_with(b"CHILD_STARTED\n"));
        assert_eq!(
            check_stop(cancelled).err().unwrap().code,
            ErrorCode::Cancelled
        );
    });
    println!("timeout and cancellation removed jobs whose children created separate sessions");
}

#[test]
#[ignore = "requires the locked image and a host with rootless gVisor and cgroup v2"]
fn native_bibtex_deadline_preserves_feedback() {
    let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
    let runner = native(&profile);
    let work = runner.job_dir("hlatex-helper-test-").unwrap();
    let source = work.path();
    fs::write(
        source.join("refs.bib"),
        b"@book{probe,title={Probe},year={2025}}\n",
    )
    .unwrap();
    fs::write(
        source.join("loop.bst"),
        b"ENTRY { title } {} {}\nFUNCTION {spin} { { #1 } 'skip$ while$ }\nREAD\nEXECUTE {spin}\n",
    )
    .unwrap();
    let snapshot = fixture(
        source,
        &profile,
        "\\documentclass{article}\n\\begin{document}Probe\\end{document}\n",
    );
    let mut feedback = Feedback::from_files(
        [(
            "main.aux".into(),
            b"\\citation{probe}\n\\bibstyle{loop}\n\\bibdata{refs}\n".to_vec(),
        )]
        .into(),
        snapshot.manifest(),
    )
    .unwrap();
    let error = runner
        .helper(
            Helper::Bibtex,
            &snapshot,
            &mut feedback,
            LIMITS.preview,
            Instant::now() + Duration::from_secs(2),
            &Cancellation::default(),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::TimeLimit, "{error}");
    assert!(feedback.helper_output("main", "bbl").is_none());
}
