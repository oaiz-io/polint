//! Shared helpers for integration tests (`tests/*.rs`).

use assert_cmd::Command;
use std::borrow::Cow;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

pub(crate) fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .unwrap_or_else(|e| panic!("create parent dir for {}: {e}", path.display()));
    }
    let contents = unique_rule_pack_manifest_contents(path, contents);
    fs::write(path, contents.as_ref())
        .unwrap_or_else(|e| panic!("write fixture file {}: {e}", path.display()));
}

pub(crate) fn uniquify_rule_pack_manifest(path: &Path) {
    let contents = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read fixture manifest {}: {e}", path.display()));
    let rewritten = unique_rule_pack_manifest_contents(path, &contents);
    fs::write(path, rewritten.as_ref())
        .unwrap_or_else(|e| panic!("rewrite fixture manifest {}: {e}", path.display()));
}

fn unique_rule_pack_manifest_contents<'a>(path: &Path, contents: &'a str) -> Cow<'a, str> {
    if !is_rule_pack_manifest(path) {
        return Cow::Borrowed(contents);
    }

    let suffix = rule_pack_suffix(path);
    let mut changed = false;
    let rewritten = contents
        .lines()
        .map(|line| {
            for prefix in [r#"name = "polint-local-rules"#, r#"name = "polint-rules"#] {
                if let Some(rest) = line.strip_prefix(prefix)
                    && let Some(rest) = rest.strip_prefix('"')
                {
                    changed = true;
                    return format!("{prefix}-{suffix}\"{rest}");
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n");

    if changed {
        Cow::Owned(format!("{rewritten}\n"))
    } else {
        Cow::Borrowed(contents)
    }
}

fn is_rule_pack_manifest(path: &Path) -> bool {
    path.to_string_lossy()
        .replace('\\', "/")
        .ends_with("/.polint/rules/Cargo.toml")
}

/// The suffix that names the rule pack at `path` in the shared rules target
/// directory.
///
/// It is the same for the same test, test binary, and fixture layout on every
/// run, so a re-run rebuilds that test's rule host in place rather than adding
/// another one per temporary directory; tests that run at the same time get
/// different names, so they never build over each other's host. A path outside
/// a temporary directory, or code not running on a named test thread, falls
/// back to a suffix of the whole path.
pub(crate) fn rule_pack_suffix(path: &Path) -> String {
    let thread = std::thread::current();
    let test = thread.name().filter(|name| *name != "main");
    let mut components = path.components();
    let in_temp_dir = components
        .by_ref()
        .any(|component| component.as_os_str().to_string_lossy().starts_with(".tmp"));
    let fixture = components.as_path();
    let identity = match test {
        Some(test) if in_temp_dir => {
            let binary = std::env::current_exe()
                .ok()
                .and_then(|exe| {
                    exe.file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                })
                .unwrap_or_default();
            format!("{binary}\0{test}\0{}", fixture.to_string_lossy())
        }
        _ => path.to_string_lossy().into_owned(),
    };
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in identity.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

pub(crate) fn stdout_json(assert: assert_cmd::assert::Assert) -> serde_json::Value {
    let stdout = String::from_utf8(assert.get_output().stdout.clone())
        .expect("polint stdout should be valid UTF-8");
    serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("stdout was not parseable JSON: {error}\nstdout:\n{stdout}"))
}

pub(crate) fn stdout_string(assert: assert_cmd::assert::Assert) -> String {
    String::from_utf8(assert.get_output().stdout.clone())
        .expect("polint stdout should be valid UTF-8")
}

pub(crate) fn cache_json_count(root: &Path) -> usize {
    let cache_dir = root.join(".polint/cache");
    if !cache_dir.exists() {
        return 0;
    }
    cache_json_count_in(&cache_dir)
}

fn cache_json_count_in(path: &Path) -> usize {
    fs::read_dir(path)
        .unwrap_or_else(|e| panic!("read cache dir {}: {e}", path.display()))
        .map(|entry| {
            let entry = entry.unwrap_or_else(|e| panic!("read cache entry: {e}"));
            let path = entry.path();
            if path.is_dir() {
                cache_json_count_in(&path)
            } else if path
                .extension()
                .is_some_and(|ext| ext == "json" || ext == "bin")
            {
                1
            } else {
                0
            }
        })
        .sum()
}

pub(crate) fn diagnostic_files(value: &serde_json::Value, rule_id: &str) -> Vec<String> {
    diagnostics(value)
        .iter()
        .filter(|diagnostic| diagnostic["rule_id"] == rule_id)
        .map(|diagnostic| {
            diagnostic["file"]
                .as_str()
                .unwrap_or_else(|| {
                    panic!("expected diagnostic.file to be a string, got: {diagnostic:#?}")
                })
                .to_string()
        })
        .collect()
}

pub(crate) fn diagnostics(value: &serde_json::Value) -> &[serde_json::Value] {
    value["diagnostics"].as_array().unwrap_or_else(|| {
        panic!("expected polint JSON report with diagnostics array, got: {value:?}")
    })
}

pub(crate) fn diagnostic_has_evidence(
    diagnostic: &serde_json::Value,
    label: &str,
    value: &str,
) -> bool {
    diagnostic["evidence"].as_array().is_some_and(|evidence| {
        evidence.iter().any(|item| {
            item["label"] == label
                && item["value"]
                    .as_str()
                    .is_some_and(|actual| actual.contains(value))
        })
    })
}

pub(crate) fn diagnostics_for_rule<'a>(
    value: &'a serde_json::Value,
    rule_id: &str,
) -> Vec<&'a serde_json::Value> {
    diagnostics(value)
        .iter()
        .filter(|diagnostic| diagnostic["rule_id"] == rule_id)
        .collect()
}

pub(crate) fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("polint crate should live under crates/")
        .to_path_buf()
}

