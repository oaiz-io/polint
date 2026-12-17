//! The machine-global rule-host store, end to end.
//!
//! The store's whole claim is that a rule host compiled once on a machine can be
//! run from another checkout without compiling it again, and that this changes
//! nothing about what `polint check` reports. Both halves are asserted here
//! against a real build: a run that publishes, a run that restores into an empty
//! cargo target directory with a `cargo` that refuses to compile anything, a run
//! that answers from the stamp that restore left behind, and a run whose rule
//! sources changed by one byte and therefore has to compile.
//!
//! Unix only, like the neighboring rule-host tests: the stand-in cargo is a
//! shell script.
#![cfg(all(unix, feature = "engine"))]

use assert_cmd::Command;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("polint crate should live under crates/")
        .to_path_buf()
}

/// The cargo target directory the whole CLI test suite shares, so a rule host
/// built here reuses the dependency units the other tests already compiled.
fn shared_rules_target_dir() -> PathBuf {
    repo_root().join("target/polint-cli-test-rules")
}

fn polint_cmd() -> Command {
    let mut command = Command::cargo_bin("polint").unwrap();
    command.env(
        "CARGO_TARGET_DIR",
        repo_root().join("target/polint-cli-test-cargo"),
    );
    command.env("POLINT_RULES_TARGET_DIR", shared_rules_target_dir());
    command.env("POLINT_RULES_PROFILE", "dev");
    command.env("CARGO_INCREMENTAL", "0");
    command.env("POLINT_FACT_CACHE", "local");
    command
}

fn stdout_string(assert: assert_cmd::assert::Assert) -> String {
    String::from_utf8(assert.get_output().stdout.clone())
        .expect("polint stdout should be valid UTF-8")
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .unwrap_or_else(|error| panic!("create parent dir for {}: {error}", path.display()));
    }
    fs::write(path, contents)
        .unwrap_or_else(|error| panic!("write fixture file {}: {error}", path.display()));
}

/// Replace the generated pack with a dependency-free host that emits a valid
/// empty report. The store behavior under test does not depend on polint's SDK,
/// and keeping every build input inside the package makes the sharing proof
/// explicit.
fn replace_generated_rule_pack_with_static_host(root: &Path) {
    let manifest_path = root.join(".polint/rules/Cargo.toml");
    let suffix = path_hash_suffix(&manifest_path);
    write_file(
        &manifest_path,
        &format!(
            "[package]\nname = \"polint-store-host-{suffix}\"\nversion = \"0.0.0\"\n\
             edition = \"2024\"\n\n[workspace]\n"
        ),
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        "fn main() {\n    if std::env::var_os(\"POLINT_STORE_HOST_FAIL\").is_some() {\n        \
         eprintln!(\"intentional host failure\");\n        std::process::exit(17);\n    }\n    \
         println!(\"{{\\\"diagnostics\\\":[]}}\");\n}\n",
    );
}

fn path_hash_suffix(path: &Path) -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in path.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// A repository with a generated rule pack, ready to check.
fn fixture_workspace() -> tempfile::TempDir {
    let workspace = tempfile::tempdir().expect("create a fixture workspace");
    polint_cmd()
        .current_dir(workspace.path())
        .arg("init")
        .assert()
        .success();
    polint_cmd()
        .current_dir(workspace.path())
        .args(["new-rule", "ts", "no-raw-colors"])
        .assert()
        .success();
    replace_generated_rule_pack_with_static_host(workspace.path());
    write_file(
        &workspace.path().join("src/theme.ts"),
        "export const color = \"#ff0000\";\n",
    );
    workspace
}

/// A `cargo` that reports its version and refuses to do anything else.
///
/// polint reads the cargo version into every build fingerprint, so a stand-in
/// that could not answer `-V` would change the key rather than prove anything
/// about it. Every other invocation is recorded and fails, so "polint compiled
/// nothing" is asserted from the absence of a record rather than inferred from a
/// run that happened to succeed.
fn cargo_that_refuses_to_compile(directory: &Path) -> (PathBuf, PathBuf) {
    let script = directory.join("cargo");
    let record = directory.join("invocations");
    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    write_file(
        &script,
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"-V\" ]; then exec {real} \"$@\"; fi\n\
             echo \"$@\" >> {}\n\
             echo \"fake cargo refused: $*\" >&2\n\
             exit 42\n",
            record.display()
        ),
    );
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    (script, record)
}

/// Every rule-host entry the store holds.
fn store_entries(store: &Path) -> Vec<PathBuf> {
    fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    let mut out = Vec::new();
    collect(&store.join("rule-hosts"), &mut out);
    out.sort();
    out
}

