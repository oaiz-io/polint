use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::sync::Barrier;
use std::time::SystemTime;

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn decode_u64s(bytes: &[u8]) -> Vec<u64> {
    assert!(bytes.len().is_multiple_of(8));
    bytes
        .chunks_exact(8)
        .map(|chunk| u64::from_le_bytes(chunk.try_into().unwrap()))
        .collect()
}

fn mark_gate_due(cache: &SharedSyntax) {
    fs::write(
        cache.location.root.join("gate"),
        retention::encode_header(0, 0),
    )
    .unwrap();
}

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
    mark_gate_due(&cache);
    cache.maintain().unwrap();
    assert!(!unused.exists() && !abandoned.exists());
    assert!(used.exists() && unrecognized.exists() && dir.join(linked).is_symlink());
    assert_eq!(fs::read(outside).unwrap(), b"secret");
    let late = record(&cache, "layers", "late", old);
    cache.maintain().unwrap();
    assert!(late.exists());
    mark_gate_due(&cache);
    cache.maintain().unwrap();
    assert!(!late.exists());
}

#[test]
fn active_batch_defers_sweep_and_exclusive_sweep_bypasses_cache() {
    let temp = tempfile::tempdir().unwrap();
    let cache = store(&temp, "first", 2);
    let old = record(&cache, "analysis", "old", TOUCH_INTERVAL * 24 * 16);
    mark_gate_due(&cache);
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
    mark_gate_due(&cache);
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

#[test]
fn empty_store_first_open_initializes_zero_charge_header() {
    let temp = tempfile::tempdir().unwrap();
    let before = unix_secs();
    let cache = store(&temp, "first", 50);
    let after = unix_secs();

    let gate_bytes = fs::read(cache.location.root.join("gate")).unwrap();
    assert_eq!(gate_bytes.len(), 16);
    let words = decode_u64s(&gate_bytes);
    assert!(words[0] >= before && words[0] <= after);
    assert_eq!(words[1], 0);
}

#[test]
fn multiple_openers_do_not_duplicate_or_overwrite_initialized_header() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().canonicalize().unwrap();
    let root = base.join("polint/facts/v1");
    let before = unix_secs();
    let workers = 8;
    let start = Barrier::new(workers);
    let opened_stores = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for index in 0..workers {
            let root = &root;
            let start = &start;
            handles.push(scope.spawn(move || {
                start.wait();
                let opened = SharedSyntax::at(Location {
                    root: root.clone(),
                    family: identity(&[&index.to_string()]),
                    budget: 50 * 4096,
                })
                .unwrap();
                let gate_ino = fs::symlink_metadata(root.join("gate")).unwrap().ino();
                (opened, gate_ino)
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect::<Vec<_>>()
    });
    let after = unix_secs();

    // Every opener finished `at()` before any `Drop` maintenance ran; the gate
    // must hold one single 16-byte header on one stable inode.
    let first_ino = opened_stores[0].1;
    assert!(opened_stores.iter().all(|(_, ino)| *ino == first_ino));
    let gate_path = root.join("gate");
    let words = decode_u64s(&fs::read(&gate_path).unwrap());
    assert_eq!(words.len(), 2);
    assert!(words[0] >= before && words[0] <= after);
    assert_eq!(words[1], 0);

    // Dropping all idle stores leaves the single header unchanged.
    drop(opened_stores);
    assert_eq!(fs::read(&gate_path).unwrap().len(), 16);

    // Reopening an already initialized store preserves its existing header and inode.
    let custom = retention::encode_header(before.saturating_sub(60), 8192);
    fs::write(&gate_path, custom).unwrap();
    let reopened = store(&temp, "reopened", 50);
    assert_eq!(fs::read(&gate_path).unwrap(), custom);
    assert_eq!(fs::symlink_metadata(&gate_path).unwrap().ino(), first_ino);
    drop(reopened);
}

#[test]
fn shared_lease_does_not_force_first_ordinary_maintenance_into_exclusive_sweep() {
    let temp = tempfile::tempdir().unwrap();
    let first = store(&temp, "first", 50);
    let second = store(&temp, "second", 50);
    let old = record(&first, "analysis", "old", TOUCH_INTERVAL * 24 * 16);

    let lease = first.gate().unwrap();
    lease.try_lock_shared().unwrap();

    let fresh = record(&second, "analysis", "fresh", Duration::ZERO);
    // An initialized gate under budget only appends the growth word under a
    // shared lock and does not attempt an exclusive sweep.
    assert!(second.maintain().is_some());
    assert!(old.exists());
    assert!(fresh.exists());

    let words = decode_u64s(&fs::read(first.location.root.join("gate")).unwrap());
    assert_eq!(words.len(), 3);
    assert_eq!(words[1], 0);
    assert_eq!(words[2], 4096);
    drop(lease);
}

#[test]
fn initial_writes_are_charged_and_pressure_triggers_immediate_cleanup() {
    // Under budget: initial writes are appended without sweeping.
    let under_temp = tempfile::tempdir().unwrap();
    let under = store(&under_temp, "under", 5);
    let first_rec = record(&under, "analysis", "first", Duration::ZERO);
    let second_rec = record(&under, "analysis", "second", Duration::ZERO);
    under.maintain().unwrap();
    let words = decode_u64s(&fs::read(under.location.root.join("gate")).unwrap());
    assert_eq!(words.len(), 3);
    assert_eq!(words[1], 0);
    assert_eq!(words[2], 2 * 4096);
    assert!(first_rec.exists() && second_rec.exists());

    // Over budget on the very first run: appends charge and immediately sweeps.
    let over_temp = tempfile::tempdir().unwrap();
    let over = store(&over_temp, "over", 2);
    let oldest = record(&over, "layers", "oldest", TOUCH_INTERVAL * 3);
    let middle = record(&over, "layers", "middle", TOUCH_INTERVAL * 2);
    let newest = record(&over, "layers", "newest", Duration::ZERO);
    over.maintain().unwrap();
    assert!(!oldest.exists() && !middle.exists());
    assert!(newest.exists());
    let words = decode_u64s(&fs::read(over.location.root.join("gate")).unwrap());
    assert_eq!(words.len(), 2);
    assert_eq!(words[1], 4096);

    // Over budget while a shared lease is active: growth is still recorded so a
    // subsequent maintenance after lease release sweeps with zero new writes.
    let deferred_temp = tempfile::tempdir().unwrap();
    let deferred = store(&deferred_temp, "deferred", 2);
    let oldest = record(&deferred, "layers", "oldest", TOUCH_INTERVAL * 3);
    let middle = record(&deferred, "layers", "middle", TOUCH_INTERVAL * 2);
    let newest = record(&deferred, "layers", "newest", Duration::ZERO);
    let lease = deferred.gate().unwrap();
    lease.try_lock_shared().unwrap();
    assert!(deferred.maintain().is_none());
    assert!(oldest.exists() && middle.exists() && newest.exists());
    let words = decode_u64s(&fs::read(deferred.location.root.join("gate")).unwrap());
    assert_eq!(words.len(), 3);
    assert_eq!(words[2], 3 * 4096);
    drop(lease);
    deferred.maintain().unwrap();
    assert!(!oldest.exists() && !middle.exists());
    assert!(newest.exists());
    let words = decode_u64s(&fs::read(deferred.location.root.join("gate")).unwrap());
    assert_eq!(words.len(), 2);
    assert_eq!(words[1], 4096);
}

#[test]
fn deleted_gate_on_idle_populated_store_recounts_across_families() {
    let temp = tempfile::tempdir().unwrap();
    let first = store(&temp, "first", 10);
    let second = store(&temp, "second", 10);
    let gate_path = first.location.root.join("gate");
    let first_a = record(&first, "layers", "first-a", TOUCH_INTERVAL * 4);
    let first_b = record(&first, "layers", "first-b", TOUCH_INTERVAL * 3);
    let second_a = record(&second, "layers", "second-a", TOUCH_INTERVAL * 2);
    let second_b = record(&second, "layers", "second-b", Duration::ZERO);
    drop(first);
    drop(second);

    // Deleting the gate on an idle populated store must not take the empty-store shortcut.
    fs::remove_file(&gate_path).unwrap();
    let reopened = store(&temp, "first", 10);
    assert_eq!(fs::metadata(&gate_path).unwrap().len(), 0);
    reopened.maintain().unwrap();
    let words = decode_u64s(&fs::read(&gate_path).unwrap());
    assert_eq!(words.len(), 2);
    assert_eq!(words[1], 4 * 4096);
    drop(reopened);

    // With a tighter budget after another gate deletion, maintenance recounts and evicts.
    fs::remove_file(&gate_path).unwrap();
    let constrained = store(&temp, "first", 3);
    assert_eq!(fs::metadata(&gate_path).unwrap().len(), 0);
    constrained.maintain().unwrap();
    assert!(!first_a.exists() && !first_b.exists());
    assert!(second_a.exists() && second_b.exists());
    let words = decode_u64s(&fs::read(&gate_path).unwrap());
    assert_eq!(words.len(), 2);
    assert_eq!(words[1], 2 * 4096);
}

#[test]
fn empty_gate_beside_unknown_entries_or_held_lock_skips_bootstrap() {
    // Unknown regular file beside empty gate leaves gate empty for normal sweep.
    {
        let temp = tempfile::tempdir().unwrap();
        let setup = store(&temp, "setup", 50);
        let root = setup.location.root.clone();
        drop(setup);
        fs::remove_file(root.join("gate")).unwrap();
        let stray = root.join("stray.txt");
        fs::write(&stray, b"keep").unwrap();

        let reopened = store(&temp, "first", 50);
        assert_eq!(fs::metadata(root.join("gate")).unwrap().len(), 0);
        reopened.maintain().unwrap();
        assert_eq!(fs::metadata(root.join("gate")).unwrap().len(), 16);
        assert_eq!(fs::read(&stray).unwrap(), b"keep");
    }

    // Unknown directory beside empty gate skips empty-store bootstrap.
    {
        let temp = tempfile::tempdir().unwrap();
        let setup = store(&temp, "setup", 50);
        let root = setup.location.root.clone();
        drop(setup);
        fs::remove_file(root.join("gate")).unwrap();
        let stray_dir = root.join("stray-dir");
        fs::create_dir(&stray_dir).unwrap();

        let reopened = store(&temp, "first", 50);
        assert_eq!(fs::metadata(root.join("gate")).unwrap().len(), 0);
        drop(reopened);
        assert!(stray_dir.is_dir());
    }

    // Unknown symlink beside empty gate skips empty-store bootstrap.
    {
        let temp = tempfile::tempdir().unwrap();
        let setup = store(&temp, "setup", 50);
        let root = setup.location.root.clone();
        drop(setup);
        fs::remove_file(root.join("gate")).unwrap();
        let outside = temp.path().join("outside");
        fs::write(&outside, b"keep").unwrap();
        let stray_link = root.join("stray-link");
        symlink(&outside, &stray_link).unwrap();

        let reopened = store(&temp, "first", 50);
        assert_eq!(fs::metadata(root.join("gate")).unwrap().len(), 0);
        drop(reopened);
        assert!(stray_link.is_symlink());
    }

    // Contended exclusive lock on an empty gate skips bootstrap without blocking.
    {
        let temp = tempfile::tempdir().unwrap();
        let setup = store(&temp, "setup", 50);
        let root = setup.location.root.clone();
        drop(setup);
        let gate_path = root.join("gate");
        fs::write(&gate_path, []).unwrap();
        let held = fs::File::options()
            .read(true)
            .write(true)
            .open(&gate_path)
            .unwrap();
        held.try_lock().unwrap();

        let reopened = store(&temp, "first", 50);
        assert_eq!(fs::metadata(&gate_path).unwrap().len(), 0);
        drop(reopened);
        drop(held);
    }
}

#[test]
fn nonempty_malformed_oversized_stale_and_future_journals_trigger_cleanup() {
    let now = unix_secs();
    let mut oversized = Vec::with_capacity(32 * 1024 + 8);
    oversized.extend_from_slice(&retention::encode_header(now, 0));
    oversized.resize(32 * 1024 + 8, 0);

    let cases: [Vec<u8>; 6] = [
        vec![1; 8],
        vec![1; 15],
        vec![1; 20],
        oversized,
        retention::encode_header(now.saturating_sub(86_400 + 60), 0).to_vec(),
        retention::encode_header(now.saturating_add(3600), 0).to_vec(),
    ];

    for journal in cases {
        let temp = tempfile::tempdir().unwrap();
        let cache = store(&temp, "journal", 50);
        let gate_path = cache.location.root.join("gate");
        let expired = record(&cache, "analysis", "expired", TOUCH_INTERVAL * 24 * 16);
        fs::write(&gate_path, &journal).unwrap();

        // Reopening a nonempty gate never overwrites it during bootstrap.
        let reopened = store(&temp, "journal", 50);
        assert_eq!(fs::read(&gate_path).unwrap(), journal);

        let before = unix_secs();
        reopened.maintain().unwrap();
        let after = unix_secs();

        assert!(!expired.exists());
        let words = decode_u64s(&fs::read(&gate_path).unwrap());
        assert_eq!(words.len(), 2);
        assert!(words[0] >= before && words[0] <= after);
        assert_eq!(words[1], 0);
        drop(reopened);
        drop(cache);
    }
}

#[test]
fn unsafe_gates_and_directories_are_rejected() {
    let base_store_root = |temp: &tempfile::TempDir| {
        let setup = store(temp, "setup", 10);
        let root = setup.location.root.clone();
        drop(setup);
        fs::remove_file(root.join("gate")).unwrap();
        root
    };
    let open_at = |root: PathBuf| {
        SharedSyntax::at(Location {
            root,
            family: identity(&["probe"]),
            budget: 10 * 4096,
        })
    };

    // Symlinked gate is rejected without touching its target.
    {
        let temp = tempfile::tempdir().unwrap();
        let root = base_store_root(&temp);
        let outside = temp.path().join("outside");
        fs::write(&outside, []).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&outside, root.join("gate")).unwrap();
        assert!(open_at(root).is_none());
        assert_eq!(fs::metadata(&outside).unwrap().len(), 0);
    }

    // Hard-linked gate (`nlink == 2`) is rejected without initializing.
    {
        let temp = tempfile::tempdir().unwrap();
        let root = base_store_root(&temp);
        let outside = temp.path().join("linked-gate");
        fs::write(&outside, []).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&outside, root.join("gate")).unwrap();
        assert!(open_at(root).is_none());
        assert_eq!(fs::metadata(&outside).unwrap().len(), 0);
    }

    // Insufficiently private gate modes are rejected without initializing.
    for mode in [0o644, 0o640, 0o604, 0o660] {
        let temp = tempfile::tempdir().unwrap();
        let root = base_store_root(&temp);
        let gate_path = root.join("gate");
        fs::write(&gate_path, []).unwrap();
        fs::set_permissions(&gate_path, fs::Permissions::from_mode(mode)).unwrap();
        assert!(open_at(root).is_none());
        assert_eq!(fs::metadata(&gate_path).unwrap().len(), 0);
    }

    // Non-private `v1` directory is rejected.
    {
        let temp = tempfile::tempdir().unwrap();
        let root = base_store_root(&temp);
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(open_at(root).is_none());
    }
}

