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

/// A Cargo wrapper that logs every non-`-V` invocation and delegates to real Cargo.
fn cargo_recording_invocations(directory: &Path) -> (PathBuf, PathBuf) {
    let script = directory.join("recording-cargo");
    let record = directory.join("recorded-invocations");
    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    write_file(
        &script,
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" != \"-V\" ]; then echo \"$*\" >> {}; fi\n\
             exec {real} \"$@\"\n",
            record.display()
        ),
    );
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    (script, record)
}

#[test]
fn store_off_self_contained_pack_stamps_on_first_build_and_reuses_across_check_and_inspect() {
    let workspace = fixture_workspace();
    let root = workspace.path();
    let target = tempfile::tempdir().expect("target");
    let home = tempfile::tempdir().expect("cargo home");
    let tools = tempfile::tempdir().expect("tools");
    let (fake_cargo, invocations) = cargo_that_refuses_to_compile(tools.path());

    // Replace static host so it answers both `check` and `inspect rule`.
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r##"fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("inspect") {
        println!("{{\"version\":1,\"schema\":\"https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-rule-inspect-v1.json\",\"tool\":{{\"name\":\"polint-local-rules\",\"version\":\"0.1.0\"}},\"rules\":[{{\"rule_id\":\"local/demo\",\"description\":\"demo rule\",\"severity\":\"error\",\"sdk_version\":\"0.1.0\",\"fact_views\":[],\"capabilities\":[],\"options\":{{\"common_fields\":[],\"custom_settings\":[],\"typed_schema\":null}},\"capability_support\":[]}}]}}");
        return;
    }
    println!("{{\"version\":1,\"tool\":{{\"name\":\"polint-local-rules\",\"version\":\"0.1.0\"}},\"diagnostics\":[]}}");
}
"##,
    );
    assert!(
        !root.join(".polint/rules/Cargo.lock").exists(),
        "start without a lockfile to verify first-build lockfile handling"
    );

    // 1. First run with POLINT_CACHE_STORE=off compiles, generates Cargo.lock,
    //    and writes a local stamp.
    let first_check = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", target.path())
            .env("CARGO_HOME", home.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        root.join(".polint/rules/Cargo.lock").is_file(),
        "first build must generate Cargo.lock"
    );
    let stamp_path = target.path().join("polint-store-stamp.json");
    assert!(
        stamp_path.is_file(),
        "eligible self-contained pack with POLINT_CACHE_STORE=off must write a local stamp"
    );

    // 2. Second `check` hits local stamp without invoking Cargo.
    let stamped_check = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", target.path())
            .env("CARGO_HOME", home.path())
            .env("POLINT_CARGO", &fake_cargo)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .success(),
    );
    assert!(
        !invocations.exists(),
        "warm store-off check must hit local stamp without Cargo: {}",
        fs::read_to_string(&invocations).unwrap_or_default()
    );
    assert_eq!(stamped_check, first_check);

    // 3. `inspect rule` reuses the exact same local stamp without invoking Cargo.
    let inspect_stdout = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", target.path())
            .env("CARGO_HOME", home.path())
            .env("POLINT_CARGO", &fake_cargo)
            .args(["inspect", "rule", "--format", "json"])
            .assert()
            .success(),
    );
    assert!(
        !invocations.exists(),
        "warm inspect rule must hit local stamp without Cargo: {}",
        fs::read_to_string(&invocations).unwrap_or_default()
    );
    assert!(
        inspect_stdout.contains("\"local/demo\""),
        "{inspect_stdout}"
    );

    // 4. Corrupting the stamped binary in place (same length!) must fail SHA-256
    //    verification and fall back to Cargo rather than running a modified binary.
    let stamp_bytes = fs::read(&stamp_path).expect("read stamp");
    let stamp: serde_json::Value = serde_json::from_slice(&stamp_bytes).expect("parse stamp");
    let binary_path = target
        .path()
        .join(stamp["target_relative_path"].as_str().expect("target path"));
    let original_binary = fs::read(&binary_path).expect("read binary");
    let mut tampered = original_binary.clone();
    if let Some(last) = tampered.last_mut() {
        *last ^= 0xff;
    }
    fs::write(&binary_path, &tampered).expect("write tampered binary");
    polint_cmd()
        .current_dir(root)
        .env("POLINT_CACHE_STORE", "off")
        .env("POLINT_RULES_TARGET_DIR", target.path())
        .env("CARGO_HOME", home.path())
        .env("POLINT_CARGO", &fake_cargo)
        .args(["check", "--format", "json", "--fail-on", "none"])
        .assert()
        .failure();
    assert!(
        invocations.exists(),
        "same-length tampered binary must be rejected by SHA-256 stamp verification"
    );
    fs::write(&binary_path, &original_binary).expect("restore binary");
    fs::remove_file(&invocations).expect("clear invocations");

    // 5. Invalid stamp JSON and stamp missing `local_identity` must both be rejected.
    for bad_stamp in [
        b"{not valid json".to_vec(),
        serde_json::to_vec(&serde_json::json!({
            "schema": stamp["schema"],
            "fingerprint": stamp["fingerprint"],
            "target_relative_path": stamp["target_relative_path"],
            "sha256": stamp["sha256"],
            "len": stamp["len"],
        }))
        .unwrap(),
    ] {
        let _ = fs::remove_file(&invocations);
        fs::write(&stamp_path, &bad_stamp).expect("write invalid stamp");
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", target.path())
            .env("CARGO_HOME", home.path())
            .env("POLINT_CARGO", &fake_cargo)
            .args(["check", "--format", "json", "--fail-on", "none"])
            .assert()
            .failure();
        assert!(invocations.exists(), "invalid stamp must invoke Cargo");
    }
    fs::write(&stamp_path, &stamp_bytes).expect("restore valid stamp");
    let _ = fs::remove_file(&invocations);

    // 6. Another checkout with an identical rule pack sharing the same target dir
    //    must not collide on the first checkout's local stamp identity.
    let second = tempfile::tempdir().expect("second checkout");
    for rel in [
        ".polint.toml",
        ".polint/rules/Cargo.toml",
        ".polint/rules/Cargo.lock",
        ".polint/rules/src/main.rs",
        "src/theme.ts",
    ] {
        let data = fs::read(root.join(rel)).expect("read file from first checkout");
        let dest = second.path().join(rel);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, data).unwrap();
    }
    polint_cmd()
        .current_dir(second.path())
        .env("POLINT_CACHE_STORE", "off")
        .env("POLINT_RULES_TARGET_DIR", target.path())
        .env("CARGO_HOME", home.path())
        .env("POLINT_CARGO", &fake_cargo)
        .args(["check", "--format", "json", "--fail-on", "none"])
        .assert()
        .failure();
    assert!(
        invocations.exists(),
        "a different canonical checkout must not hit another checkout's local stamp"
    );
}

