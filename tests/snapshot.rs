use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::Path;

use hlatex::model::ErrorCode;
use hlatex::profile::{DEFAULT_PROFILE, FIXED_CLOCK, LIMITS, Profile};
use hlatex::snapshot::{Snapshot, SnapshotManifest};

fn write(project: &Path, path: &str, data: &[u8]) {
    let dest = project.join(path);
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::write(dest, data).unwrap();
}

fn profile() -> Profile {
    Profile::resolve(DEFAULT_PROFILE).unwrap()
}

#[test]
fn tree_hash_is_stable_across_enumeration_and_tracks_changes() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let a = first.path();
    let b = second.path();
    write(a, "main.tex", b"sample\r\n");
    write(a, "assets/Figure 1.dat", &[0, 255, 0]);
    write(b, "assets/Figure 1.dat", &[0, 255, 0]);
    write(b, "main.tex", b"sample\r\n");
    fs::set_permissions(b.join("main.tex"), fs::Permissions::from_mode(0o600)).unwrap();
    let profile = profile();
    let take = |path| Snapshot::capture(path, "main.tex", &profile).unwrap();
    let before = take(a);
    let same = take(b);
    let tree = before.manifest().tree_sha256;
    assert_eq!(same.manifest().tree_sha256, tree);
    assert_ne!(
        same.manifest().project_scope,
        before.manifest().project_scope
    );
    assert_eq!(take(a).manifest(), before.manifest());

    fs::rename(a.join("assets/Figure 1.dat"), a.join("assets/renamed.dat")).unwrap();
    let renamed = take(a).manifest().tree_sha256;
    assert_ne!(renamed, tree);
    fs::remove_file(a.join("assets/renamed.dat")).unwrap();
    let deleted = take(a).manifest().tree_sha256;
    assert_ne!(deleted, renamed);
    write(a, "assets/Figure 1.dat", &[0, 255, 0]);
    assert_eq!(take(a).manifest().tree_sha256, tree);
    fs::create_dir(a.join("empty")).unwrap();
    assert_ne!(take(a).manifest().tree_sha256, tree);
    fs::remove_dir(a.join("empty")).unwrap();
    write(a, "main.tex", b"Sample\r\n");
    assert_ne!(take(a).manifest().tree_sha256, tree);
}

#[test]
fn materializes_captured_bytes_without_touching_live_sources_or_overwriting() {
    let work = tempfile::tempdir().unwrap();
    let source = work.path().join("project");
    write(&source, "main.tex", b"first\r\n");
    write(&source, "figures/data.bin", &[0, 255, 0]);
    fs::create_dir(source.join("empty")).unwrap();
    let snapshot = Snapshot::capture(&source, "main.tex", &profile()).unwrap();
    write(&source, "main.tex", b"other text");
    fs::remove_file(source.join("figures/data.bin")).unwrap();

    let output = work.path().join("snapshot");
    snapshot.materialize(&output).unwrap();
    assert_eq!(snapshot.file("main.tex").unwrap(), b"first\r\n");
    assert_eq!(fs::read(output.join("src/main.tex")).unwrap(), b"first\r\n");
    assert_eq!(
        fs::read(output.join("src/figures/data.bin")).unwrap(),
        &[0, 255, 0]
    );
    assert!(output.join("src/empty").is_dir());
    assert_eq!(fs::metadata(&output).unwrap().mode() & 0o777, 0o700);
    assert_eq!(
        fs::metadata(output.join("src")).unwrap().mode() & 0o777,
        0o755
    );
    let metadata = fs::metadata(output.join("src/main.tex")).unwrap();
    assert_eq!(metadata.mode() & 0o777, 0o444);
    assert_eq!(metadata.mtime(), FIXED_CLOCK.source_date_epoch as i64);
    assert_eq!(fs::read(source.join("main.tex")).unwrap(), b"other text");
    assert_eq!(
        snapshot.materialize(&output).unwrap_err().code,
        ErrorCode::OutputExists
    );
    assert_eq!(
        snapshot.materialize(&source.join("new")).unwrap_err().code,
        ErrorCode::OutputInsideSource
    );
    assert_eq!(
        snapshot
            .materialize(&source.join("empty/new"))
            .unwrap_err()
            .code,
        ErrorCode::OutputInsideSource
    );
    let alias = work.path().join("alias");
    symlink(source.join("empty"), &alias).unwrap();
    assert_eq!(
        snapshot.materialize(&alias.join("new")).unwrap_err().code,
        ErrorCode::InvalidPath
    );
    assert!(!source.join("empty/new").exists());
    assert!(!source.join("new").exists());
}