fn shared_cargo_target_dir() -> PathBuf {
    repo_root().join("target/polint-cli-test-cargo")
}

pub(crate) fn shared_rules_target_dir() -> PathBuf {
    repo_root().join("target/polint-cli-test-rules")
}

/// Remove only the root-package binaries, build scripts, deps, fingerprints,
/// and incremental directories for `target_names` inside `target_dir`, leaving
/// compiled third-party and `polint` dependency crates intact for reuse.
pub(crate) fn remove_rule_host_root_artifacts(target_dir: &Path, target_names: &[&str]) {
    let crate_names: Vec<String> = target_names
        .iter()
        .map(|name| name.replace('-', "_"))
        .collect();
    // Long crate names produce truncated-prefix `.rcgu.o` object files in
    // `deps/` whose full crate name appears as `.{crate_name}.`.
    let dotted_crate_names: Vec<String> = crate_names
        .iter()
        .map(|crate_name| format!(".{crate_name}."))
        .collect();
    // Cargo names `.fingerprint/`, `build/`, and `deps/` units
    // `<name>-<hex hash>` (with an optional extension), while rustc names
    // `incremental/` session directories `<crate>-<base-36 id>`. Requiring the
    // expected suffix alphabet prevents matching a sibling package whose name
    // merely shares a prefix.
    let has_unit_suffix = |entry_name: &str, prefix: &str, hex_only: bool| {
        entry_name
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix('-'))
            .map(|rest| rest.split('.').next().unwrap_or_default())
            .is_some_and(|id| {
                !id.is_empty()
                    && if hex_only {
                        id.bytes().all(|b| b.is_ascii_hexdigit())
                    } else {
                        id.bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                    }
            })
    };
    let Ok(profiles) = fs::read_dir(target_dir) else {
        return;
    };
    for profile_entry in profiles.flatten() {
        let profile_dir = profile_entry.path();
        if !profile_dir.join(".fingerprint").is_dir() {
            continue;
        }
        for (subdir, use_crate_name, hex_only) in [
            (".fingerprint", false, true),
            ("build", false, true),
            ("deps", true, true),
            ("incremental", true, false),
        ] {
            let dir = profile_dir.join(subdir);
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let library = name.strip_prefix("lib").unwrap_or(&name);
                let matches = if use_crate_name {
                    crate_names.iter().any(|prefix| {
                        has_unit_suffix(&name, prefix, hex_only)
                            || (subdir == "deps" && has_unit_suffix(library, prefix, hex_only))
                    }) || (subdir == "deps"
                        && dotted_crate_names
                            .iter()
                            .any(|marker| name.contains(marker.as_str())))
                } else {
                    target_names
                        .iter()
                        .any(|prefix| has_unit_suffix(&name, prefix, hex_only))
                        || crate_names
                            .iter()
                            .any(|prefix| has_unit_suffix(&name, prefix, hex_only))
                };
                if matches {
                    remove_path_best_effort(&entry.path());
                }
            }
        }
        let Ok(entries) = fs::read_dir(&profile_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let stem = name.split('.').next().unwrap_or_default();
            if target_names.contains(&stem)
                || crate_names.iter().any(|crate_name| crate_name == stem)
            {
                remove_path_best_effort(&entry.path());
            }
        }
    }
}