#[test]
fn exclusive_gate_during_file_batch_allows_layer_publication_and_recovers_after_layer_removal() {
    use std::sync::Arc;

    use crate::analysis_api::LayerKind;

    let temp = tempfile::tempdir().unwrap();
    let cache = store(&temp, "partial", 50);
    let file_key = FileCacheKeyParts {
        schema: "syntax-v1".into(),
        parser_identity: "test-parser-1".into(),
        relative_path: "src/main.go".into(),
        content_hash: identity(&["src/main.go"]),
        config_hash: "none".into(),
        rule_hash: "none".into(),
        plan_hash: "none".into(),
    };
    let digest = |kind: DigestKind, seed: &str| Digest {
        kind,
        value: identity(&[seed]),
    };
    let layer_key = LayerKey {
        layer_kind: LayerKind::GoSyntax,
        provider_id: "go_syntax".into(),
        provider_version: "1".into(),
        schema_version: "1".into(),
        shard: Some(crate::analysis_api::LayerShard::syntax(0)),
        parameter_digest: digest(DigestKind::ProviderParameters, "params"),
        lifecycle_digest: digest(DigestKind::GoLifecycle, "lifecycle"),
        config_digest: digest(DigestKind::Config, "config"),
        toolchain_digest: digest(DigestKind::ToolInvocation, "toolchain"),
        input_digests: Arc::new(vec![digest(DigestKind::SourceText, "src/main.go")]),
        dependency_layer_digests: Arc::new(Vec::new()),
        extension_digests: Arc::new(Vec::new()),
    };
    let output_digest = digest(DigestKind::ProviderOutput, "layer-output");

    // Hold an exclusive gate lock during the per-file batch attempt.
    let exclusive = cache.gate().unwrap();
    exclusive.try_lock().unwrap();
    {
        let files = cache.file_batch();
        assert!(!files.shares_syntax());
        assert_eq!(files.read_file(&file_key).status, FileCacheReadStatus::Miss);
        files.write_file(&file_key, b"PLF1payload").unwrap();
    }
    drop(exclusive);

    // After contention clears, layer publication succeeds while the per-file
    // directory remains empty.
    {
        let layers = cache.layer_batch();
        assert_eq!(
            layers.write_layer(&layer_key, &output_digest, b"layer-payload"),
            LayerCacheWriteStatus::Written
        );
        let layer_hit = layers.read_layer(&layer_key, &mut |bytes, _| bytes == b"layer-payload");
        assert_eq!(layer_hit.status, LayerCacheReadStatus::Hit);
    }

    let family_dir = cache.location.root.join(&cache.location.family);
    let layers_dir = family_dir.join("layers");
    let analysis_dir = family_dir.join("analysis");
    assert!(!analysis_dir.exists());
    let layer_entries = fs::read_dir(&layers_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    assert_eq!(layer_entries.len(), 1);

    // Removing the layer triggers normal per-file publication and layer rebuild.
    fs::remove_file(&layer_entries[0]).unwrap();
    assert_eq!(
        cache
            .layer_batch()
            .read_layer(&layer_key, &mut |_, _| true)
            .status,
        LayerCacheReadStatus::Miss
    );
    {
        let files = cache.file_batch();
        assert!(files.shares_syntax());
        assert_eq!(files.read_file(&file_key).status, FileCacheReadStatus::Miss);
        files.write_file(&file_key, b"PLF1payload").unwrap();
        let hit = files.read_file(&file_key);
        assert_eq!(hit.status, FileCacheReadStatus::Hit);
        assert_eq!(hit.value.as_deref(), Some(b"PLF1payload".as_slice()));
    }
    assert_eq!(
        cache
            .layer_batch()
            .write_layer(&layer_key, &output_digest, b"layer-payload"),
        LayerCacheWriteStatus::Written
    );
    assert_eq!(fs::read_dir(&analysis_dir).unwrap().count(), 1);
    assert_eq!(fs::read_dir(&layers_dir).unwrap().count(), 1);
}