#[test]
fn rejects_aliases_special_files_and_generated_state() {
    let work = tempfile::tempdir().unwrap();
    let source = work.path().join("project");
    write(&source, "main.tex", b"main");
    write(work.path(), "outside.tex", b"outside");
    let profile = profile();
    let reject = |expected| {
        let error = Snapshot::capture(&source, "main.tex", &profile)
            .err()
            .unwrap();
        assert_eq!(error.code, expected, "{error}");
    };
    let extra = source.join("outside.tex");
    symlink(work.path().join("outside.tex"), &extra).unwrap();
    reject(ErrorCode::UnsupportedFile);
    fs::remove_file(&extra).unwrap();
    fs::hard_link(work.path().join("outside.tex"), &extra).unwrap();
    reject(ErrorCode::UnsupportedFile);
    fs::remove_file(&extra).unwrap();
    rustix::fs::mkfifoat(rustix::fs::CWD, &extra, rustix::fs::Mode::RUSR).unwrap();
    reject(ErrorCode::UnsupportedFile);
    fs::remove_file(&extra).unwrap();
    for path in ["main.PDF", "chapters/u01.aux", "chapter.synctex.gz"] {
        write(&source, path, b"generated");
        reject(ErrorCode::GeneratedCollision);
        fs::remove_file(source.join(path)).unwrap();
    }
    write(&source, "K.tex", b"first");
    write(&source, "K.tex", b"second");
    reject(ErrorCode::DuplicatePath);
    fs::remove_file(source.join("K.tex")).unwrap();
    write(&source, "assets/figure.pdf", b"input graphic");
    assert!(Snapshot::capture(&source, "main.tex", &profile).is_ok());
}

#[test]
fn rejects_invalid_roots_and_oversized_input() {
    let work = tempfile::tempdir().unwrap();
    write(work.path(), "main.tex", b"main");
    let profile = profile();
    for root in [
        "/main.tex",
        "a/main.tex",
        "../main.tex",
        "-main.tex",
        "main.tex/.",
        "missing.tex",
    ] {
        let error = Snapshot::capture(work.path(), root, &profile)
            .err()
            .unwrap();
        assert_eq!(error.code, ErrorCode::InvalidRoot, "{error}");
    }
    fs::File::create(work.path().join("large.dat"))
        .unwrap()
        .set_len(LIMITS.source_bytes)
        .unwrap();
    let error = Snapshot::capture(work.path(), "main.tex", &profile)
        .err()
        .unwrap();
    assert_eq!(error.code, ErrorCode::InputLimit);
}

#[test]
fn manifest_validation_rejects_bad_paths_and_detects_tampering() {
    let work = tempfile::tempdir().unwrap();
    write(work.path(), "main.tex", b"main");
    write(work.path(), "part.tex", b"part");
    let profile = profile();
    let snapshot = Snapshot::capture(work.path(), "main.tex", &profile).unwrap();
    let bytes = serde_json::to_vec(snapshot.manifest()).unwrap();
    let original: SnapshotManifest = serde_json::from_slice(&bytes).unwrap();
    original.validate(&profile).unwrap();
    for path in ["/part.tex", "a/../part.tex", "a//part.tex", "a\\part.tex"] {
        let mut bad = original.clone();
        bad.entries[1].path = path.into();
        assert_eq!(
            bad.validate(&profile).unwrap_err().code,
            ErrorCode::InvalidPath
        );
    }
    let mut bad = original.clone();
    bad.entries[1].path = "Main.tex".into();
    assert_eq!(
        bad.validate(&profile).unwrap_err().code,
        ErrorCode::DuplicatePath
    );
    bad = original;
    bad.source_bytes += 1;
    assert_eq!(
        bad.validate(&profile).unwrap_err().code,
        ErrorCode::InvalidInput
    );

    write(work.path(), "café.tex", b"a");
    write(work.path(), "cafe\u{301}.tex", b"b");
    let error = Snapshot::capture(work.path(), "main.tex", &profile)
        .err()
        .unwrap();
    assert_eq!(error.code, ErrorCode::DuplicatePath);
}