fn remove_path_best_effort(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.is_dir() {
        let _ = fs::remove_dir_all(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

/// Acquires a shared lease on `target_dir/polint-hosts/{package}.lock` using
/// the same locking protocol as `rules_budget`, preventing concurrent test
/// processes from evicting this host while the test still invokes its binary.
fn acquire_host_lease(target_dir: &Path, package: &str) -> Option<File> {
    let leases_dir = target_dir.join("polint-hosts");
    fs::create_dir_all(&leases_dir).ok()?;
    let path = leases_dir.join(format!("{package}.lock"));
    for _ in 0..8 {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .ok()?;
        file.lock_shared().ok()?;
        if is_same_lease_file(&file, &path) {
            let _ = file.set_modified(SystemTime::now());
            return Some(file);
        }
    }
    None
}

#[cfg(unix)]
fn is_same_lease_file(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), fs::metadata(path)) {
        (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_same_lease_file(_file: &File, path: &Path) -> bool {
    path.is_file()
}

/// Clears a test's root rule-host artifacts from a shared target directory
/// before building and again when dropped, while holding a shared lease in
/// `polint-hosts/<package>.lock` so concurrent budget sweeps cannot evict the
/// host binary mid-test and compiled dependencies stay warm.
#[must_use]
pub(crate) struct RuleHostRootArtifactGuard {
    target_dir: PathBuf,
    target_names: Vec<String>,
    lease: Option<File>,
}

impl RuleHostRootArtifactGuard {
    pub(crate) fn new(
        target_dir: PathBuf,
        package_name: String,
        extra_targets: Vec<String>,
    ) -> Self {
        let lease = acquire_host_lease(&target_dir, &package_name);
        let mut target_names = Vec::with_capacity(1 + extra_targets.len());
        target_names.push(package_name);
        target_names.extend(extra_targets);
        let refs: Vec<&str> = target_names.iter().map(String::as_str).collect();
        remove_rule_host_root_artifacts(&target_dir, &refs);
        Self {
            target_dir,
            target_names,
            lease,
        }
    }
}

impl Drop for RuleHostRootArtifactGuard {
    fn drop(&mut self) {
        let refs: Vec<&str> = self.target_names.iter().map(String::as_str).collect();
        remove_rule_host_root_artifacts(&self.target_dir, &refs);
        // Release the shared lease after removing our own root outputs so no
        // concurrent eviction races this cleanup and future sweeps can lock.
        drop(self.lease.take());
    }
}

pub(crate) fn cargo_cmd() -> Command {
    let mut command = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string()));
    command.env("CARGO_INCREMENTAL", "0");
    command.env("CARGO_TARGET_DIR", shared_cargo_target_dir());
    command.env("POLINT_RULES_TARGET_DIR", shared_rules_target_dir());
    command.env("POLINT_RULES_PROFILE", "dev");
    command.env("POLINT_CACHE_STORE", "off");
    command.env("POLINT_FACT_CACHE", "local");
    command
}

pub(crate) fn polint_cmd() -> Command {
    let mut command = Command::cargo_bin("polint").unwrap();
    command.env("CARGO_INCREMENTAL", "0");
    command.env("CARGO_TARGET_DIR", shared_cargo_target_dir());
    command.env("POLINT_RULES_TARGET_DIR", shared_rules_target_dir());
    command.env("POLINT_RULES_PROFILE", "dev");
    // A test never reaches the developer's machine-global stores: the suite
    // would fill them with artifacts nothing else will ask for, and a run's
    // result must not depend on what another checkout left there. The tests
    // that cover sharing point these at isolated directories of their own.
    command.env("POLINT_CACHE_STORE", "off");
    command.env("POLINT_FACT_CACHE", "local");
    command.env_remove("POLINT_JOBS");
    command
}

pub(crate) fn polint_help(args: &[&str]) -> String {
    static TOP_LEVEL: OnceLock<String> = OnceLock::new();
    static CHECK: OnceLock<String> = OnceLock::new();
    static INSPECT: OnceLock<String> = OnceLock::new();
    static INSPECT_RULE: OnceLock<String> = OnceLock::new();
    static TEST: OnceLock<String> = OnceLock::new();
    static CACHE: OnceLock<String> = OnceLock::new();
    static CACHE_STATUS: OnceLock<String> = OnceLock::new();

    let cache = match args {
        ["--help"] => &TOP_LEVEL,
        ["check", "--help"] => &CHECK,
        ["inspect", "--help"] => &INSPECT,
        ["inspect", "rule", "--help"] => &INSPECT_RULE,
        ["test", "--help"] => &TEST,
        ["cache", "--help"] => &CACHE,
        ["cache", "status", "--help"] => &CACHE_STATUS,
        _ => panic!("unsupported cached polint help command: {args:?}"),
    };

    cache
        .get_or_init(|| stdout_string(polint_cmd().args(args.iter().copied()).assert().success()))
        .clone()
}

pub(crate) fn shared_fixture_root() -> &'static Path {
    static SHARED_FIXTURE: OnceLock<tempfile::TempDir> = OnceLock::new();

    SHARED_FIXTURE
        .get_or_init(|| {
            let fixture = tempfile::tempdir().expect("create shared CLI fixture");
            polint_cmd()
                .current_dir(fixture.path())
                .arg("init")
                .assert()
                .success();
            polint_cmd()
                .current_dir(fixture.path())
                .args(["new-rule", "ts", "no-raw-colors"])
                .assert()
                .success();
            fixture
        })
        .path()
}

pub(crate) fn fixture_workspace() -> tempfile::TempDir {
    let workspace = tempfile::tempdir().expect("create CLI fixture workspace");
    copy_dir_contents(shared_fixture_root(), workspace.path());
    workspace
}

fn copy_dir_contents(source: &Path, destination: &Path) {
    for entry in fs::read_dir(source)
        .unwrap_or_else(|error| panic!("read shared fixture {}: {error}", source.display()))
    {
        let entry = entry.expect("read shared fixture entry");
        let source_path = entry.path();
        let destination_path = destination.join(entry.file_name());
        if source_path.is_dir() {
            fs::create_dir_all(&destination_path).unwrap_or_else(|error| {
                panic!(
                    "create fixture directory {}: {error}",
                    destination_path.display()
                )
            });
            copy_dir_contents(&source_path, &destination_path);
        } else {
            fs::copy(&source_path, &destination_path).unwrap_or_else(|error| {
                panic!(
                    "copy fixture file {} to {}: {error}",
                    source_path.display(),
                    destination_path.display()
                )
            });
        }
    }
}

fn example_rule_cmd(package: &'static str) -> Command {
    static EXAMPLE_RULES_BUILT: OnceLock<()> = OnceLock::new();

    EXAMPLE_RULES_BUILT.get_or_init(|| {
        cargo_cmd()
            .current_dir(repo_root())
            .args([
                "build",
                "--quiet",
                "--package",
                "polint-example-ts-design-tokens-rule",
                "--package",
                "polint-example-ts-complexity-rule",
                "--package",
                "polint-example-go-import-boundaries-rule",
                "--package",
                "polint-example-go-branch-obligations-rule",
            ])
            .assert()
            .success();
    });

    let executable = shared_cargo_target_dir()
        .join("debug")
        .join(format!("{package}{}", std::env::consts::EXE_SUFFIX));
    let mut command = Command::new(executable);
    command.env("CARGO_INCREMENTAL", "0");
    command.env("POLINT_ENGINE_BIN", env!("CARGO_BIN_EXE_polint"));
    command.env("CARGO_TARGET_DIR", shared_cargo_target_dir());
    command.env("POLINT_RULES_TARGET_DIR", shared_rules_target_dir());
    command.env("POLINT_RULES_PROFILE", "dev");
    command.env("POLINT_CACHE_STORE", "off");
    command.env("POLINT_FACT_CACHE", "local");
    command
}

pub(crate) fn raw_color_rule_cmd() -> Command {
    example_rule_cmd("polint-example-ts-design-tokens-rule")
}

pub(crate) fn ts_complexity_rule_cmd() -> Command {
    example_rule_cmd("polint-example-ts-complexity-rule")
}

pub(crate) fn go_import_boundaries_rule_cmd() -> Command {
    example_rule_cmd("polint-example-go-import-boundaries-rule")
}

pub(crate) fn go_branch_obligations_rule_cmd() -> Command {
    example_rule_cmd("polint-example-go-branch-obligations-rule")
}

pub(crate) fn write_phase8_raw_color_fixture(root: &Path, severity: &str) {
    write_file(
        &root.join(".polint.toml"),
        &format!(
            r##"
[profiles.phase8]
rules = ["local/no-raw-colors"]

[[rules.config]]
id = "local/no-raw-colors"
severity = "{severity}"
files = ["**/*.tsx"]
"##
        ),
    );
    write_file(
        &root.join("component.tsx"),
        "export function Button() { return <button style={{ color: \"#ff00aa\" }}>Pay</button>; }\n",
    );
}
