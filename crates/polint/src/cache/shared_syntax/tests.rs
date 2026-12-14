use super::*;
use std::os::unix::fs::symlink;
use std::time::SystemTime;

fn store(temp: &tempfile::TempDir, family: &str, blocks: u64) -> SharedSyntax {
    let base = temp.path().canonicalize().unwrap();
    SharedSyntax::at(Location {
        root: base.join("polint/facts/v1"),
        family: identity(&[family]),
        budget: blocks * 4096,
    })
    .unwrap()
}

fn record(store: &SharedSyntax, category: &str, seed: &str, age: Duration) -> PathBuf {
    let name = format!("{}.bin", identity(&[seed]));
    let batch = store.batch(category).unwrap();
    batch.write(&name, b"PLF1data", None, 1024).unwrap();
    let path = store
        .location
        .root
        .join(&store.location.family)
        .join(category)
        .join(name);
    File::open(&path)
        .unwrap()
        .set_modified(SystemTime::now() - age)
        .unwrap();
    path
}

#[test]
fn pressure_is_aggregate_and_prefers_old_snapshots_before_file_facts() {
    let temp = tempfile::tempdir().unwrap();
    let first = store(&temp, "first", 5);
    let other = store(&temp, "other", 5);
    let reusable = record(&first, "analysis", "source", TOUCH_INTERVAL * 7);
    let oldest = record(&first, "layers", "old", TOUCH_INTERVAL * 5);
    let second = record(&first, "layers", "second", TOUCH_INTERVAL * 4);
    first.maintain().unwrap();
    let current = record(&other, "layers", "current", TOUCH_INTERVAL * 2);
    let recent = record(&other, "layers", "recent", TOUCH_INTERVAL);
    other.maintain().unwrap();
    assert!(oldest.exists());
    let latest = record(&other, "layers", "latest", Duration::ZERO);
    other.maintain().unwrap();
    assert!(!oldest.exists() && !second.exists());
    assert!(reusable.exists() && current.exists() && recent.exists() && latest.exists());
}

#[test]
fn periodic_cleanup_respects_recent_reads_unknown_files_and_links() {
    let temp = tempfile::tempdir().unwrap();
    let cache = store(&temp, "first", 50);
    let old = TOUCH_INTERVAL * 24 * 16;
    let unused = record(&cache, "analysis", "unused", old);
    let used = record(&cache, "analysis", "used", old);
    let dir = used.parent().unwrap();
    let abandoned = dir.join(".polint-btmp-456-7");
    let unrecognized = dir.join("unrecognized.bin");
    fs::write(&abandoned, "unfinished").unwrap();
    fs::write(&unrecognized, "untouched").unwrap();
    let outside = temp.path().join("outside");
    fs::write(&outside, "secret").unwrap();
    let linked = format!("{}.bin", identity(&["link"]));
    symlink(&outside, dir.join(&linked)).unwrap();
    let other = cache.location.root.join(identity(&["outside"]));
    symlink(temp.path(), &other).unwrap();
    {
        let batch = cache.batch("analysis").unwrap();
        assert!(batch.read(&linked, 1024).is_none());
        assert!(
            batch
                .read(used.file_name().unwrap().to_str().unwrap(), 1024)
                .is_some()
        );
    }
    cache.maintain().unwrap();
    assert!(!unused.exists() && !abandoned.exists());
    assert!(used.exists() && unrecognized.exists() && dir.join(linked).is_symlink());
    assert_eq!(fs::read(outside).unwrap(), b"secret");
    let late = record(&cache, "layers", "late", old);
    cache.maintain().unwrap();
    assert!(late.exists());
    fs::write(cache.location.root.join("gate"), [0; 16]).unwrap();
    cache.maintain().unwrap();
    assert!(!late.exists());
}

#[test]
fn active_batch_defers_sweep_and_exclusive_sweep_bypasses_cache() {
    let temp = tempfile::tempdir().unwrap();
    let cache = store(&temp, "first", 2);
    let old = record(&cache, "analysis", "old", TOUCH_INTERVAL * 24 * 16);
    let reader = cache.batch("analysis").unwrap();
    assert!(cache.maintain().is_none());
    assert!(old.exists());
    drop(reader);
    cache.maintain().unwrap();
    assert!(!old.exists());
    let gate = cache.gate().unwrap();
    gate.try_lock().unwrap();
    assert!(cache.batch("layers").is_none());
    assert!(cache.maintain().is_none());
    drop(gate);
    assert!(cache.batch("analysis").is_some());
}