#[test]
fn external_path_dependency_edit_always_executes_new_code_in_check_and_inspect() {
    let temp = tempfile::tempdir().expect("temp workspace");
    let root = temp.path();
    let target = tempfile::tempdir().expect("rules target");
    let home = tempfile::tempdir().expect("cargo home");

    write_file(
        &root.join("ext-helper/Cargo.toml"),
        "[package]\nname = \"ext-helper\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write_file(
        &root.join("ext-helper/src/lib.rs"),
        "pub fn version_tag() -> &'static str { \"external-v1\" }\n",
    );
    write_file(
        &root.join(".polint.toml"),
        "[rules]\npaths = [\".polint/rules\"]\n",
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        "[package]\nname = \"ext-dep-pack\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\next-helper = { path = \"../../ext-helper\" }\n\n[workspace]\n",
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r##"fn main() {
    let tag = ext_helper::version_tag();
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("inspect") {
        println!("{{\"version\":1,\"schema\":\"https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-rule-inspect-v1.json\",\"tool\":{{\"name\":\"ext-dep-pack\",\"version\":\"0.1.0\"}},\"rules\":[{{\"rule_id\":\"local/ext\",\"description\":\"{tag}\",\"severity\":\"error\",\"sdk_version\":\"0.1.0\",\"fact_views\":[],\"capabilities\":[],\"options\":{{\"common_fields\":[],\"custom_settings\":[],\"typed_schema\":null}},\"capability_support\":[]}}]}}");
        return;
    }
    println!("{{\"version\":1,\"tool\":{{\"name\":\"ext-dep-pack\",\"version\":\"0.1.0\"}},\"diagnostics\":[{{\"rule_id\":\"local/ext\",\"file\":\"src/app.ts\",\"severity\":\"warn\",\"message\":\"{tag}\",\"range\":{{\"start_line\":1,\"start_col\":1,\"end_line\":1,\"end_col\":2}}}}]}}");
}
"##,
    );
    write_file(&root.join("src/app.ts"), "export const x = 1;\n");

    let run = |args: &[&str]| {
        stdout_string(
            polint_cmd()
                .current_dir(root)
                .env("POLINT_CACHE_STORE", "off")
                .env("POLINT_RULES_TARGET_DIR", target.path())
                .env("CARGO_HOME", home.path())
                .args(args)
                .assert()
                .success(),
        )
    };

    let check_v1 = run(&["check", "--format", "json", "--fail-on", "none"]);
    let inspect_v1 = run(&["inspect", "rule", "--format", "json"]);
    assert!(check_v1.contains("external-v1"), "{check_v1}");
    assert!(inspect_v1.contains("external-v1"), "{inspect_v1}");
    assert!(
        !target.path().join("polint-store-stamp.json").exists(),
        "external path dependency pack must not write a local stamp"
    );

    // Even if the target directory already contains a pre-existing stamp file,
    // an external path dependency must never consult it and must rebuild on edits.
    write_file(
        &target.path().join("polint-store-stamp.json"),
        "{\"schema\":\"polint-rule-host-store-v1\",\"fingerprint\":\"dummy\",\"local_identity\":\"dummy\",\"target_relative_path\":\"debug/ext-dep-pack\",\"sha256\":\"00\",\"len\":0}",
    );
    write_file(
        &root.join("ext-helper/src/lib.rs"),
        "pub fn version_tag() -> &'static str { \"external-v2\" }\n",
    );

    let check_v2 = run(&["check", "--format", "json", "--fail-on", "none"]);
    let inspect_v2 = run(&["inspect", "rule", "--format", "json"]);
    assert!(
        check_v2.contains("external-v2") && !check_v2.contains("external-v1"),
        "check must observe edited external path dependency: {check_v2}"
    );
    assert!(
        inspect_v2.contains("external-v2") && !inspect_v2.contains("external-v1"),
        "inspect rule must observe edited external path dependency: {inspect_v2}"
    );
}