#[test]
fn a_rule_host_compiled_once_is_shared_with_every_other_checkout() {
    let workspace = fixture_workspace();
    let root = workspace.path();
    let store = tempfile::tempdir().expect("create a store directory");
    let scratch = tempfile::tempdir().expect("create a scratch directory");
    let (cargo, invocations) = cargo_that_refuses_to_compile(scratch.path());

    // A first check compiles the rule host and publishes it under the
    // fingerprint of the inputs that produced it.
    let published = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", store.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let entries = store_entries(store.path());
    assert_eq!(
        entries.len(),
        1,
        "one build publishes one entry: {entries:?}"
    );
    let entry: serde_json::Value =
        serde_json::from_slice(&fs::read(&entries[0]).expect("read the published entry"))
            .expect("the entry is JSON");
    assert_eq!(entry["schema"], "polint-rule-host-store-v1");
    assert_eq!(
        entry["polint_version"],
        env!("CARGO_PKG_VERSION"),
        "an entry records the polint that wrote it"
    );
    assert!(
        entry["target_relative_path"]
            .as_str()
            .is_some_and(|path| path.starts_with("debug/")),
        "the entry places the host under the profile it was built with: {entry}"
    );

    // A checkout with an empty cargo target directory restores that host and
    // runs it. `cargo` here refuses to compile, so a successful run can only
    // mean nothing was compiled.
    let fresh_target = tempfile::tempdir().expect("create an empty target directory");
    let restored = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", store.path())
            .env("POLINT_RULES_TARGET_DIR", fresh_target.path())
            .env("POLINT_CARGO", &cargo)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        !invocations.exists(),
        "a restored host is never compiled: {}",
        fs::read_to_string(&invocations).unwrap_or_default()
    );
    assert_eq!(
        restored, published,
        "the store changes how the host is obtained, never what it reports"
    );

    // That restore stamped the checkout, so the next run needs neither a Cargo
    // build/run nor the store (the version probe still protects toolchain identity).
    let stamped = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", fresh_target.path())
            .env("POLINT_CARGO", &cargo)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(!invocations.exists(), "a stamped host is never compiled");
    assert_eq!(stamped, published);

    // Cargo appends its own diagnostic when the host exits nonzero. A direct
    // execution that fails therefore re-enters Cargo so the public failure is
    // byte-identical to the original path.
    let stamp_path = fresh_target.path().join("polint-store-stamp.json");
    let stamp_bytes = fs::read(&stamp_path).expect("read stamp bytes");
    let direct_nonzero = polint_cmd()
        .current_dir(root)
        .env("POLINT_CACHE_STORE", "off")
        .env("POLINT_RULES_TARGET_DIR", fresh_target.path())
        .env("POLINT_STORE_HOST_FAIL", "1")
        .args(["check", "--format", "json", "--fail-on", "none"])
        .output()
        .expect("run failing stamped host");
    assert!(!direct_nonzero.status.success());
    fs::remove_file(&stamp_path).expect("remove stamp for nonzero baseline");
    let cargo_nonzero = polint_cmd()
        .current_dir(root)
        .env("POLINT_CACHE_STORE", "off")
        .env("POLINT_RULES_TARGET_DIR", fresh_target.path())
        .env("POLINT_STORE_HOST_FAIL", "1")
        .args(["check", "--format", "json", "--fail-on", "none"])
        .output()
        .expect("run failing host through cargo");
    assert_eq!(direct_nonzero.status, cargo_nonzero.status);
    assert_eq!(direct_nonzero.stdout, cargo_nonzero.stdout);
    assert_eq!(direct_nonzero.stderr, cargo_nonzero.stderr);
    fs::write(&stamp_path, &stamp_bytes).expect("restore stamp for spawn test");

    // A stamp can still identify the right bytes when the executable bit was
    // lost. Failure to spawn that direct host is a cache miss, and the exact
    // original cargo-run failure is preserved.
    let stamp: serde_json::Value = serde_json::from_slice(&stamp_bytes).expect("stamp is JSON");
    let stamped_binary = fresh_target.path().join(
        stamp["target_relative_path"]
            .as_str()
            .expect("stamp records target path"),
    );
    fs::set_permissions(&stamped_binary, fs::Permissions::from_mode(0o644))
        .expect("remove executable bit");
    let direct_spawn_miss = polint_cmd()
        .current_dir(root)
        .env("POLINT_CACHE_STORE", "off")
        .env("POLINT_RULES_TARGET_DIR", fresh_target.path())
        .env("POLINT_CARGO", &cargo)
        .args(["check", "--format", "json", "--fail-on", "none"])
        .output()
        .expect("run with unusable stamped binary");
    assert!(!direct_spawn_miss.status.success());
    fs::remove_file(&stamp_path).expect("remove stamp for cargo-only baseline");
    let cargo_only_failure = polint_cmd()
        .current_dir(root)
        .env("POLINT_CACHE_STORE", "off")
        .env("POLINT_RULES_TARGET_DIR", fresh_target.path())
        .env("POLINT_CARGO", &cargo)
        .args(["check", "--format", "json", "--fail-on", "none"])
        .output()
        .expect("run cargo-only failure baseline");
    assert_eq!(direct_spawn_miss.status, cargo_only_failure.status);
    assert_eq!(direct_spawn_miss.stdout, cargo_only_failure.stdout);
    assert_eq!(direct_spawn_miss.stderr, cargo_only_failure.stderr);
    fs::remove_file(&invocations).expect("clear direct-spawn fallback invocations");

    // One changed byte of rule source is a different build, so neither the stamp
    // nor the store answers and cargo is asked to compile again.
    let rule = root.join(".polint/rules/src/main.rs");
    let source = fs::read_to_string(&rule).expect("read the rule source");
    fs::write(&rule, format!("{source}\n// one more byte\n")).expect("edit the rule source");
    let speculative_failure = polint_cmd()
        .current_dir(root)
        .env("POLINT_CACHE_STORE", store.path())
        .env("POLINT_RULES_TARGET_DIR", fresh_target.path())
        .env("POLINT_CARGO", &cargo)
        .args(["check", "--format", "json", "--fail-on", "none"])
        .output()
        .expect("run changed-source failure");
    assert!(!speculative_failure.status.success());
    assert!(
        invocations.exists(),
        "changed rule sources are compiled rather than restored"
    );
    let attempted = fs::read_to_string(&invocations).expect("read cargo attempts");
    assert!(attempted.lines().any(|line| line.starts_with("build ")));
    assert!(attempted.lines().any(|line| line.starts_with("run ")));

    fs::remove_file(&invocations).expect("clear speculative attempts");
    let original_failure = polint_cmd()
        .current_dir(root)
        .env("POLINT_CACHE_STORE", "off")
        .env("POLINT_RULES_TARGET_DIR", fresh_target.path())
        .env("POLINT_CARGO", &cargo)
        .args(["check", "--format", "json", "--fail-on", "none"])
        .output()
        .expect("run original cargo path");
    assert_eq!(speculative_failure.status, original_failure.status);
    assert_eq!(speculative_failure.stdout, original_failure.stdout);
    assert_eq!(speculative_failure.stderr, original_failure.stderr);

    // The first build stamped the target directory the whole suite shares.
    // Leave it as it was found: every other test compiles for itself.
    let _ = fs::remove_file(shared_rules_target_dir().join("polint-store-stamp.json"));
}