#[test]
fn envelope_rejects_misplaced_truncated_and_oversize_data() {
    let temp = tempfile::tempdir().unwrap();
    let cache = store(&temp, "test", 1);
    let first = record(&cache, "analysis", "first", Duration::ZERO);
    let second = format!("{}.bin", identity(&["second"]));
    let batch = cache.batch("analysis").unwrap();
    fs::copy(&first, first.parent().unwrap().join(&second)).unwrap();
    assert!(batch.read(&second, 1024).is_none());
    let name = first.file_name().unwrap().to_str().unwrap();
    assert!(batch.read(name, 7).is_none());
    assert!(batch.write(name, &[0; 4096], None, 8192).is_none());
    assert!(batch.write(name, &[0; 100], None, 99).is_none());
    assert_eq!(batch.read(name, 8).unwrap().0, b"PLF1data");
    for len in [0, 3, 32, 33, 38] {
        fs::write(&first, vec![0; len]).unwrap();
        assert!(batch.read(name, 1024).is_none());
    }
}

#[test]
fn source_bytes_not_just_the_short_digest_control_reuse() {
    use crate::analysis_api::SourceFile;
    use crate::internal_core::{FileId, Language};
    let file = |path: &str, source: &str| {
        SourceFile::new(
            FileId(0),
            Path::new("/repo").join(path),
            path.into(),
            Language::Go,
            source.into(),
            "identical-short-digest".into(),
        )
    };
    let first = file("a.go", "package first").shared_syntax_hash().unwrap();
    assert_ne!(
        file("a.go", "package second").shared_syntax_hash().unwrap(),
        first
    );
    assert_ne!(
        file("b.go", "package first").shared_syntax_hash().unwrap(),
        first
    );
    for invalid in [
        "/a.go",
        "../a.go",
        "./a.go",
        "C:/a.go",
        "dir\\a.go",
        "a//b.go",
    ] {
        assert!(
            file(invalid, "package first")
                .shared_syntax_hash()
                .is_none()
        );
    }
}

#[test]
fn corrupt_record_does_not_refresh_mtime_and_empty_family_is_swept() {
    let temp = tempfile::tempdir().unwrap();
    let cache = store(&temp, "corrupt", 50);
    let old = TOUCH_INTERVAL * 24 * 16;
    let path = record(&cache, "analysis", "stale", old);
    let family_dir = cache.location.root.join(&cache.location.family);
    let original_mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[4] ^= 0xff;
    fs::write(&path, bytes).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(original_mtime)
        .unwrap();
    {
        let batch = cache.batch("analysis").unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(batch.read(name, 1024).is_none());
    }
    assert_eq!(
        fs::metadata(&path).unwrap().modified().unwrap(),
        original_mtime
    );
    cache.maintain().unwrap();
    assert!(!path.exists());
    assert!(!family_dir.exists());
}

#[test]
fn canonicalize_base_resolves_symlinked_parents_and_rejects_invalid_paths() {
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().canonicalize().unwrap().join("real");
    let link = temp.path().canonicalize().unwrap().join("link");
    let file = real.join("not-a-dir");
    let broken = temp.path().canonicalize().unwrap().join("broken");
    fs::create_dir(&real).unwrap();
    fs::write(&file, "x").unwrap();
    symlink(&real, &link).unwrap();
    symlink(real.join("missing"), &broken).unwrap();

    assert_eq!(
        canonicalize_base(&link.join("cache")).unwrap(),
        real.join("cache")
    );
    assert!(canonicalize_base(&link.join("../real")).is_none());
    assert!(canonicalize_base(&file.join("cache")).is_none());
    assert!(canonicalize_base(&broken.join("cache")).is_none());
    assert!(canonicalize_base(Path::new("relative/cache")).is_none());
}

#[test]
fn portable_parser_diagnostics_enforces_expected_rule_id() {
    use crate::analysis_api::portable_parser_diagnostics;
    use crate::internal_core::{Diagnostic, DiagnosticRange};

    let go_diag = Diagnostic::error(
        "parser/go",
        "a.go",
        DiagnosticRange::point(1, 1),
        "syntax error",
    );
    assert!(portable_parser_diagnostics(
        "parser/go",
        "a.go",
        std::slice::from_ref(&go_diag)
    ));
    assert!(!portable_parser_diagnostics(
        "parser/ts",
        "a.go",
        std::slice::from_ref(&go_diag)
    ));
}
