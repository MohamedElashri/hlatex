use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn run(path: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hlatex"))
        .current_dir(path)
        .args(args)
        .output()
        .unwrap()
}

fn json(output: &Output, code: i32) -> Value {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(output.stdout.split(|byte| *byte == b'\n').count(), 2);
    let event: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(event["v"], 1);
    event
}

#[test]
fn doctor_distinguishes_tool_profile_and_isolation_failures() {
    let working = tempfile::tempdir().unwrap();
    let root = working.path();
    fs::create_dir_all(root.join("runtime/usr/bin")).unwrap();
    let engine = root.join("runtime/usr/bin/pdflatex");
    fs::write(&engine, b"unexpected binary").unwrap();
    fs::set_permissions(&engine, fs::Permissions::from_mode(0o755)).unwrap();
    symlink("/usr/bin/true", root.join("runtime/usr/bin/bibtex")).unwrap();
    let output = run(
        root,
        &[
            "doctor",
            "--json",
            "--runtime-root",
            "runtime",
            "--runsc",
            "missing",
        ],
    );
    let result = json(&output, 3);
    assert_eq!(result["kind"], "doctor");
    assert_eq!(result["ready"], false);
    assert_eq!(
        result["runtime"]["files"][0]["error"]["code"],
        "INCOMPATIBLE_PROFILE"
    );
    assert_eq!(
        result["runtime"]["files"][1]["error"]["code"],
        "MISSING_TOOL"
    );
    assert_eq!(
        result["isolation"]["checks"][1]["error"]["code"],
        "ISOLATION_UNAVAILABLE"
    );
    let missing = json(&run(root, &["doctor", "--json", "--profile", "unknown"]), 3);
    assert_eq!(missing["error"]["code"], "INCOMPATIBLE_PROFILE");
}

#[test]
fn snapshot_reports_manifest_and_structured_errors_from_cli() {
    let working = tempfile::tempdir().unwrap();
    let root = working.path();
    fs::create_dir(root.join("project")).unwrap();
    fs::write(root.join("project/main.tex"), b"data").unwrap();
    let output = run(
        root,
        &[
            "snapshot",
            "project/main.tex",
            "--output",
            "retained",
            "--json",
        ],
    );
    let event = json(&output, 0);
    assert_eq!(event["kind"], "snapshot");
    assert_eq!(event["manifest"]["root"], "main.tex");
    assert_eq!(event["manifest"]["source_bytes"], 4);
    assert_eq!(event["materialized"], true);
    assert_eq!(
        fs::read(root.join("retained/src/main.tex")).unwrap(),
        b"data"
    );
    let invalid = json(
        &run(
            root,
            &[
                "snapshot",
                "project/main.tex",
                "--output",
                "project/copy",
                "--json",
            ],
        ),
        2,
    );
    assert_eq!(invalid["error"]["code"], "OUTPUT_INSIDE_SOURCE");
    assert_eq!(invalid["error"]["pass"], Value::Null);
    assert!(!root.join("project/copy").exists());
    let malformed = json(&run(root, &["snapshot", "--json"]), 2);
    assert_eq!(malformed["error"]["code"], "INVALID_INPUT");
}

#[test]
fn invalid_preview_destination_is_rejected_before_contacting_the_daemon() {
    let working = tempfile::tempdir().unwrap();
    let root = working.path();
    fs::create_dir(root.join("project")).unwrap();
    fs::write(root.join("project/main.tex"), b"document").unwrap();
    fs::write(root.join("existing.png"), b"last good page").unwrap();
    let args = [
        "preview",
        "project/main.tex",
        "--output",
        "existing.png",
        "--socket",
        "absent.sock",
        "--project",
        "editor",
        "--json",
    ];
    let rejected = json(&run(root, &args), 2);
    assert_eq!(rejected["error"]["code"], "OUTPUT_EXISTS");
    let attempted = json(&run(root, &[args.as_slice(), &["--replace"]].concat()), 3);
    assert_eq!(attempted["error"]["code"], "ISOLATION_UNAVAILABLE");
    assert_eq!(
        fs::read(root.join("existing.png")).unwrap(),
        b"last good page"
    );
}