/// A host published from one cargo home is restored from another one.
///
/// The key hashes cargo configuration by content, never the directory it was
/// read from, so a fresh container whose cargo home sits somewhere else restores
/// the binary instead of paying for the compile a second time. Both homes here
/// are empty, which is the same configuration from two paths; `cargo` in the
/// second run refuses to compile, so the restore is asserted from the absence of
/// any invocation rather than inferred from a run that happened to succeed.
#[test]
fn a_rule_host_is_shared_between_cargo_homes_at_different_paths() {
    let workspace = fixture_workspace();
    let root = workspace.path();
    let store = tempfile::tempdir().expect("create a store directory");
    let scratch = tempfile::tempdir().expect("create a scratch directory");
    let (cargo, invocations) = cargo_that_refuses_to_compile(scratch.path());
    let publishing_home = tempfile::tempdir().expect("create the publishing cargo home");
    let restoring_home = tempfile::tempdir().expect("create the restoring cargo home");
    assert_ne!(
        publishing_home.path(),
        restoring_home.path(),
        "the two cargo homes must differ for this test to say anything"
    );

    let published = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", store.path())
            .env("CARGO_HOME", publishing_home.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let entries = store_entries(store.path());
    assert_eq!(
        entries.len(),
        1,
        "one build publishes one entry: {entries:?}"
    );

    let fresh_target = tempfile::tempdir().expect("create an empty target directory");
    let restored = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", store.path())
            .env("POLINT_RULES_TARGET_DIR", fresh_target.path())
            .env("POLINT_CARGO", &cargo)
            .env("CARGO_HOME", restoring_home.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        !invocations.exists(),
        "a cargo home at another path is still a store hit: {}",
        fs::read_to_string(&invocations).unwrap_or_default()
    );
    assert_eq!(
        restored, published,
        "the cargo home a host was compiled under never changes what it reports"
    );
    assert_eq!(
        store_entries(store.path()),
        entries,
        "a restore republishes nothing under a second key"
    );

    // As above: the first build stamped the target directory the suite shares.
    let _ = fs::remove_file(shared_rules_target_dir().join("polint-store-stamp.json"));
}

/// The arguments of the one `cargo run` a check asks for in `workspace_root`,
/// with `env` applied, ambient incremental/profile overrides cleared, and an
/// isolated Cargo home.
fn rule_host_run_arguments_in(
    workspace_root: &Path,
    cargo_home: &Path,
    profile: Option<&str>,
    env: &[(&str, &str)],
) -> String {
    let tools = tempfile::tempdir().expect("create a tools directory");
    let (cargo, invocations) = cargo_that_refuses_to_compile(tools.path());
    let mut command = polint_cmd();
    command
        .current_dir(workspace_root)
        .env("POLINT_CACHE_STORE", "off")
        .env("POLINT_CARGO", &cargo)
        .env("CARGO_HOME", cargo_home)
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_BUILD_INCREMENTAL")
        .env_remove("CARGO_PROFILE_DEV_DEBUG")
        .env_remove("CARGO_PROFILE_DEV_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_LTO")
        .env_remove("CARGO_PROFILE_RELEASE_DEBUG");
    match profile {
        Some(value) => {
            command.env("POLINT_RULES_PROFILE", value);
        }
        None => {
            command.env_remove("POLINT_RULES_PROFILE");
        }
    }
    for (name, value) in env {
        command.env(name, value);
    }
    command
        .args(["check", "--format", "json", "--fail-on", "none"])
        .assert()
        .failure();
    let recorded = fs::read_to_string(&invocations).expect("cargo was asked to run the host");
    recorded
        .lines()
        .find(|line| line.starts_with("run "))
        .unwrap_or_else(|| panic!("no `cargo run` was recorded: {recorded}"))
        .to_string()
}

/// The arguments of the one `cargo run` a `dev` check asks for, with `env`
/// applied and a cargo home that configures nothing.
fn dev_rule_host_run_arguments(env: &[(&str, &str)]) -> String {
    let workspace = fixture_workspace();
    let cargo_home = tempfile::tempdir().expect("create a cargo home");
    rule_host_run_arguments_in(workspace.path(), cargo_home.path(), Some("dev"), env)
}

#[test]
fn a_dev_rule_host_is_built_without_full_debug_info_unless_the_user_asks() {
    let run = dev_rule_host_run_arguments(&[]);
    for setting in [
        r#"--config profile.dev.debug="line-tables-only""#,
        r#"--config profile.dev.package."*".debug=0"#,
        r#"--config profile.dev.package."*".incremental=false"#,
    ] {
        assert!(run.contains(setting), "missing `{setting}` in: {run}");
    }
    assert!(
        !run.contains("--config profile.dev.incremental="),
        "dev rule host keeps incremental compilation for the edited rule package: {run}"
    );

    let chosen = dev_rule_host_run_arguments(&[("CARGO_PROFILE_DEV_DEBUG", "2")]);
    assert!(
        !chosen.contains("debug="),
        "a debug level the user chose is never overridden: {chosen}"
    );
    assert!(chosen.contains(r#"--config profile.dev.package."*".incremental=false"#));

    let incremental = dev_rule_host_run_arguments(&[("CARGO_PROFILE_DEV_INCREMENTAL", "true")]);
    assert!(
        !incremental.contains("incremental="),
        "an incremental setting the user chose is never overridden: {incremental}"
    );
    assert!(incremental.contains(r#"--config profile.dev.debug="line-tables-only""#));
    assert!(incremental.contains(r#"--config profile.dev.package."*".debug=0"#));

    let release = dev_rule_host_run_arguments(&[("POLINT_RULES_PROFILE", "release")]);
    for setting in [
        r#"--config profile.release.incremental=true"#,
        r#"--config profile.release.package."*".incremental=false"#,
        "--release",
    ] {
        assert!(
            release.contains(setting),
            "release profile should include `{setting}`: {release}"
        );
    }
    assert!(
        !release.contains("profile.dev"),
        "release profile must not receive dev size defaults: {release}"
    );

    for (var, value) in [
        ("CARGO_INCREMENTAL", "0"),
        ("CARGO_BUILD_INCREMENTAL", "false"),
        ("CARGO_PROFILE_RELEASE_INCREMENTAL", "false"),
    ] {
        let opted_out =
            dev_rule_host_run_arguments(&[("POLINT_RULES_PROFILE", "release"), (var, value)]);
        assert!(
            !opted_out.contains("--config"),
            "release incremental defaults must not override {var}={value}: {opted_out}"
        );
        assert!(opted_out.contains("--release"));
    }

    let custom = dev_rule_host_run_arguments(&[("POLINT_RULES_PROFILE", "fast")]);
    assert!(
        !custom.contains("--config"),
        "custom profiles do not get dev or release profile defaults: {custom}"
    );
    assert!(custom.contains("--profile fast"));
}

/// The package name `replace_generated_rule_pack_with_static_host` gave `root`.
fn static_host_package(root: &Path) -> String {
    format!(
        "polint-store-host-{}",
        path_hash_suffix(&root.join(".polint/rules/Cargo.toml"))
    )
}

/// A rules target directory over its budget loses its least recently used rule
/// hosts after a check, never one another polint process still holds, and the
/// check reports the same either way. An evicted host is rebuilt on its next use.
#[test]
fn a_check_over_the_rules_target_budget_evicts_only_hosts_nobody_holds() {
    let target = tempfile::tempdir().expect("create a rules target directory");
    let first = fixture_workspace();
    let second = fixture_workspace();
    let check = |root: &Path| {
        stdout_string(
            polint_cmd()
                .current_dir(root)
                .env("POLINT_CACHE_STORE", "off")
                .env("POLINT_RULES_TARGET_DIR", target.path())
                .env("POLINT_RULES_TARGET_MAX_MB", "0")
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        )
    };
    let host = |root: &Path| target.path().join("debug").join(static_host_package(root));

    let first_report = check(first.path());
    assert!(
        host(first.path()).is_file(),
        "the host this check used stays"
    );

    // Another polint process is still building or running the first host.
    let lease = fs::File::open(
        target
            .path()
            .join("polint-hosts")
            .join(format!("{}.lock", static_host_package(first.path()))),
    )
    .expect("the first check leased its host");
    lease.lock_shared().expect("hold the first host");
    let second_report = check(second.path());
    assert!(
        host(first.path()).is_file(),
        "a host another process holds is never evicted"
    );
    assert!(host(second.path()).is_file());

    drop(lease);
    assert_eq!(check(second.path()), second_report);
    assert!(
        !host(first.path()).exists(),
        "an unheld host beyond the budget is evicted"
    );
    assert!(host(second.path()).is_file());

    assert_eq!(
        check(first.path()),
        first_report,
        "an evicted host is rebuilt and reports the same"
    );
    assert!(host(first.path()).is_file());
    assert!(!host(second.path()).exists());
}

/// Every generated rule pack has the same Cargo package name, so two checkouts
/// that compiled into one target directory would share Cargo's fingerprints and
/// output path. A checkout whose rule sources are older than another checkout's
/// build would then run the other checkout's host. Without explicit target
/// overrides each checkout builds under its own cache root, so each one runs
/// its own rules.
#[test]
fn checkouts_with_identically_named_rule_packs_each_run_their_own_host() {
    let user_cache = tempfile::tempdir().expect("create user cache root");
    let passing = fixture_workspace();
    let failing = fixture_workspace();
    for workspace in [passing.path(), failing.path()] {
        write_file(
            &workspace.join(".polint/rules/Cargo.toml"),
            "[package]\nname = \"polint-local-rules\"\nversion = \"0.0.0\"\n\
             edition = \"2024\"\n\n[workspace]\n",
        );
    }
    write_file(
        &failing.path().join(".polint/rules/src/main.rs"),
        "fn main() {\n    eprintln!(\"failing checkout host\");\n    std::process::exit(17);\n}\n",
    );
    // The failing checkout's sources predate the passing checkout's build, the
    // order in which a shared target would treat them as already compiled.
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for file in ["Cargo.toml", "src/main.rs"] {
        fs::File::options()
            .write(true)
            .open(failing.path().join(".polint/rules").join(file))
            .and_then(|handle| handle.set_modified(past))
            .expect("backdate rule source");
    }

    let check = |workspace: &Path| {
        let mut command = polint_cmd();
        command
            .current_dir(workspace)
            .env_remove("POLINT_RULES_TARGET_DIR")
            .env_remove("POLINT_CACHE_DIR")
            .env_remove("GITHUB_ACTIONS")
            .env_remove("POLINT_CACHE_STORE")
            .env("XDG_CACHE_HOME", user_cache.path())
            .env("HOME", user_cache.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
    };
    check(passing.path()).success();
    let failed = check(failing.path()).failure();
    let stderr = String::from_utf8_lossy(&failed.get_output().stderr).into_owned();
    assert!(
        stderr.contains("failing checkout host"),
        "the second checkout must run its own host, got stderr: {stderr}"
    );
    for workspace in [passing.path(), failing.path()] {
        assert!(
            workspace.join(".polint/cache/rules-target").is_dir(),
            "each checkout builds its rule host under its own cache root"
        );
    }
}

/// A thin-SDK host built for another snapshot protocol cannot be run by this
/// engine; the check fails naming both sides instead of falling back to a path
/// that cannot run it either.
#[test]
fn a_thin_host_of_another_protocol_fails_naming_both_versions() {
    let workspace = fixture_workspace();
    write_file(
        &workspace.path().join(".polint/rules/src/main.rs"),
        r##"fn main() {
    if std::env::args().nth(1).as_deref() == Some("__polint-host-info") {
        print!("{}\n", r#"{"magic":"polint-host-info-v1","protocol_version":999,"sdk_version":"9.9.9","mode":"ThinSdk","entries":[]}"#);
        return;
    }
    print!("{}\n", r#"{"diagnostics":[]}"#);
}
"##,
    );
    let failed = polint_cmd()
        .current_dir(workspace.path())
        .args(["check", "--format", "json", "--fail-on", "none"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&failed.get_output().stderr).into_owned();
    assert!(
        stderr.contains("polint 9.9.9 SDK") && stderr.contains("protocol 999"),
        "the error names the host's SDK and protocol, got: {stderr}"
    );
}

#[test]
fn release_profile_defaults_cover_configs_workspaces_and_malformed_inputs() {
    let assert_has_pair = |run: &str, context: &str| {
        assert!(
            run.contains(r#"--config profile.release.incremental=true"#)
                && run.contains(r#"--config profile.release.package."*".incremental=false"#)
                && run.contains("--release"),
            "expected release incremental pair ({context}), got: {run}"
        );
    };
    let assert_no_config = |run: &str, context: &str| {
        assert!(
            !run.contains("--config") && run.contains("--release"),
            "expected no injected --config ({context}), got: {run}"
        );
    };

    // Unset POLINT_RULES_PROFILE defaults to release and injects the pair.
    let parent = tempfile::tempdir().expect("parent");
    let repo = parent.path().join("repo");
    let home = tempfile::tempdir().expect("cargo home");
    write_file(
        &repo.join(".polint.toml"),
        "[rules]\npaths = [\".polint/rules\"]\n",
    );
    replace_generated_rule_pack_with_static_host(&repo);
    write_file(&repo.join("src/app.ts"), "export const x = 1;\n");

    let default_run = rule_host_run_arguments_in(&repo, home.path(), None, &[]);
    assert_has_pair(&default_run, "default unset POLINT_RULES_PROFILE");

    // Unrelated profile env vars still allow injecting the pair.
    let unrelated_env = rule_host_run_arguments_in(
        &repo,
        home.path(),
        None,
        &[
            ("CARGO_PROFILE_RELEASE_LTO", "thin"),
            ("CARGO_PROFILE_RELEASE_DEBUG", "1"),
        ],
    );
    assert_has_pair(&unrelated_env, "unrelated release profile env vars");

    // Empty config and unrelated [profile.release] fields still allow injecting the pair.
    write_file(&repo.join(".cargo/config.toml"), "");
    assert_has_pair(
        &rule_host_run_arguments_in(&repo, home.path(), None, &[]),
        "empty .cargo/config.toml",
    );
    write_file(
        &repo.join(".cargo/config.toml"),
        "[profile.release]\ndebug = 1\nlto = \"thin\"\n",
    );
    assert_has_pair(
        &rule_host_run_arguments_in(&repo, home.path(), None, &[]),
        "unrelated [profile.release] config",
    );

    // Parent config, home config, conflicting configs, malformed config, and include suppress injection.
    fs::remove_file(repo.join(".cargo/config.toml")).unwrap();
    write_file(
        &parent.path().join(".cargo/config.toml"),
        "[build]\nincremental = false\n",
    );
    assert_no_config(
        &rule_host_run_arguments_in(&repo, home.path(), None, &[]),
        "parent .cargo/config.toml [build].incremental",
    );
    fs::remove_file(parent.path().join(".cargo/config.toml")).unwrap();

    write_file(
        &home.path().join("config.toml"),
        "[profile.release]\nincremental = false\n",
    );
    assert_no_config(
        &rule_host_run_arguments_in(&repo, home.path(), None, &[]),
        "CARGO_HOME config.toml [profile.release].incremental",
    );
    // Conflicting across home and repo configs.
    write_file(
        &repo.join(".cargo/config.toml"),
        "[profile.release]\nincremental = true\n",
    );
    assert_no_config(
        &rule_host_run_arguments_in(&repo, home.path(), None, &[]),
        "conflicting home and repo configs",
    );
    fs::remove_file(home.path().join("config.toml")).unwrap();

    // Malformed config and unresolved include suppress injection.
    write_file(
        &repo.join(".cargo/extra.toml"),
        "[build]\nincremental = false\n",
    );
    for bad in ["[profile.release\n", "include = [\"extra.toml\"]\n"] {
        write_file(&repo.join(".cargo/config.toml"), bad);
        assert_no_config(
            &rule_host_run_arguments_in(&repo, home.path(), None, &[]),
            bad,
        );
    }
    fs::remove_file(repo.join(".cargo/config.toml")).unwrap();
    fs::remove_file(repo.join(".cargo/extra.toml")).unwrap();

    // Unrelated outer workspace Cargo.toml does not affect a standalone [workspace] pack.
    write_file(
        &repo.join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[profile.release]\nincremental = false\n",
    );
    assert_has_pair(
        &rule_host_run_arguments_in(&repo, home.path(), None, &[]),
        "standalone pack under unrelated outer workspace",
    );

    // Explicit package.workspace honors that workspace and ignores outer workspace.
    write_file(
        &repo.join("explicit-ws/Cargo.toml"),
        "[workspace]\nmembers = [\"../.polint/rules\"]\n\n[profile.release]\ndebug = 1\n",
    );
    write_file(
        &repo.join(".polint/rules/Cargo.toml"),
        "[package]\nname = \"polint-explicit-ws-host\"\nversion = \"0.0.0\"\n\
         edition = \"2024\"\nworkspace = \"../../explicit-ws\"\n",
    );
    assert_has_pair(
        &rule_host_run_arguments_in(&repo, home.path(), None, &[]),
        "explicit workspace without incremental override",
    );
    write_file(
        &repo.join("explicit-ws/Cargo.toml"),
        "[workspace]\nmembers = [\"../.polint/rules\"]\n\n[profile.release]\nincremental = false\n",
    );
    assert_no_config(
        &rule_host_run_arguments_in(&repo, home.path(), None, &[]),
        "explicit workspace with incremental = false",
    );
}

#[test]
fn polint_test_uses_unified_release_profile_defaults() {
    let workspace = fixture_workspace();
    let root = workspace.path();
    write_file(
        &root.join(".polint/tests/rules/demo/clean/polint-test.toml"),
        "rule = \"local/demo\"\npaths = [\"src/**\"]\n",
    );
    write_file(
        &root.join(".polint/tests/rules/demo/clean/src/ok.ts"),
        "export const ok = 1;\n",
    );
    let tools = tempfile::tempdir().expect("tools");
    let home = tempfile::tempdir().expect("cargo home");
    let (cargo, invocations) = cargo_that_refuses_to_compile(tools.path());

    let run_test_argv = |extra_env: &[(&str, &str)]| -> String {
        let _ = fs::remove_file(&invocations);
        let mut command = polint_cmd();
        command
            .current_dir(root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_CARGO", &cargo)
            .env("CARGO_HOME", home.path())
            .env_remove("POLINT_RULES_PROFILE")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_BUILD_INCREMENTAL")
            .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
            .env_remove("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL");
        for (name, value) in extra_env {
            command.env(name, value);
        }
        command.args(["test", "--format", "json"]).output().unwrap();
        let recorded = fs::read_to_string(&invocations).expect("cargo was invoked by polint test");
        recorded
            .lines()
            .find(|line| line.starts_with("run "))
            .unwrap_or_else(|| panic!("no `cargo run` recorded: {recorded}"))
            .to_string()
    };

    let release_run = run_test_argv(&[]);
    assert!(
        release_run.contains(r#"--config profile.release.incremental=true"#)
            && release_run.contains(r#"--config profile.release.package."*".incremental=false"#)
            && release_run.contains("--release"),
        "polint test must apply the unified release incremental defaults: {release_run}"
    );

    let opted_out = run_test_argv(&[("CARGO_BUILD_INCREMENTAL", "false")]);
    assert!(
        !opted_out.contains("--config") && opted_out.contains("--release"),
        "polint test must respect CARGO_BUILD_INCREMENTAL opt-out: {opted_out}"
    );
}

#[test]
fn release_stamp_and_store_invalidate_on_incremental_env_config_and_malformed_files() {
    let workspace = fixture_workspace();
    let root = workspace.path();
    let store = tempfile::tempdir().expect("store");
    let target = tempfile::tempdir().expect("target");
    let home = tempfile::tempdir().expect("cargo home");
    let tools = tempfile::tempdir().expect("tools");
    let (fake_cargo, invocations) = cargo_that_refuses_to_compile(tools.path());

    let base_cmd = |target_dir: &Path| {
        let mut command = polint_cmd();
        command
            .current_dir(root)
            .env("POLINT_RULES_TARGET_DIR", target_dir)
            .env("CARGO_HOME", home.path())
            .env_remove("POLINT_RULES_PROFILE")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_BUILD_INCREMENTAL")
            .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
            .env_remove("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_INCREMENTAL");
        command
    };

    // First real release check compiles and publishes into the store and stamps target.
    let published = stdout_string(
        base_cmd(target.path())
            .env("POLINT_CACHE_STORE", store.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert_eq!(store_entries(store.path()).len(), 1);

    // Same release environment hits the stamp without invoking Cargo.
    let stamped = stdout_string(
        base_cmd(target.path())
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_CARGO", &fake_cargo)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        !invocations.exists(),
        "matching release stamp must skip Cargo"
    );
    assert_eq!(stamped, published);

    // Changing CARGO_BUILD_INCREMENTAL or CARGO_PROFILE_RELEASE_INCREMENTAL must miss both stamp and store.
    for (var, value) in [
        ("CARGO_BUILD_INCREMENTAL", "false"),
        ("CARGO_PROFILE_RELEASE_INCREMENTAL", "false"),
    ] {
        let _ = fs::remove_file(&invocations);
        base_cmd(target.path())
            .env("POLINT_CACHE_STORE", store.path())
            .env("POLINT_CARGO", &fake_cargo)
            .env(var, value)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .failure();
        assert!(
            invocations.exists(),
            "{var}={value} must invalidate both the release stamp and store hit"
        );
    }

    // Adding an unresolved include or malformed config must never hit an existing stamp or inject defaults.
    write_file(
        &root.join(".cargo/extra.toml"),
        "[build]\nincremental = false\n",
    );
    for bad in ["include = [\"extra.toml\"]\n", "[profile.release\n"] {
        let _ = fs::remove_file(&invocations);
        write_file(&root.join(".cargo/config.toml"), bad);
        base_cmd(target.path())
            .env("POLINT_CACHE_STORE", store.path())
            .env("POLINT_CARGO", &fake_cargo)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .failure();
        let attempted = fs::read_to_string(&invocations)
            .unwrap_or_else(|_| panic!("expected Cargo invocation for config {bad:?}"));
        assert!(
            !attempted.contains("--config"),
            "malformed/included config must not inject --config: {attempted}"
        );
    }
}

fn incremental_subdirs(target_dir: &Path, profile: &str) -> Vec<String> {
    let dir = target_dir.join(profile).join("incremental");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[test]
fn release_incremental_reuses_plain_release_deps_keeps_parity_and_handles_multi_member_workspace() {
    let temp = tempfile::tempdir().expect("temp workspace");
    let root = temp.path();
    let home = tempfile::tempdir().expect("cargo home");
    let target = tempfile::tempdir().expect("shared release target");

    // External non-workspace path dependency (stands in for third-party crates).
    write_file(
        &root.join("ext-dep/Cargo.toml"),
        "[package]\nname = \"ext-dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write_file(
        &root.join("ext-dep/src/lib.rs"),
        "pub fn marker() -> &'static str { \"ok\" }\n",
    );

    // Standalone rule pack depending on `ext-dep`.
    write_file(
        &root.join(".polint.toml"),
        "[rules]\npaths = [\".polint/rules\"]\n",
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        "[package]\nname = \"reuse-pack\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\next-dep = { path = \"../../ext-dep\" }\n\n[workspace]\n",
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        "fn main() {\n    let _ = ext_dep::marker();\n    println!(\"{{\\\"diagnostics\\\":[]}}\");\n}\n",
    );
    write_file(&root.join("src/app.ts"), "export const x = 1;\n");

    // 1. Plain `cargo build --release` warms `ext-dep` without incremental state.
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let plain = std::process::Command::new(&cargo)
        .current_dir(root)
        .args([
            "build",
            "--release",
            "--offline",
            "--manifest-path",
            ".polint/rules/Cargo.toml",
        ])
        .env("CARGO_TARGET_DIR", target.path())
        .env("CARGO_HOME", home.path())
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_BUILD_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
        .output()
        .expect("run plain cargo build --release");
    assert!(
        plain.status.success(),
        "plain release build must succeed: {}",
        String::from_utf8_lossy(&plain.stderr)
    );
    let dep_rlibs_before = fs::read_dir(target.path().join("release/deps"))
        .unwrap()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("libext_dep-") && name.ends_with(".rlib")
        })
        .map(|e| {
            let meta = e.metadata().unwrap();
            (e.path(), meta.modified().unwrap(), meta.len())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        dep_rlibs_before.len(),
        1,
        "expected one compiled libext_dep rlib: {dep_rlibs_before:?}"
    );
    assert!(
        incremental_subdirs(target.path(), "release").is_empty(),
        "plain --release should not create incremental dirs"
    );

    // 2. Real `polint check` with default release profile reuses `ext-dep` unchanged
    //    and enables incremental compilation only for `reuse_pack`.
    let incremental_output = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", target.path())
            .env("CARGO_HOME", home.path())
            .env_remove("POLINT_RULES_PROFILE")
            .env_remove("CARGO_INCREMENTAL")
            .env_remove("CARGO_BUILD_INCREMENTAL")
            .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    let dep_rlibs_after = fs::read_dir(target.path().join("release/deps"))
        .unwrap()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("libext_dep-") && name.ends_with(".rlib")
        })
        .map(|e| {
            let meta = e.metadata().unwrap();
            (e.path(), meta.modified().unwrap(), meta.len())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        dep_rlibs_after, dep_rlibs_before,
        "non-workspace release dependencies must be reused without rebuilding"
    );
    let inc_dirs = incremental_subdirs(target.path(), "release");
    assert!(
        inc_dirs.iter().any(|name| name.starts_with("reuse_pack-")),
        "rule pack crate should build with release incremental state: {inc_dirs:?}"
    );
    assert!(
        !inc_dirs.iter().any(|name| name.starts_with("ext_dep-")),
        "non-workspace dependency must not create release incremental state: {inc_dirs:?}"
    );

    // Host output matches a non-incremental plain release run identically.
    let plain_target = tempfile::tempdir().expect("plain target");
    let plain_output = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", plain_target.path())
            .env("CARGO_HOME", home.path())
            .env_remove("POLINT_RULES_PROFILE")
            .env("CARGO_INCREMENTAL", "0")
            .env_remove("CARGO_BUILD_INCREMENTAL")
            .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert_eq!(
        incremental_output, plain_output,
        "release incremental defaults must preserve host output parity"
    );

    // 3. Multi-member workspace: Cargo's `"*"` excludes workspace members, so
    //    both member crates (`ws_rules`, `ws_helper`) compile incrementally while
    //    external non-workspace `ext_dep` stays non-incremental.
    let multi_temp = tempfile::tempdir().expect("multi-member workspace");
    let multi_root = multi_temp.path();
    let multi_target = tempfile::tempdir().expect("multi target");
    write_file(
        &multi_root.join(".polint.toml"),
        "[rules]\npaths = [\"ws/rules\"]\n",
    );
    write_file(
        &multi_root.join("ext-dep/Cargo.toml"),
        "[package]\nname = \"ext-dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write_file(
        &multi_root.join("ext-dep/src/lib.rs"),
        "pub fn marker() -> u8 { 1 }\n",
    );
    write_file(
        &multi_root.join("ws/Cargo.toml"),
        "[workspace]\nmembers = [\"rules\", \"helper\"]\nresolver = \"2\"\n",
    );
    write_file(
        &multi_root.join("ws/helper/Cargo.toml"),
        "[package]\nname = \"ws-helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\next-dep = { path = \"../../ext-dep\" }\n",
    );
    write_file(
        &multi_root.join("ws/helper/src/lib.rs"),
        "pub fn value() -> u8 { ext_dep::marker() }\n",
    );
    write_file(
        &multi_root.join("ws/rules/Cargo.toml"),
        "[package]\nname = \"ws-rules\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\nws-helper = { path = \"../helper\" }\n",
    );
    write_file(
        &multi_root.join("ws/rules/src/main.rs"),
        "fn main() {\n    let _ = ws_helper::value();\n    println!(\"{{\\\"diagnostics\\\":[]}}\");\n}\n",
    );
    write_file(&multi_root.join("src/app.ts"), "export const x = 1;\n");

    polint_cmd()
        .current_dir(multi_root)
        .env("POLINT_CACHE_STORE", "off")
        .env("POLINT_RULES_TARGET_DIR", multi_target.path())
        .env("CARGO_HOME", home.path())
        .env_remove("POLINT_RULES_PROFILE")
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_BUILD_INCREMENTAL")
        .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
        .args(["check", "--format", "json", "--fail-on", "none"])
        .assert()
        .success();

    let multi_inc = incremental_subdirs(multi_target.path(), "release");
    assert!(
        multi_inc.iter().any(|name| name.starts_with("ws_rules-")),
        "workspace rule host should compile incrementally: {multi_inc:?}"
    );
    assert!(
        multi_inc.iter().any(|name| name.starts_with("ws_helper-")),
        "workspace member crates inherit profile.release.incremental=true: {multi_inc:?}"
    );
    assert!(
        !multi_inc.iter().any(|name| name.starts_with("ext_dep-")),
        "non-workspace dependency must remain non-incremental: {multi_inc:?}"
    );
}

#[test]
fn release_incremental_directories_are_reclaimed_by_rules_target_budget() {
    let target = tempfile::tempdir().expect("rules target");
    let home = tempfile::tempdir().expect("cargo home");
    let first = fixture_workspace();
    let second = fixture_workspace();

    let check_release = |root: &Path| {
        stdout_string(
            polint_cmd()
                .current_dir(root)
                .env("POLINT_CACHE_STORE", "off")
                .env("POLINT_RULES_TARGET_DIR", target.path())
                .env("POLINT_RULES_TARGET_MAX_MB", "0")
                .env("CARGO_HOME", home.path())
                .env_remove("POLINT_RULES_PROFILE")
                .env_remove("CARGO_INCREMENTAL")
                .env_remove("CARGO_BUILD_INCREMENTAL")
                .env_remove("CARGO_PROFILE_RELEASE_INCREMENTAL")
                .args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        )
    };
    let first_pkg = static_host_package(first.path());
    let second_pkg = static_host_package(second.path());
    let first_crate = first_pkg.replace('-', "_");
    let second_crate = second_pkg.replace('-', "_");

    let first_report = check_release(first.path());
    assert!(target.path().join("release").join(&first_pkg).is_file());
    let after_first = incremental_subdirs(target.path(), "release");
    assert!(
        after_first
            .iter()
            .any(|name| name.starts_with(&format!("{first_crate}-"))),
        "first release build should leave a release incremental directory: {after_first:?}"
    );

    // Hold a lease on the first host so the second check leaves it alone.
    let lease = fs::File::open(
        target
            .path()
            .join("polint-hosts")
            .join(format!("{first_pkg}.lock")),
    )
    .expect("first host lease file");
    lease.lock_shared().expect("lock first host");
    let second_report = check_release(second.path());
    let while_leased = incremental_subdirs(target.path(), "release");
    assert!(
        while_leased
            .iter()
            .any(|name| name.starts_with(&format!("{first_crate}-"))),
        "leased host must keep its release incremental directory: {while_leased:?}"
    );
    assert!(
        while_leased
            .iter()
            .any(|name| name.starts_with(&format!("{second_crate}-"))),
        "second release host should create its own release incremental directory: {while_leased:?}"
    );

    // Release the lease and re-check the second host: the first host and its
    // release incremental directory must both be reclaimed.
    drop(lease);
    assert_eq!(check_release(second.path()), second_report);
    assert!(!target.path().join("release").join(&first_pkg).exists());
    let after_evict = incremental_subdirs(target.path(), "release");
    assert!(
        !after_evict
            .iter()
            .any(|name| name.starts_with(&format!("{first_crate}-"))),
        "evicted release host must have its release incremental directory reclaimed: {after_evict:?}"
    );
    assert!(
        after_evict
            .iter()
            .any(|name| name.starts_with(&format!("{second_crate}-"))),
        "active release host must retain its release incremental directory: {after_evict:?}"
    );

    // Re-checking the first workspace rebuilds cleanly with identical output.
    assert_eq!(check_release(first.path()), first_report);
}