#[test]
fn positive_budget_lease_retry_budget_decrease_failed_removal_and_concurrent_checks() {
    let target = tempfile::tempdir().expect("rules target");
    let home = tempfile::tempdir().expect("cargo home");
    let tools = tempfile::tempdir().expect("tools");
    let (fake_cargo, invocations) = cargo_that_refuses_to_compile(tools.path());

    // Create two self-contained packs whose compiled binaries are each >2 MiB
    // so a positive budget of 3 MiB fits one host and exceeds with two hosts.
    let make_padded_workspace = |tag: &str| {
        let ws = fixture_workspace();
        write_file(
            &ws.path().join(".polint/rules/src/main.rs"),
            &format!(
                "#[used]\nstatic PAD: [u8; 2 * 1024 * 1024] = [0x5a; 2 * 1024 * 1024];\n\
                 fn main() {{\n    std::hint::black_box(&PAD[0]);\n    println!(\"{{{{\\\"version\\\":1,\\\"tool\\\":{{{{\\\"name\\\":\\\"padded\\\",\\\"version\\\":\\\"0.1.0\\\"}}}},\\\"diagnostics\\\":[]}}}}\");\n}}\n// {tag}\n"
            ),
        );
        ws
    };
    let first = make_padded_workspace("first");
    let second = make_padded_workspace("second");
    let first_pkg = static_host_package(first.path());
    let second_pkg = static_host_package(second.path());
    let host_bin = |pkg: &str| target.path().join("debug").join(pkg);

    let check_with = |root: &Path, budget_mb: &str, use_fake_cargo: bool| {
        let mut cmd = polint_cmd();
        cmd.current_dir(root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", target.path())
            .env("POLINT_RULES_TARGET_MAX_MB", budget_mb)
            .env("CARGO_HOME", home.path());
        if use_fake_cargo {
            cmd.env("POLINT_CARGO", &fake_cargo);
        }
        stdout_string(
            cmd.args(["check", "--format", "json", "--fail-on", "none"])
                .assert()
                .success(),
        )
    };

    // 1. Build first host under positive 4 MiB budget (fits cleanly).
    let first_report = check_with(first.path(), "4", false);
    assert!(host_bin(&first_pkg).is_file());

    // 2. Hold a shared lease on first while checking second under 4 MiB budget:
    //    both hosts together exceed 4 MiB, so first is skipped due to its lease
    //    and pending_retry stays armed.
    let lease = fs::File::open(
        target
            .path()
            .join("polint-hosts")
            .join(format!("{first_pkg}.lock")),
    )
    .expect("first host lease");
    lease.lock_shared().expect("lock first host");
    let second_report = check_with(second.path(), "4", false);
    assert!(host_bin(&first_pkg).is_file());
    assert!(host_bin(&second_pkg).is_file());

    // 3. Drop lease and re-check second WITH fake cargo (pure stamp hit!):
    //    pending_retry forces eviction scan, evicting first without rebuilding second.
    drop(lease);
    let second_stamped = check_with(second.path(), "4", true);
    assert!(!invocations.exists(), "second check must be a stamp hit");
    assert_eq!(second_stamped, second_report);
    assert!(
        !host_bin(&first_pkg).exists(),
        "released host over positive budget must be evicted on subsequent stamp hit"
    );
    assert!(host_bin(&second_pkg).is_file());

    // 4. Rebuild first under a large budget (32 MiB) so both hosts fit and target
    //    certifies clean; then decrease budget to 4 MiB on a stamp hit for first.
    assert_eq!(check_with(first.path(), "32", false), first_report);
    assert!(host_bin(&first_pkg).is_file());
    assert!(host_bin(&second_pkg).is_file());
    // Confirm clean hit at 32 MiB leaves both intact.
    assert_eq!(check_with(first.path(), "32", true), first_report);
    assert!(!invocations.exists());
    assert!(host_bin(&second_pkg).is_file());
    // Budget decrease to 4 MiB on stamp hit must force scan and evict second.
    assert_eq!(check_with(first.path(), "4", true), first_report);
    assert!(!invocations.exists());
    assert!(host_bin(&first_pkg).is_file());
    assert!(
        !host_bin(&second_pkg).exists(),
        "budget decrease must trigger eviction even on a stamp hit"
    );

    // 5. Two concurrent processes checking the same workspace share the target
    //    safely without errors.
    let spawn_check = |root: &Path| {
        let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("polint"));
        cmd.current_dir(root)
            .env(
                "CARGO_TARGET_DIR",
                repo_root().join("target/polint-cli-test-cargo"),
            )
            .env("POLINT_RULES_TARGET_DIR", target.path())
            .env("POLINT_RULES_PROFILE", "dev")
            .env("CARGO_INCREMENTAL", "0")
            .env("POLINT_FACT_CACHE", "local")
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_MAX_MB", "4")
            .env("CARGO_HOME", home.path())
            .args(["check", "--format", "json", "--fail-on", "none"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn concurrent polint")
    };
    let p1 = spawn_check(first.path());
    let p2 = spawn_check(first.path());
    let o1 = p1.wait_with_output().expect("wait p1");
    let o2 = p2.wait_with_output().expect("wait p2");
    assert!(
        o1.status.success(),
        "p1 failed: {}",
        String::from_utf8_lossy(&o1.stderr)
    );
    assert!(
        o2.status.success(),
        "p2 failed: {}",
        String::from_utf8_lossy(&o2.stderr)
    );
    assert_eq!(String::from_utf8(o1.stdout).unwrap(), first_report);
    assert_eq!(String::from_utf8(o2.stdout).unwrap(), first_report);
}

#[test]
fn polint_test_builds_once_across_fixtures_and_packs_and_preserves_errors() {
    let temp = tempfile::tempdir().expect("temp workspace");
    let root = temp.path();
    let target = tempfile::tempdir().expect("rules target");
    let home = tempfile::tempdir().expect("cargo home");
    let tools = tempfile::tempdir().expect("tools");
    let (rec_cargo, rec_log) = cargo_recording_invocations(tools.path());
    let (fake_cargo, fake_log) = cargo_that_refuses_to_compile(tools.path());

    // Self-contained rule host emitting a diagnostic when `src/bad.ts` exists.
    write_file(
        &root.join(".polint.toml"),
        "[rules]\npaths = [\".polint/rules\"]\n",
    );
    write_file(
        &root.join(".polint/rules/Cargo.toml"),
        "[package]\nname = \"multi-fixture-pack\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write_file(
        &root.join(".polint/rules/src/main.rs"),
        r##"fn main() {
    let args: Vec<String> = std::env::args().collect();
    let only_rule = args.windows(2).find(|w| w[0] == "--only-rule").map(|w| w[1].as_str()).unwrap_or("");
    if only_rule == "local/bad-file" && std::path::Path::new("src/bad.ts").is_file() {
        println!("{{\"version\":1,\"tool\":{{\"name\":\"multi-fixture-pack\",\"version\":\"0.1.0\"}},\"diagnostics\":[{{\"rule_id\":\"local/bad-file\",\"file\":\"src/bad.ts\",\"severity\":\"error\",\"message\":\"forbidden bad file\",\"range\":{{\"start_line\":1,\"start_col\":1,\"end_line\":1,\"end_col\":2}}}}]}}");
    } else {
        println!("{{\"version\":1,\"tool\":{{\"name\":\"multi-fixture-pack\",\"version\":\"0.1.0\"}},\"diagnostics\":[]}}");
    }
}
"##,
    );

    // Create 4 fixtures: 3 passing (clean, violating_a, violating_b) and 1 failing.
    write_file(
        &root.join(".polint/tests/rules/bad_file/clean/polint-test.toml"),
        "rule = \"local/bad-file\"\npaths = [\"src/**\"]\n",
    );
    write_file(
        &root.join(".polint/tests/rules/bad_file/clean/src/ok.ts"),
        "export const ok = 1;\n",
    );
    for case in ["violating_a", "violating_b"] {
        write_file(
            &root.join(format!(
                ".polint/tests/rules/bad_file/{case}/polint-test.toml"
            )),
            "rule = \"local/bad-file\"\npaths = [\"src/**\"]\n\n\
             [[expect.diagnostic]]\nrule_id = \"local/bad-file\"\nfile = \"src/bad.ts\"\nseverity = \"error\"\nmessage_contains = \"forbidden\"\n",
        );
        write_file(
            &root.join(format!(".polint/tests/rules/bad_file/{case}/src/bad.ts")),
            "export const bad = 1;\n",
        );
    }
    write_file(
        &root.join(".polint/tests/rules/bad_file/failing_case/polint-test.toml"),
        "rule = \"local/bad-file\"\npaths = [\"src/**\"]\n\n\
         [[expect.diagnostic]]\nrule_id = \"local/bad-file\"\nfile = \"src/bad.ts\"\nseverity = \"error\"\nmessage_contains = \"wrong-message\"\n",
    );
    write_file(
        &root.join(".polint/tests/rules/bad_file/failing_case/src/bad.ts"),
        "export const bad = 1;\n",
    );

    // 1. Cold `polint test` across 4 fixtures performs EXACTLY 1 Cargo build!
    let cold_out = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", target.path())
            .env("CARGO_HOME", home.path())
            .env("POLINT_CARGO", &rec_cargo)
            .args(["test", "--format", "json"])
            .assert()
            .failure(),
    );
    let cold_report: serde_json::Value = serde_json::from_str(&cold_out).expect("test json");
    assert_eq!(cold_report["summary"]["total"], 4);
    assert_eq!(cold_report["summary"]["passed"], 3);
    assert_eq!(cold_report["summary"]["failed"], 1);
    let logged = fs::read_to_string(&rec_log).expect("recorded cargo invocations");
    let build_lines: Vec<&str> = logged.lines().collect();
    assert_eq!(
        build_lines.len(),
        1,
        "polint test must make exactly 1 Cargo build decision across 4 fixtures: {build_lines:?}"
    );
    assert!(build_lines[0].starts_with("build "), "{build_lines:?}");

    // 2. Warm `polint test` hits the local stamp with ZERO Cargo invocations!
    let warm_out = stdout_string(
        polint_cmd()
            .current_dir(root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", target.path())
            .env("CARGO_HOME", home.path())
            .env("POLINT_CARGO", &fake_cargo)
            .args(["test", "--format", "json"])
            .assert()
            .failure(),
    );
    assert!(
        !fake_log.exists(),
        "warm polint test must hit local stamp without Cargo: {}",
        fs::read_to_string(&fake_log).unwrap_or_default()
    );
    assert_eq!(warm_out, cold_out);

    // 3. Multi-pack repo (2 packs across 3 passing fixtures): 1 build per pack!
    let multi_temp = tempfile::tempdir().expect("multi-pack");
    let multi_root = multi_temp.path();
    let multi_target = tempfile::tempdir().expect("multi target");
    let _ = fs::remove_file(&rec_log);
    write_file(
        &multi_root.join(".polint.toml"),
        "[rules]\npaths = [\".polint/pack-a\", \".polint/pack-b\"]\n",
    );
    for (dir, pkg, rule_id, file) in [
        ("pack-a", "pack-a-host", "local/rule-a", "src/a.ts"),
        ("pack-b", "pack-b-host", "local/rule-b", "src/b.ts"),
    ] {
        write_file(
            &multi_root.join(format!(".polint/{dir}/Cargo.toml")),
            &format!(
                "[package]\nname = \"{pkg}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n"
            ),
        );
        write_file(
            &multi_root.join(format!(".polint/{dir}/src/main.rs")),
            &format!(
                "fn main() {{\n    \
                 let args: Vec<String> = std::env::args().collect();\n    \
                 let only_rule = args.windows(2).find(|w| w[0] == \"--only-rule\").map(|w| w[1].as_str()).unwrap_or(\"\");\n    \
                 if only_rule == \"{rule_id}\" && std::path::Path::new(\"{file}\").is_file() {{\n        \
                     println!(\"{{{{\\\"version\\\":1,\\\"tool\\\":{{{{\\\"name\\\":\\\"{pkg}\\\",\\\"version\\\":\\\"0.1.0\\\"}}}},\\\"diagnostics\\\":[{{{{\\\"rule_id\\\":\\\"{rule_id}\\\",\\\"file\\\":\\\"{file}\\\",\\\"severity\\\":\\\"error\\\",\\\"message\\\":\\\"hit {pkg}\\\",\\\"range\\\":{{{{\\\"start_line\\\":1,\\\"start_col\\\":1,\\\"end_line\\\":1,\\\"end_col\\\":2}}}}}}}}]}}}}\");\n    \
                 }} else {{\n        \
                     println!(\"{{{{\\\"version\\\":1,\\\"tool\\\":{{{{\\\"name\\\":\\\"{pkg}\\\",\\\"version\\\":\\\"0.1.0\\\"}}}},\\\"diagnostics\\\":[]}}}}\");\n    \
                 }}\n\
                 }}\n"
            ),
        );
    }
    write_file(
        &multi_root.join(".polint/tests/rules/rule_a/case1/polint-test.toml"),
        "rule = \"local/rule-a\"\npaths = [\"src/**\"]\n\n\
         [[expect.diagnostic]]\nrule_id = \"local/rule-a\"\nfile = \"src/a.ts\"\nseverity = \"error\"\nmessage_contains = \"hit pack-a-host\"\n",
    );
    write_file(
        &multi_root.join(".polint/tests/rules/rule_a/case1/src/a.ts"),
        "export const a = 1;\n",
    );
    write_file(
        &multi_root.join(".polint/tests/rules/rule_b/case2/polint-test.toml"),
        "rule = \"local/rule-b\"\npaths = [\"src/**\"]\n\n\
         [[expect.diagnostic]]\nrule_id = \"local/rule-b\"\nfile = \"src/b.ts\"\nseverity = \"error\"\nmessage_contains = \"hit pack-b-host\"\n",
    );
    write_file(
        &multi_root.join(".polint/tests/rules/rule_b/case2/src/b.ts"),
        "export const b = 1;\n",
    );
    write_file(
        &multi_root.join(".polint/tests/rules/rule_b/case3/polint-test.toml"),
        "rule = \"local/rule-b\"\npaths = [\"src/**\"]\n",
    );
    write_file(
        &multi_root.join(".polint/tests/rules/rule_b/case3/src/clean.ts"),
        "export const c = 1;\n",
    );

    let multi_out = stdout_string(
        polint_cmd()
            .current_dir(multi_root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", multi_target.path())
            .env("CARGO_HOME", home.path())
            .env("POLINT_CARGO", &rec_cargo)
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let multi_report: serde_json::Value = serde_json::from_str(&multi_out).expect("multi json");
    assert_eq!(multi_report["summary"]["total"], 3);
    assert_eq!(multi_report["summary"]["passed"], 3);
    assert_eq!(multi_report["summary"]["failed"], 0);
    let multi_logged = fs::read_to_string(&rec_log).expect("multi cargo log");
    assert_eq!(
        multi_logged.lines().count(),
        2,
        "2 packs across 3 fixtures must perform exactly 2 Cargo builds: {multi_logged}"
    );

    // 4. Ambiguous multi-bin pack without `default-run` fails cleanly in `polint test`.
    let ambig_temp = tempfile::tempdir().expect("ambig");
    let ambig_root = ambig_temp.path();
    let ambig_target = tempfile::tempdir().expect("ambig target");
    write_file(
        &ambig_root.join(".polint.toml"),
        "[rules]\npaths = [\".polint/rules\"]\n",
    );
    write_file(
        &ambig_root.join(".polint/rules/Cargo.toml"),
        "[package]\nname = \"ambig-pack\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write_file(
        &ambig_root.join(".polint/rules/src/main.rs"),
        "fn main() { println!(\"{{\\\"version\\\":1,\\\"tool\\\":{{\\\"name\\\":\\\"ambig-pack\\\",\\\"version\\\":\\\"0.1.0\\\"}},\\\"diagnostics\\\":[]}}\"); }\n",
    );
    write_file(
        &ambig_root.join(".polint/rules/src/bin/extra.rs"),
        "fn main() { println!(\"{{\\\"version\\\":1,\\\"tool\\\":{{\\\"name\\\":\\\"ambig-pack\\\",\\\"version\\\":\\\"0.1.0\\\"}},\\\"diagnostics\\\":[]}}\"); }\n",
    );
    write_file(
        &ambig_root.join(".polint/tests/rules/demo/clean/polint-test.toml"),
        "rule = \"local/demo\"\npaths = [\"src/**\"]\n",
    );
    write_file(
        &ambig_root.join(".polint/tests/rules/demo/clean/src/ok.ts"),
        "export const ok = 1;\n",
    );
    let ambig_out = stdout_string(
        polint_cmd()
            .current_dir(ambig_root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", ambig_target.path())
            .env("CARGO_HOME", home.path())
            .args(["test", "--format", "json"])
            .assert()
            .failure(),
    );
    let ambig_report: serde_json::Value = serde_json::from_str(&ambig_out).expect("ambig json");
    assert_eq!(ambig_report["summary"]["failed"], 1);

    // 5. Two packs sharing the same Cargo package name must still execute
    //    both hosts accurately without one clobbering the other's binary.
    let collide_temp = tempfile::tempdir().expect("colliding-pack");
    let collide_root = collide_temp.path();
    let collide_target = tempfile::tempdir().expect("colliding target");
    write_file(
        &collide_root.join(".polint.toml"),
        "[rules]\npaths = [\".polint/pack-a\", \".polint/pack-b\"]\n",
    );
    for (dir, version, rule_id, file, msg) in [
        ("pack-a", "0.1.0", "local/rule-a", "src/a.ts", "from-pack-a"),
        ("pack-b", "0.2.0", "local/rule-b", "src/b.ts", "from-pack-b"),
    ] {
        write_file(
            &collide_root.join(format!(".polint/{dir}/Cargo.toml")),
            &format!(
                "[package]\nname = \"shared-pack-name\"\nversion = \"{version}\"\nedition = \"2024\"\n\n[workspace]\n"
            ),
        );
        write_file(
            &collide_root.join(format!(".polint/{dir}/src/main.rs")),
            &format!(
                "fn main() {{\n    \
                 let args: Vec<String> = std::env::args().collect();\n    \
                 let only_rule = args.windows(2).find(|w| w[0] == \"--only-rule\").map(|w| w[1].as_str()).unwrap_or(\"\");\n    \
                 if only_rule == \"{rule_id}\" && std::path::Path::new(\"{file}\").is_file() {{\n        \
                     println!(\"{{{{\\\"version\\\":1,\\\"tool\\\":{{{{\\\"name\\\":\\\"shared-pack-name\\\",\\\"version\\\":\\\"0.1.0\\\"}}}},\\\"diagnostics\\\":[{{{{\\\"rule_id\\\":\\\"{rule_id}\\\",\\\"file\\\":\\\"{file}\\\",\\\"severity\\\":\\\"error\\\",\\\"message\\\":\\\"{msg}\\\",\\\"range\\\":{{{{\\\"start_line\\\":1,\\\"start_col\\\":1,\\\"end_line\\\":1,\\\"end_col\\\":2}}}}}}}}]}}}}\");\n    \
                 }} else {{\n        \
                     println!(\"{{{{\\\"version\\\":1,\\\"tool\\\":{{{{\\\"name\\\":\\\"shared-pack-name\\\",\\\"version\\\":\\\"0.1.0\\\"}}}},\\\"diagnostics\\\":[]}}}}\");\n    \
                 }}\n\
                 }}\n"
            ),
        );
    }
    write_file(
        &collide_root.join(".polint/tests/rules/rule_a/case1/polint-test.toml"),
        "rule = \"local/rule-a\"\npaths = [\"src/**\"]\n\n\
         [[expect.diagnostic]]\nrule_id = \"local/rule-a\"\nfile = \"src/a.ts\"\nseverity = \"error\"\nmessage_contains = \"from-pack-a\"\n",
    );
    write_file(
        &collide_root.join(".polint/tests/rules/rule_a/case1/src/a.ts"),
        "export const a = 1;\n",
    );
    write_file(
        &collide_root.join(".polint/tests/rules/rule_b/case2/polint-test.toml"),
        "rule = \"local/rule-b\"\npaths = [\"src/**\"]\n\n\
         [[expect.diagnostic]]\nrule_id = \"local/rule-b\"\nfile = \"src/b.ts\"\nseverity = \"error\"\nmessage_contains = \"from-pack-b\"\n",
    );
    write_file(
        &collide_root.join(".polint/tests/rules/rule_b/case2/src/b.ts"),
        "export const b = 1;\n",
    );
    let collide_out = stdout_string(
        polint_cmd()
            .current_dir(collide_root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", collide_target.path())
            .env("CARGO_HOME", home.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let collide_report: serde_json::Value = serde_json::from_str(&collide_out).expect("collide");
    assert_eq!(collide_report["summary"]["total"], 2);
    assert_eq!(collide_report["summary"]["passed"], 2);
    assert_eq!(collide_report["summary"]["failed"], 0);

    // 6. An external-path-dependency pack also builds only ONCE across 3 fixtures
    //    in a single `polint test` run, yet immediately observes external edits.
    let ext_temp = tempfile::tempdir().expect("ext-test-pack");
    let ext_root = ext_temp.path();
    let ext_target = tempfile::tempdir().expect("ext target");
    let _ = fs::remove_file(&rec_log);
    write_file(
        &ext_root.join("ext-dep/Cargo.toml"),
        "[package]\nname = \"ext-dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write_file(
        &ext_root.join("ext-dep/src/lib.rs"),
        "pub fn msg() -> &'static str { \"ext-v1\" }\n",
    );
    write_file(
        &ext_root.join(".polint.toml"),
        "[rules]\npaths = [\".polint/rules\"]\n",
    );
    write_file(
        &ext_root.join(".polint/rules/Cargo.toml"),
        "[package]\nname = \"ext-test-host\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\next-dep = { path = \"../../ext-dep\" }\n\n[workspace]\n",
    );
    write_file(
        &ext_root.join(".polint/rules/src/main.rs"),
        r##"fn main() {
    let m = ext_dep::msg();
    if std::path::Path::new("src/hit.ts").is_file() {
        println!("{{\"version\":1,\"tool\":{{\"name\":\"ext-test-host\",\"version\":\"0.1.0\"}},\"diagnostics\":[{{\"rule_id\":\"local/ext\",\"file\":\"src/hit.ts\",\"severity\":\"error\",\"message\":\"{m}\",\"range\":{{\"start_line\":1,\"start_col\":1,\"end_line\":1,\"end_col\":2}}}}]}}");
    } else {
        println!("{{\"version\":1,\"tool\":{{\"name\":\"ext-test-host\",\"version\":\"0.1.0\"}},\"diagnostics\":[]}}");
    }
}
"##,
    );
    for case in ["c1", "c2", "c3"] {
        write_file(
            &ext_root.join(format!(".polint/tests/rules/ext/{case}/polint-test.toml")),
            "rule = \"local/ext\"\npaths = [\"src/**\"]\n\n\
             [[expect.diagnostic]]\nrule_id = \"local/ext\"\nfile = \"src/hit.ts\"\nseverity = \"error\"\nmessage_contains = \"ext-v1\"\n",
        );
        write_file(
            &ext_root.join(format!(".polint/tests/rules/ext/{case}/src/hit.ts")),
            "export const x = 1;\n",
        );
    }
    let ext_out = stdout_string(
        polint_cmd()
            .current_dir(ext_root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", ext_target.path())
            .env("CARGO_HOME", home.path())
            .env("POLINT_CARGO", &rec_cargo)
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let ext_report: serde_json::Value = serde_json::from_str(&ext_out).expect("ext test json");
    assert_eq!(ext_report["summary"]["total"], 3);
    assert_eq!(ext_report["summary"]["passed"], 3);
    let ext_logged = fs::read_to_string(&rec_log).expect("ext cargo log");
    assert_eq!(
        ext_logged.lines().count(),
        1,
        "external-path pack must still build only once across 3 fixtures: {ext_logged}"
    );
    // Edit external path dep and confirm next `polint test` sees the new code!
    write_file(
        &ext_root.join("ext-dep/src/lib.rs"),
        "pub fn msg() -> &'static str { \"ext-v2\" }\n",
    );
    let ext_after = stdout_string(
        polint_cmd()
            .current_dir(ext_root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", ext_target.path())
            .env("CARGO_HOME", home.path())
            .args(["test", "--format", "json"])
            .assert()
            .failure(),
    );
    let ext_after_report: serde_json::Value =
        serde_json::from_str(&ext_after).expect("ext after json");
    assert_eq!(
        ext_after_report["summary"]["failed"], 3,
        "edited external path dep must rebuild and break old expectations: {ext_after}"
    );

    // 7. Two packs with DIFFERENT `[package].name` that both declare
    //    `[[bin]] name = "rules"` share the same output binary filename and
    //    must serialize rather than clobber each other.
    let bin_collide_temp = tempfile::tempdir().expect("bin-colliding-pack");
    let bin_collide_root = bin_collide_temp.path();
    let bin_collide_target = tempfile::tempdir().expect("bin colliding target");
    write_file(
        &bin_collide_root.join(".polint.toml"),
        "[rules]\npaths = [\".polint/pack-alpha\", \".polint/pack-beta\"]\n",
    );
    for (dir, pkg, rule_id, file, msg) in [
        (
            "pack-alpha",
            "pack-alpha",
            "local/rule-alpha",
            "src/a.ts",
            "from-bin-alpha",
        ),
        (
            "pack-beta",
            "pack-beta",
            "local/rule-beta",
            "src/b.ts",
            "from-bin-beta",
        ),
    ] {
        write_file(
            &bin_collide_root.join(format!(".polint/{dir}/Cargo.toml")),
            &format!(
                "[package]\nname = \"{pkg}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
                 default-run = \"rules\"\n\n\
                 [[bin]]\nname = \"rules\"\npath = \"src/main.rs\"\n\n[workspace]\n"
            ),
        );
        write_file(
            &bin_collide_root.join(format!(".polint/{dir}/src/main.rs")),
            &format!(
                "fn main() {{\n    \
                 let args: Vec<String> = std::env::args().collect();\n    \
                 let only_rule = args.windows(2).find(|w| w[0] == \"--only-rule\").map(|w| w[1].as_str()).unwrap_or(\"\");\n    \
                 if only_rule == \"{rule_id}\" && std::path::Path::new(\"{file}\").is_file() {{\n        \
                     println!(\"{{{{\\\"version\\\":1,\\\"tool\\\":{{{{\\\"name\\\":\\\"{pkg}\\\",\\\"version\\\":\\\"0.1.0\\\"}}}},\\\"diagnostics\\\":[{{{{\\\"rule_id\\\":\\\"{rule_id}\\\",\\\"file\\\":\\\"{file}\\\",\\\"severity\\\":\\\"error\\\",\\\"message\\\":\\\"{msg}\\\",\\\"range\\\":{{{{\\\"start_line\\\":1,\\\"start_col\\\":1,\\\"end_line\\\":1,\\\"end_col\\\":2}}}}}}}}]}}}}\");\n    \
                 }} else {{\n        \
                     println!(\"{{{{\\\"version\\\":1,\\\"tool\\\":{{{{\\\"name\\\":\\\"{pkg}\\\",\\\"version\\\":\\\"0.1.0\\\"}}}},\\\"diagnostics\\\":[]}}}}\");\n    \
                 }}\n\
                 }}\n"
            ),
        );
    }
    write_file(
        &bin_collide_root.join(".polint/tests/rules/rule_alpha/case1/polint-test.toml"),
        "rule = \"local/rule-alpha\"\npaths = [\"src/**\"]\n\n\
         [[expect.diagnostic]]\nrule_id = \"local/rule-alpha\"\nfile = \"src/a.ts\"\nseverity = \"error\"\nmessage_contains = \"from-bin-alpha\"\n",
    );
    write_file(
        &bin_collide_root.join(".polint/tests/rules/rule_alpha/case1/src/a.ts"),
        "export const a = 1;\n",
    );
    write_file(
        &bin_collide_root.join(".polint/tests/rules/rule_beta/case2/polint-test.toml"),
        "rule = \"local/rule-beta\"\npaths = [\"src/**\"]\n\n\
         [[expect.diagnostic]]\nrule_id = \"local/rule-beta\"\nfile = \"src/b.ts\"\nseverity = \"error\"\nmessage_contains = \"from-bin-beta\"\n",
    );
    write_file(
        &bin_collide_root.join(".polint/tests/rules/rule_beta/case2/src/b.ts"),
        "export const b = 1;\n",
    );
    let bin_collide_out = stdout_string(
        polint_cmd()
            .current_dir(bin_collide_root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", bin_collide_target.path())
            .env("CARGO_HOME", home.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let bin_collide_report: serde_json::Value =
        serde_json::from_str(&bin_collide_out).expect("bin collide json");
    assert_eq!(bin_collide_report["summary"]["total"], 2);
    assert_eq!(bin_collide_report["summary"]["passed"], 2);
    assert_eq!(bin_collide_report["summary"]["failed"], 0);

    // 8. A fixture with its own `.cargo/config.toml` `[env]` entry must still
    //    receive that fixture's Cargo runtime environment during `polint test`.
    let fix_env_temp = tempfile::tempdir().expect("fixture-cargo-env");
    let fix_env_root = fix_env_temp.path();
    let fix_env_target = tempfile::tempdir().expect("fixture cargo env target");
    write_file(
        &fix_env_root.join(".polint.toml"),
        "[rules]\npaths = [\".polint/rules\"]\n",
    );
    write_file(
        &fix_env_root.join(".polint/rules/Cargo.toml"),
        "[package]\nname = \"fixture-env-pack\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    );
    write_file(
        &fix_env_root.join(".polint/rules/src/main.rs"),
        r##"fn main() {
    let token = std::env::var("POLINT_FIXTURE_RUNTIME_TOKEN").unwrap_or_else(|_| "missing".to_string());
    if std::path::Path::new("src/check.ts").is_file() {
        println!("{{\"version\":1,\"tool\":{{\"name\":\"fixture-env-pack\",\"version\":\"0.1.0\"}},\"diagnostics\":[{{\"rule_id\":\"local/env-check\",\"file\":\"src/check.ts\",\"severity\":\"error\",\"message\":\"token={token}\",\"range\":{{\"start_line\":1,\"start_col\":1,\"end_line\":1,\"end_col\":2}}}}]}}");
    } else {
        println!("{{\"version\":1,\"tool\":{{\"name\":\"fixture-env-pack\",\"version\":\"0.1.0\"}},\"diagnostics\":[]}}");
    }
}
"##,
    );
    write_file(
        &fix_env_root.join(".polint/tests/rules/env_check/with_cargo_env/polint-test.toml"),
        "rule = \"local/env-check\"\npaths = [\"src/**\"]\n\n\
         [[expect.diagnostic]]\nrule_id = \"local/env-check\"\nfile = \"src/check.ts\"\nseverity = \"error\"\nmessage_contains = \"token=from-fixture-cargo-config\"\n",
    );
    write_file(
        &fix_env_root.join(".polint/tests/rules/env_check/with_cargo_env/.cargo/config.toml"),
        "[env]\nPOLINT_FIXTURE_RUNTIME_TOKEN = \"from-fixture-cargo-config\"\n",
    );
    write_file(
        &fix_env_root.join(".polint/tests/rules/env_check/with_cargo_env/src/check.ts"),
        "export const x = 1;\n",
    );
    write_file(
        &fix_env_root.join(".polint/tests/rules/env_check/without_cargo_env/polint-test.toml"),
        "rule = \"local/env-check\"\npaths = [\"src/**\"]\n\n\
         [[expect.diagnostic]]\nrule_id = \"local/env-check\"\nfile = \"src/check.ts\"\nseverity = \"error\"\nmessage_contains = \"token=missing\"\n",
    );
    write_file(
        &fix_env_root.join(".polint/tests/rules/env_check/without_cargo_env/src/check.ts"),
        "export const x = 1;\n",
    );
    let fix_env_out = stdout_string(
        polint_cmd()
            .current_dir(fix_env_root)
            .env("POLINT_CACHE_STORE", "off")
            .env("POLINT_RULES_TARGET_DIR", fix_env_target.path())
            .env("CARGO_HOME", home.path())
            .args(["test", "--format", "json"])
            .assert()
            .success(),
    );
    let fix_env_report: serde_json::Value =
        serde_json::from_str(&fix_env_out).expect("fixture env json");
    assert_eq!(fix_env_report["summary"]["total"], 2);
    assert_eq!(fix_env_report["summary"]["passed"], 2);
    assert_eq!(fix_env_report["summary"]["failed"], 0);
}
