use super::{polint_cmd, stdout_json, stdout_string, write_file, write_syntax_cache_rule_repo};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

struct Worktrees {
    _temp: tempfile::TempDir,
    primary: PathBuf,
    linked: PathBuf,
    home: PathBuf,
}

fn git(root: &Path, args: &[&str]) {
    let result = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .args([
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=test@example.com",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "git {args:?}: {result:?}");
}

impl Worktrees {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let primary = base.join("primary checkout");
        let linked = base.join("linked checkout");
        let home = base.join("user");
        fs::create_dir(&home).unwrap();
        write_syntax_cache_rule_repo(&primary, "shared");
        git(&primary, &["init", "-q"]);
        git(&primary, &["add", "."]);
        git(&primary, &["commit", "-qm", "fixture"]);
        git(
            &primary,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().unwrap(),
                "HEAD",
            ],
        );
        Self {
            _temp: temp,
            primary,
            linked,
            home,
        }
    }

    fn command(&self, repo: &Path) -> assert_cmd::Command {
        let mut command = polint_cmd();
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        command
            .current_dir(repo)
            .env(
                "CARGO_HOME",
                std::env::var_os("CARGO_HOME").unwrap_or_else(|| home.join(".cargo").into()),
            )
            .env(
                "RUSTUP_HOME",
                std::env::var_os("RUSTUP_HOME").unwrap_or_else(|| home.join(".rustup").into()),
            )
            .env("HOME", &self.home)
            .env("XDG_CACHE_HOME", self.home.join("cache"))
            .env("POLINT_JOBS", "2");
        for name in [
            "POLINT_CACHE_DIR",
            "POLINT_FACT_CACHE",
            "POLINT_FACT_CACHE_MAX_MB",
            "CI",
            "GITHUB_ACTIONS",
            "GIT_DIR",
            "GIT_COMMON_DIR",
            "GIT_WORK_TREE",
            "POLINT_GIT",
        ] {
            command.env_remove(name);
        }
        command
    }

    fn status(&self, repo: &Path) -> serde_json::Value {
        stdout_json(
            self.command(repo)
                .env_remove("POLINT_RULES_TARGET_DIR")
                .args(["cache", "status", "--format", "json"])
                .assert()
                .success(),
        )
    }

    fn family(&self, repo: &Path) -> PathBuf {
        let status = self.status(repo);
        PathBuf::from(
            status["shared_syntax"]["family_path"]
                .as_str()
                .unwrap_or_else(|| panic!("{status}")),
        )
    }

    fn check(&self, repo: &Path, disabled: bool) -> String {
        let mut command = self.command(repo);
        command.args(["check", "--format", "json", "--fail-on", "none"]);
        if disabled {
            command.arg("--no-cache");
        }
        stdout_string(command.assert().success())
    }

    fn sample(&self, repo: &Path, disabled: bool) -> String {
        let mut command = self.command(repo);
        command.args(["facts", "sample", "--cap", "function_metrics"]);
        if disabled {
            command.arg("--no-cache");
        }
        stdout_string(command.assert().success())
    }
}

fn records(family: &Path, category: &str) -> BTreeMap<PathBuf, u64> {
    fs::read_dir(family.join(category))
        .unwrap()
        .map(|record| {
            let record = record.unwrap();
            let name = record.file_name();
            let name = name.to_str().unwrap();
            assert!(
                !name.starts_with(".polint-btmp-"),
                "abandoned temporary file in {category}: {name}"
            );
            assert_eq!(record.path().extension().unwrap(), "bin");
            (record.path(), record.metadata().unwrap().ino())
        })
        .collect()
}

fn records_if_present(family: &Path, category: &str) -> BTreeMap<PathBuf, u64> {
    if family.join(category).exists() {
        records(family, category)
    } else {
        BTreeMap::new()
    }
}

fn two_branch_fixture() -> (Worktrees, PathBuf, String, String) {
    let trees = Worktrees::new();
    let family = trees.family(&trees.primary);
    write_file(
        &trees.linked.join("src/app.ts"),
        "export function changed() { return 7 }\n",
    );
    write_file(
        &trees.linked.join("src/main.go"),
        "package main\nfunc changed() {}\n",
    );
    let original = trees.sample(&trees.primary, true);
    let edited = trees.sample(&trees.linked, true);
    assert_ne!(original, edited);
    assert!(
        original.contains("main.go") && original.contains("app.ts"),
        "{original}"
    );
    assert!(
        edited.contains("main.go") && edited.contains("app.ts") && edited.contains("changed"),
        "{edited}"
    );
    (trees, family, original, edited)
}

fn run_parallel_waves(trees: &Worktrees, original: &str, edited: &str) {
    for workers in [8, 4] {
        let barrier = std::sync::Barrier::new(workers);
        std::thread::scope(|scope| {
            for index in 0..workers {
                let (repo, expected) = if index % 2 == 0 {
                    (&trees.primary, original)
                } else {
                    (&trees.linked, edited)
                };
                let fixture = trees;
                let start = &barrier;
                scope.spawn(move || {
                    start.wait();
                    assert_eq!(fixture.sample(repo, false), expected);
                });
            }
        });
    }
}

fn init_empty_shared_store(family: &Path) -> PathBuf {
    let root = family.parent().unwrap();
    let facts = root.parent().unwrap();
    let user_cache = facts.parent().unwrap();
    let cache_base = user_cache.parent().unwrap();
    fs::create_dir_all(cache_base).unwrap();
    for dir in [user_cache, facts, root] {
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let gate = root.join("gate");
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut header = [0_u8; 16];
    header[..8].copy_from_slice(&now_secs.to_le_bytes());
    fs::write(&gate, header).unwrap();
    fs::set_permissions(&gate, fs::Permissions::from_mode(0o600)).unwrap();
    gate
}

#[test]
fn linked_rule_hosts_reuse_both_languages_and_repair_corruption() {
    let trees = Worktrees::new();
    let family = trees.family(&trees.primary);
    assert_eq!(family, trees.family(&trees.linked));
    for root in [&trees.primary, &trees.linked] {
        write_file(&root.join("src/broken.go"), "package broken\nfunc bad( {\n");
        write_file(&root.join("src/broken.ts"), "export const value = ;\n");
    }
    let baseline = trees.check(&trees.primary, true);
    assert!(
        baseline.contains("parser/go") && baseline.contains("parser/ts"),
        "{baseline}"
    );
    assert!(!family.parent().unwrap().exists());
    assert_eq!(trees.check(&trees.primary, false), baseline);
    let layers = records(&family, "layers");
    let files = records(&family, "analysis");
    // src/main.go, src/broken.go, src/app.ts, and src/broken.ts hash to four
    // distinct syntax shards, so each populates its own shard record.
    assert_eq!(layers.len(), 4);
    assert_eq!(files.len(), 4);
    assert_eq!(trees.check(&trees.linked, false), baseline);
    assert_eq!(records(&family, "layers"), layers);
    assert_eq!(records(&family, "analysis"), files);
    for path in layers.keys().chain(files.keys()) {
        let mut bytes = fs::read(path).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(trees.primary.to_str().unwrap()));
        bytes[7] ^= 0x80;
        fs::write(path, bytes).unwrap();
    }
    assert_eq!(trees.check(&trees.linked, false), baseline);
    let repaired = records(&family, "layers");
    assert_ne!(repaired, layers);
    assert_ne!(records(&family, "analysis"), files);
    assert_eq!(trees.check(&trees.primary, false), baseline);
    assert_eq!(records(&family, "layers"), repaired);
    assert_eq!(
        trees.status(&trees.linked)["shared_syntax"]["family_files"],
        8
    );
}

#[test]
fn branches_coexist_across_parallel_reads_and_publication() {
    let (trees, family, original, edited) = two_branch_fixture();
    assert!(!family.parent().unwrap().exists());

    // Genuine cold start with no prewarming: every worker must produce exact
    // branch-isolated results while contending for bootstrap and publication.
    run_parallel_waves(&trees, &original, &edited);

    let gate = family.parent().unwrap().join("gate");
    assert!(gate.is_file());
    assert!(fs::metadata(&gate).unwrap().len() >= 16);

    let burst_layers = records_if_present(&family, "layers");
    let burst_files = records_if_present(&family, "analysis");
    assert!(!burst_layers.is_empty() && burst_layers.len() <= 4);
    assert!(burst_files.len() <= 4);

    // Quiescent runs converge to all four layer snapshots and reuse them cleanly
    // across alternating branches even if best-effort file caching contended.
    assert_eq!(trees.sample(&trees.primary, false), original);
    assert_eq!(trees.sample(&trees.linked, false), edited);
    let generations = records(&family, "layers");
    assert_eq!(generations.len(), 4);
    assert!(records_if_present(&family, "analysis").len() <= 4);
    for (repo, expected) in [
        (&trees.primary, &original),
        (&trees.linked, &edited),
        (&trees.primary, &original),
    ] {
        assert_eq!(&trees.sample(repo, false), expected);
        assert_eq!(records(&family, "layers"), generations);
    }
}

#[test]
fn parallel_branches_publish_exact_records_when_maintenance_is_deferred() {
    let (trees, family, original, edited) = two_branch_fixture();
    let gate = init_empty_shared_store(&family);
    assert_eq!(
        trees.status(&trees.primary)["shared_syntax"]["family_files"],
        0
    );

    // Hold a shared lease across the parallel waves so concurrent readers and
    // writers race freely without exclusive maintenance interrupting batches.
    let lease = fs::File::options()
        .read(true)
        .write(true)
        .open(&gate)
        .unwrap();
    lease.try_lock_shared().unwrap();
    run_parallel_waves(&trees, &original, &edited);
    drop(lease);

    let generations = records(&family, "layers");
    let files = records(&family, "analysis");
    assert_eq!(generations.len(), 4);
    assert_eq!(files.len(), 4);
    for (repo, expected) in [
        (&trees.primary, &original),
        (&trees.linked, &edited),
        (&trees.primary, &original),
    ] {
        assert_eq!(&trees.sample(repo, false), expected);
        assert_eq!(records(&family, "layers"), generations);
        assert_eq!(records(&family, "analysis"), files);
    }

    // Remove every layer snapshot and verify both branches reconstruct their
    // Go and TypeScript layers while preserving all four per-file inodes.
    for path in generations.keys() {
        fs::remove_file(path).unwrap();
    }
    assert_eq!(trees.sample(&trees.primary, false), original);
    assert_eq!(records(&family, "analysis"), files);
    assert_eq!(records(&family, "layers").len(), 2);

    assert_eq!(trees.sample(&trees.linked, false), edited);
    assert_eq!(records(&family, "analysis"), files);
    let reconstructed = records(&family, "layers");
    assert_eq!(reconstructed.len(), 4);
    assert!(reconstructed.keys().eq(generations.keys()));
}

#[test]
fn pressure_defers_across_processes_and_retries_without_changing_results() {
    let trees = Worktrees::new();
    let family = trees.family(&trees.primary);
    let gate = family.parent().unwrap().join("gate");
    trees.sample(&trees.primary, false);
    for index in 0..280 {
        write_file(
            &trees.linked.join(format!("src/extra{index}.ts")),
            &format!("export function extra{index}() {{ return {index} }}\n"),
        );
    }
    let baseline = trees.sample(&trees.linked, true);
    let constrained = || {
        stdout_string(
            trees
                .command(&trees.linked)
                .env("POLINT_FACT_CACHE_MAX_MB", "1")
                .args(["facts", "sample", "--cap", "function_metrics"])
                .assert()
                .success(),
        )
    };
    let lease = fs::File::options()
        .read(true)
        .write(true)
        .open(gate)
        .unwrap();
    lease.try_lock_shared().unwrap();
    assert_eq!(constrained(), baseline);
    let usage = || {
        trees.status(&trees.linked)["shared_syntax"]["charged_bytes"]
            .as_u64()
            .unwrap()
    };
    assert!(usage() > 1_048_576);
    lease.unlock().unwrap();
    lease.try_lock().unwrap();
    let before = records(&family, "layers");
    assert_eq!(constrained(), baseline);
    assert_eq!(records(&family, "layers"), before);
    drop(lease);
    assert_eq!(constrained(), baseline);
    assert!(usage() <= 1_048_576 * 4 / 5);
    assert_eq!(constrained(), baseline);
    assert!(usage() <= 1_048_576);
}

#[test]
fn routing_isolates_clones_subprojects_ci_and_overrides() {
    let trees = Worktrees::new();
    let family = trees.family(&trees.primary);
    let subproject = trees.primary.join("src");
    assert_ne!(family, trees.family(&subproject));
    assert_eq!(
        trees.family(&subproject),
        trees.family(&trees.linked.join("src"))
    );
    let clone = trees.home.join("clone");
    git(
        &trees.primary,
        &["clone", "-q", ".", clone.to_str().unwrap()],
    );
    assert_ne!(family, trees.family(&clone));
    for (key, value) in [
        ("CI", "1"),
        ("GITHUB_ACTIONS", "true"),
        ("POLINT_FACT_CACHE", "local"),
        ("POLINT_FACT_CACHE", "unknown"),
        ("POLINT_FACT_CACHE_MAX_MB", "0"),
        ("POLINT_FACT_CACHE_MAX_MB", "invalid"),
        ("POLINT_FACT_CACHE_MAX_MB", "18446744073709551615"),
        ("POLINT_CACHE_DIR", "other"),
        ("POLINT_GIT", "missing-git-for-test"),
    ] {
        trees
            .command(&trees.primary)
            .env(key, value)
            .args(["facts", "sample", "--cap", "function_metrics"])
            .assert()
            .success();
        assert!(
            !family.parent().unwrap().exists(),
            "unexpected shared store for {key}"
        );
    }
    assert!(
        trees
            .primary
            .join(".polint/cache/layers/manifests")
            .is_dir()
    );
    assert!(trees.primary.join("other/layers/manifests").is_dir());
}

#[test]
fn copied_git_markers_and_unsafe_cache_ancestors_fall_back_locally() {
    let trees = Worktrees::new();
    let family = trees.family(&trees.primary);
    let root = family.parent().unwrap();
    let user_cache = root.parent().unwrap().parent().unwrap();
    let unrelated = trees.home.join("unrelated");
    fs::create_dir(&unrelated).unwrap();
    assert!(trees.status(&unrelated)["shared_syntax"].is_null());
    fs::copy(trees.linked.join(".git"), unrelated.join(".git")).unwrap();
    assert!(trees.status(&unrelated)["shared_syntax"].is_null());

    let baseline = trees.sample(&trees.primary, true);
    fs::create_dir_all(user_cache.parent().unwrap()).unwrap();
    symlink(&unrelated, user_cache).unwrap();
    assert_eq!(trees.sample(&trees.primary, false), baseline);
    assert!(trees.status(&trees.primary)["shared_syntax"].is_null());
    assert!(!unrelated.join("facts").exists());
    fs::remove_file(user_cache).unwrap();

    // Group-writable container directory is rejected.
    fs::create_dir(user_cache).unwrap();
    fs::set_permissions(user_cache, fs::Permissions::from_mode(0o775)).unwrap();
    assert_eq!(trees.sample(&trees.linked, false), baseline);
    assert!(trees.status(&trees.linked)["shared_syntax"].is_null());
    assert!(!root.exists());

    // Non-private `facts` directory (without `v1`) is rejected consistently by status and checks.
    fs::set_permissions(user_cache, fs::Permissions::from_mode(0o755)).unwrap();
    let facts_dir = root.parent().unwrap();
    fs::create_dir(facts_dir).unwrap();
    fs::set_permissions(facts_dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(trees.status(&trees.linked)["shared_syntax"].is_null());
    assert_eq!(trees.sample(&trees.linked, false), baseline);
    assert!(!root.exists());
    fs::remove_dir(facts_dir).unwrap();

    // Pre-existing owner-only writable `0o755` container directory (`.../polint`) works
    // and creates strictly private `0o700` `facts/` and `facts/v1/` directories beneath it.
    assert!(!trees.status(&trees.primary)["shared_syntax"].is_null());
    assert_eq!(trees.sample(&trees.primary, false), baseline);
    assert_eq!(
        fs::symlink_metadata(facts_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o077,
        0
    );
    assert_eq!(
        fs::symlink_metadata(root).unwrap().permissions().mode() & 0o077,
        0
    );

    // Non-private `gate` is rejected consistently by status and checks.
    let gate = root.join("gate");
    fs::set_permissions(&gate, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(trees.status(&trees.linked)["shared_syntax"].is_null());
    assert_eq!(trees.sample(&trees.linked, false), baseline);
    for repo in [&trees.primary, &trees.linked] {
        assert!(repo.join(".polint/cache/layers/manifests").is_dir());
    }
}

#[test]
fn symlinked_cache_parent_works_and_symlinked_repo_containment_is_rejected() {
    let trees = Worktrees::new();
    let base = trees.home.parent().unwrap();
    let symlink_home = base.join("symlink-home");
    symlink(&trees.home, &symlink_home).unwrap();
    let baseline = trees.sample(&trees.primary, true);

    let run_with_home = |repo: &Path, home: &Path| {
        stdout_string(
            trees
                .command(repo)
                .env("HOME", home)
                .env("XDG_CACHE_HOME", home.join("cache"))
                .args(["facts", "sample", "--cap", "function_metrics"])
                .assert()
                .success(),
        )
    };
    let status_with_home = |repo: &Path, home: &Path| {
        stdout_json(
            trees
                .command(repo)
                .env("HOME", home)
                .env("XDG_CACHE_HOME", home.join("cache"))
                .env_remove("POLINT_RULES_TARGET_DIR")
                .args(["cache", "status", "--format", "json"])
                .assert()
                .success(),
        )
    };

    assert_eq!(run_with_home(&trees.primary, &symlink_home), baseline);
    let primary_status = status_with_home(&trees.primary, &symlink_home);
    let family = PathBuf::from(
        primary_status["shared_syntax"]["family_path"]
            .as_str()
            .unwrap_or_else(|| panic!("{primary_status}")),
    );
    let layers = records(&family, "layers");
    assert_eq!(layers.len(), 2);
    assert_eq!(run_with_home(&trees.linked, &symlink_home), baseline);
    assert_eq!(records(&family, "layers"), layers);

    // A symlinked cache base resolving inside the repository is rejected.
    let repo_home = base.join("repo-home");
    symlink(&trees.primary, &repo_home).unwrap();
    assert!(status_with_home(&trees.primary, &repo_home)["shared_syntax"].is_null());
}

#[test]
fn local_maintenance_does_not_remove_shared_generations() {
    let trees = Worktrees::new();
    let family = trees.family(&trees.primary);
    let baseline = trees.sample(&trees.primary, false);
    let layers = records(&family, "layers");
    let files = records(&family, "analysis");
    for category in ["analysis", "layers"] {
        let legacy = trees
            .primary
            .join(".polint/cache")
            .join(category)
            .join("old");
        write_file(&legacy, "legacy");
        trees
            .command(&trees.primary)
            .args([
                "cache",
                "prune",
                "--category",
                category,
                "--max-size-mb",
                "0",
            ])
            .assert()
            .success();
        assert!(!legacy.exists());
        write_file(&legacy, "legacy");
        trees
            .command(&trees.primary)
            .args(["cache", "clean", "--category", category])
            .assert()
            .success();
        assert!(!legacy.exists());
    }
    assert_eq!(trees.sample(&trees.linked, false), baseline);
    assert_eq!(records(&family, "layers"), layers);
    assert_eq!(records(&family, "analysis"), files);
}

fn dir_inodes_with_ext(dir: &Path, extension: &str) -> BTreeMap<PathBuf, u64> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            let path = entry.path();
            (path.extension().and_then(|ext| ext.to_str()) == Some(extension))
                .then(|| (path, entry.metadata().unwrap().ino()))
        })
        .collect()
}

fn write_profile_rule_pack(repo: &Path, marker: &str) {
    let source = r#"use std::process::ExitCode;

use polint::sdk::prelude::*;

#[polint::rule(
    id = "local/syntax-cache-probe",
    description = "Syntax cache probe __MARKER__.",
    severity = "warn"
)]
fn syntax_cache_probe(ctx: &mut RuleCtx<'_>, literals: StringLiterals<'_>) -> RuleResult {
    let label = ctx
        .options()
        .settings
        .get("label")
        .and_then(|value| value.as_str())
        .unwrap_or("default")
        .to_string();
    let max = ctx.options().max.unwrap_or(0);
    let rule_id = ctx.rule_id().to_string();
    let mut diagnostics = Vec::new();
    for literal in literals.iter() {
        let file = ctx.file_path(literal.file);
        diagnostics.push(Diagnostic::warning(
            rule_id.clone(),
            file,
            literal.span.diagnostic_range(),
            format!("probe:__MARKER__:{label}:{max}:{}", literal.value),
        ));
    }
    for diagnostic in diagnostics {
        ctx.report(diagnostic);
    }
    Ok(())
}

#[polint::rule(
    id = "local/syntax-cache-extra",
    description = "Second profile rule __MARKER__.",
    severity = "warn"
)]
fn syntax_cache_extra(ctx: &mut RuleCtx<'_>, functions: Functions<'_>) -> RuleResult {
    let rule_id = ctx.rule_id().to_string();
    let mut diagnostics = Vec::new();
    for function in functions.iter() {
        let file = ctx.file_path(function.file);
        diagnostics.push(Diagnostic::warning(
            rule_id.clone(),
            file,
            function.span.diagnostic_range(),
            format!("extra:__MARKER__:{}", function.name),
        ));
    }
    for diagnostic in diagnostics {
        ctx.report(diagnostic);
    }
    Ok(())
}

fn main() -> ExitCode {
    polint::runner::run_cli(vec![syntax_cache_probe(), syntax_cache_extra()])
}
"#
    .replace("__MARKER__", marker);
    write_file(&repo.join(".polint/rules/src/main.rs"), &source);
}

fn write_profile_config(repo: &Path, severity: &str, max: usize, label: &str) {
    write_file(
        &repo.join(".polint.toml"),
        &format!(
            r#"[workspace]
include = ["src/**"]
exclude = []

[rules]
paths = [".polint/rules"]

[profiles.alpha]
rules = ["local/syntax-cache-probe"]

[profiles.beta]
rules = ["local/syntax-cache-probe", "local/syntax-cache-extra"]

[[rules.config]]
id = "local/syntax-cache-probe"
severity = "{severity}"
max = {max}
label = "{label}"
"#
        ),
    );
}

#[test]
fn shared_syntax_reuses_per_file_records_on_forced_layer_miss_across_profiles_options_and_rules() {
    let trees = Worktrees::new();
    let family = trees.family(&trees.primary);
    write_profile_rule_pack(&trees.primary, "v1");
    write_profile_config(&trees.primary, "warn", 1, "first");

    let run_profile = |profile: &str, no_cache: bool| {
        let mut command = trees.command(&trees.primary);
        command.args([
            "check",
            "--profile",
            profile,
            "--format",
            "json",
            "--fail-on",
            "none",
        ]);
        if no_cache {
            command.arg("--no-cache");
        }
        stdout_string(command.assert().success())
    };

    // Cold run under profile alpha matches --no-cache byte-for-byte.
    let alpha_disabled = run_profile("alpha", true);
    assert!(
        alpha_disabled.contains("probe:v1:first:1:ok"),
        "{alpha_disabled}"
    );
    assert!(!alpha_disabled.contains("local/syntax-cache-extra"));
    assert_eq!(run_profile("alpha", false), alpha_disabled);
    let initial_layers = records(&family, "layers");
    let initial_files = records(&family, "analysis");
    assert_eq!(initial_layers.len(), 2);
    assert_eq!(initial_files.len(), 2);

    // Switching profile reuses both syntax layers and per-file records without creating duplicates.
    let beta_disabled = run_profile("beta", true);
    assert!(
        beta_disabled.contains("local/syntax-cache-extra"),
        "{beta_disabled}"
    );
    assert_ne!(beta_disabled, alpha_disabled);
    assert_eq!(run_profile("beta", false), beta_disabled);
    assert_eq!(records(&family, "layers"), initial_layers);
    assert_eq!(records(&family, "analysis"), initial_files);

    // Forced layer miss + changed resolved options + profile switch reuses every per-file record.
    for path in records(&family, "layers").keys() {
        fs::remove_file(path).unwrap();
    }
    write_profile_config(&trees.primary, "error", 9, "second");
    let updated_options_disabled = run_profile("alpha", true);
    assert!(
        updated_options_disabled.contains("probe:v1:second:9:ok"),
        "{updated_options_disabled}"
    );
    assert_eq!(run_profile("alpha", false), updated_options_disabled);
    assert_eq!(records(&family, "layers").len(), 2);
    assert_eq!(records(&family, "analysis"), initial_files);

    // Forced layer miss + edited rule code reuses every per-file record.
    for path in records(&family, "layers").keys() {
        fs::remove_file(path).unwrap();
    }
    write_profile_rule_pack(&trees.primary, "v2");
    let updated_rule_disabled = run_profile("beta", true);
    assert!(
        updated_rule_disabled.contains("probe:v2:second:9:ok")
            && updated_rule_disabled.contains("extra:v2:app"),
        "{updated_rule_disabled}"
    );
    assert_eq!(run_profile("beta", false), updated_rule_disabled);
    assert_eq!(records(&family, "layers").len(), 2);
    assert_eq!(records(&family, "analysis"), initial_files);

    // Editing a source file invalidates its layer and per-file record while reusing the unchanged file.
    write_file(
        &trees.primary.join("src/app.ts"),
        "export function appEdited() {\n  return \"edited\";\n}\n",
    );
    let edited_source_disabled = run_profile("beta", true);
    assert!(
        edited_source_disabled.contains("extra:v2:appEdited")
            && edited_source_disabled.contains("probe:v2:second:9:edited"),
        "{edited_source_disabled}"
    );
    assert_eq!(run_profile("beta", false), edited_source_disabled);
    let after_ts_edit_files = records(&family, "analysis");
    assert_eq!(after_ts_edit_files.len(), 3);
    for (path, inode) in &initial_files {
        assert_eq!(after_ts_edit_files.get(path), Some(inode));
    }
    assert_eq!(
        trees.sample(&trees.primary, false),
        trees.sample(&trees.primary, true)
    );
}

#[test]
fn local_syntax_cache_reuses_per_file_records_on_forced_layer_miss_across_profiles_options_and_rules()
 {
    let trees = Worktrees::new();
    let local_cache = trees.home.join("local-cache");
    write_profile_rule_pack(&trees.primary, "v1");
    write_profile_config(&trees.primary, "warn", 1, "first");

    let run_profile = |profile: &str, no_cache: bool| {
        let mut command = trees.command(&trees.primary);
        command.env("POLINT_CACHE_DIR", &local_cache).args([
            "check",
            "--profile",
            profile,
            "--format",
            "json",
            "--fail-on",
            "none",
        ]);
        if no_cache {
            command.arg("--no-cache");
        }
        stdout_string(command.assert().success())
    };
    let run_sample = |no_cache: bool| {
        let mut command = trees.command(&trees.primary);
        command.env("POLINT_CACHE_DIR", &local_cache).args([
            "facts",
            "sample",
            "--cap",
            "function_metrics",
        ]);
        if no_cache {
            command.arg("--no-cache");
        }
        stdout_string(command.assert().success())
    };

    // Cold run writes local syntax layers, 2 binary per-file records, and downstream timing JSON.
    let alpha_disabled = run_profile("alpha", true);
    assert_eq!(run_profile("alpha", false), alpha_disabled);
    let initial_manifests = dir_inodes_with_ext(&local_cache.join("layers/manifests"), "bin");
    let initial_files = dir_inodes_with_ext(&local_cache.join("analysis"), "bin");
    let initial_timings = dir_inodes_with_ext(&local_cache.join("analysis"), "json");
    assert_eq!(initial_manifests.len(), 2);
    assert_eq!(initial_files.len(), 2);
    assert!(
        !initial_timings.is_empty(),
        "expected downstream rule-timing JSON record in local cache"
    );

    // Profile switch hits local syntax layers, creates zero new per-file records, and writes a new
    // downstream timing entry because rule selection changed.
    let beta_disabled = run_profile("beta", true);
    assert_ne!(beta_disabled, alpha_disabled);
    assert_eq!(run_profile("beta", false), beta_disabled);
    assert_eq!(
        dir_inodes_with_ext(&local_cache.join("layers/manifests"), "bin"),
        initial_manifests
    );
    assert_eq!(
        dir_inodes_with_ext(&local_cache.join("analysis"), "bin"),
        initial_files
    );
    let after_profile_timings = dir_inodes_with_ext(&local_cache.join("analysis"), "json");
    assert!(
        after_profile_timings.len() > initial_timings.len(),
        "downstream timing entries must remain sensitive to profile/rule changes"
    );

    // Forced layer miss + changed resolved options + profile switch reuses every per-file record.
    fs::remove_dir_all(local_cache.join("layers")).unwrap();
    write_profile_config(&trees.primary, "error", 9, "second");
    let updated_options_disabled = run_profile("alpha", true);
    assert!(
        updated_options_disabled.contains("probe:v1:second:9:ok"),
        "{updated_options_disabled}"
    );
    assert_eq!(run_profile("alpha", false), updated_options_disabled);
    assert_eq!(
        dir_inodes_with_ext(&local_cache.join("layers/manifests"), "bin").len(),
        2
    );
    assert_eq!(
        dir_inodes_with_ext(&local_cache.join("analysis"), "bin"),
        initial_files
    );
    let after_options_timings = dir_inodes_with_ext(&local_cache.join("analysis"), "json");
    assert!(
        after_options_timings.len() > after_profile_timings.len(),
        "downstream timing entries must remain sensitive to resolved option changes"
    );

    // Forced layer miss + edited rule code reuses every per-file record.
    fs::remove_dir_all(local_cache.join("layers")).unwrap();
    write_profile_rule_pack(&trees.primary, "v2");
    let updated_rule_disabled = run_profile("beta", true);
    assert!(
        updated_rule_disabled.contains("probe:v2:second:9:ok")
            && updated_rule_disabled.contains("extra:v2:app"),
        "{updated_rule_disabled}"
    );
    assert_eq!(run_profile("beta", false), updated_rule_disabled);
    assert_eq!(
        dir_inodes_with_ext(&local_cache.join("layers/manifests"), "bin").len(),
        2
    );
    assert_eq!(
        dir_inodes_with_ext(&local_cache.join("analysis"), "bin"),
        initial_files
    );

    // Editing a source file invalidates its local layer and per-file record.
    write_file(
        &trees.primary.join("src/main.go"),
        "package main\n\nimport \"fmt\"\n\nfunc mainEdited() {\n\tfmt.Println(\"edited-go\")\n}\n",
    );
    let edited_source_disabled = run_profile("beta", true);
    assert!(
        edited_source_disabled.contains("extra:v2:mainEdited")
            && edited_source_disabled.contains("probe:v2:second:9:edited-go"),
        "{edited_source_disabled}"
    );
    assert_eq!(run_profile("beta", false), edited_source_disabled);
    let after_go_edit_files = dir_inodes_with_ext(&local_cache.join("analysis"), "bin");
    assert_eq!(after_go_edit_files.len(), 3);
    for (path, inode) in &initial_files {
        assert_eq!(after_go_edit_files.get(path), Some(inode));
    }
    assert_eq!(run_sample(false), run_sample(true));
}

fn syntax_shard_bucket_for_test(relative_path: &str) -> u8 {
    const LAYOUT: &str = "syntax-path-sha256-32-v1";
    let mut hasher = Sha256::new();
    hasher.update((LAYOUT.len() as u64).to_le_bytes());
    hasher.update(LAYOUT.as_bytes());
    hasher.update((relative_path.len() as u64).to_le_bytes());
    hasher.update(relative_path.as_bytes());
    hasher.finalize()[0] & 0x1f
}

/// Generates 33 deterministic repo-relative paths for `extension` (`"go"` or
/// `"ts"`) that cover every one of the 32 syntax shard buckets, with bucket 0
/// populated by two files so intra-shard per-file cache reuse is exercised too.
fn full_32_bucket_paths(extension: &str) -> Vec<(u8, String)> {
    let mut by_bucket: [Vec<String>; 32] = std::array::from_fn(|_| Vec::new());
    let mut index = 0usize;
    while by_bucket.iter().any(Vec::is_empty) || by_bucket[0].len() < 2 {
        let path = format!("src/mod_{index:03}.{extension}");
        let bucket = usize::from(syntax_shard_bucket_for_test(&path));
        let target = if bucket == 0 { 2 } else { 1 };
        if by_bucket[bucket].len() < target {
            by_bucket[bucket].push(path);
        }
        index += 1;
    }
    let mut entries = Vec::with_capacity(33);
    for (bucket, paths) in by_bucket.into_iter().enumerate() {
        for path in paths {
            entries.push((bucket as u8, path));
        }
    }
    entries.sort_by(|left, right| left.1.cmp(&right.1));
    entries
}

fn find_path_in_bucket(prefix: &str, extension: &str, target_bucket: u8) -> String {
    for index in 0..10_000usize {
        let candidate = format!("{prefix}_{index:03}.{extension}");
        if syntax_shard_bucket_for_test(&candidate) == target_bucket {
            return candidate;
        }
    }
    panic!("failed to locate path for bucket {target_bucket}");
}

struct ShardedWorktrees {
    trees: Worktrees,
    go_files: Vec<(u8, String)>,
    ts_files: Vec<(u8, String)>,
}

impl ShardedWorktrees {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let primary = base.join("primary checkout");
        let linked = base.join("linked checkout");
        let home = base.join("user");
        fs::create_dir(&home).unwrap();
        write_syntax_cache_rule_repo(&primary, "sharded");
        let _ = fs::remove_file(primary.join("src/main.go"));
        let _ = fs::remove_file(primary.join("src/app.ts"));
        write_profile_rule_pack(&primary, "v1");
        write_profile_config(&primary, "warn", 1, "sharded");

        let go_files = full_32_bucket_paths("go");
        let ts_files = full_32_bucket_paths("ts");
        assert_eq!(go_files.len(), 33);
        assert_eq!(ts_files.len(), 33);

        for (index, (bucket, rel)) in go_files.iter().enumerate() {
            write_file(
                &primary.join(rel),
                &format!(
                    "package mod{index}\n\nfunc GoFn{index}() string {{\n\treturn \"go-{bucket}-{index}\"\n}}\n"
                ),
            );
        }
        for (index, (bucket, rel)) in ts_files.iter().enumerate() {
            write_file(
                &primary.join(rel),
                &format!(
                    "export function tsFn{index}(): string {{\n  return \"ts-{bucket}-{index}\";\n}}\n"
                ),
            );
        }

        git(&primary, &["init", "-q"]);
        git(&primary, &["add", "."]);
        git(&primary, &["commit", "-qm", "sharded fixture"]);
        git(
            &primary,
            &[
                "worktree",
                "add",
                "--detach",
                linked.to_str().unwrap(),
                "HEAD",
            ],
        );
        Self {
            trees: Worktrees {
                _temp: temp,
                primary,
                linked,
                home,
            },
            go_files,
            ts_files,
        }
    }

    fn check_profile(
        &self,
        repo: &Path,
        local_cache: Option<&Path>,
        jobs: &str,
        no_cache: bool,
    ) -> String {
        let mut command = self.trees.command(repo);
        command.env("POLINT_JOBS", jobs);
        if let Some(dir) = local_cache {
            command.env("POLINT_CACHE_DIR", dir);
        }
        command.args([
            "check",
            "--profile",
            "beta",
            "--format",
            "json",
            "--fail-on",
            "none",
        ]);
        if no_cache {
            command.arg("--no-cache");
        }
        stdout_string(command.assert().success())
    }
}

fn record_bytes(family: &Path, category: &str) -> BTreeMap<PathBuf, Vec<u8>> {
    fs::read_dir(family.join(category))
        .unwrap()
        .map(|record| {
            let record = record.unwrap();
            let name = record.file_name();
            let name = name.to_str().unwrap();
            assert!(
                !name.starts_with(".polint-btmp-"),
                "abandoned temporary file in {category}: {name}"
            );
            let path = record.path();
            assert_eq!(path.extension().unwrap(), "bin");
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

fn dir_bytes_with_ext(dir: &Path, extension: &str) -> BTreeMap<PathBuf, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            let path = entry.path();
            (path.extension().and_then(|ext| ext.to_str()) == Some(extension)).then(|| {
                let bytes = fs::read(&path).unwrap();
                (path, bytes)
            })
        })
        .collect()
}

fn surviving_entries(
    before: &BTreeMap<PathBuf, Vec<u8>>,
    after: &BTreeMap<PathBuf, Vec<u8>>,
) -> usize {
    before
        .iter()
        .filter(|(path, bytes)| after.get(*path) == Some(*bytes))
        .count()
}

#[test]
fn shared_syntax_32_way_shards_isolate_edits_shifts_corruption_pressure_and_concurrency() {
    let fixture = ShardedWorktrees::new();
    let family = fixture.trees.family(&fixture.trees.primary);
    assert_eq!(family, fixture.trees.family(&fixture.trees.linked));

    // Cold run across all 32 Go and 32 TS buckets matches --no-cache byte-for-byte.
    let baseline = fixture.check_profile(&fixture.trees.primary, None, "2", true);
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, None, "2", false),
        baseline
    );
    let initial_layers = record_bytes(&family, "layers");
    let initial_files = record_bytes(&family, "analysis");
    assert_eq!(initial_layers.len(), 64);
    assert_eq!(initial_files.len(), 66);

    // Warm run in primary and fresh linked checkout reuse all 64 shards and 66 per-file records.
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, None, "2", false),
        baseline
    );
    assert_eq!(
        fixture.check_profile(&fixture.trees.linked, None, "2", false),
        baseline
    );
    assert_eq!(record_bytes(&family, "layers"), initial_layers);
    assert_eq!(record_bytes(&family, "analysis"), initial_files);

    // Serial (--jobs 1) and parallel (--jobs 4) produce byte-for-byte identical output.
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, None, "1", false),
        baseline
    );
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, None, "4", false),
        baseline
    );
    assert_eq!(record_bytes(&family, "layers"), initial_layers);

    // Editing 1 Go file in bucket 0 adds only 1 new shard record and 1 new per-file record;
    // the other 31 Go shards, all 32 TS shards, and the sibling Go file in bucket 0 are reused.
    let edited_go_rel = fixture
        .go_files
        .iter()
        .find(|(bucket, _)| *bucket == 0)
        .map(|(_, path)| path.clone())
        .unwrap();
    write_file(
        &fixture.trees.primary.join(&edited_go_rel),
        "package edited\n\nfunc GoEdited() string {\n\treturn \"go-edited-bucket-0\"\n}\n",
    );
    let after_go_edit_baseline = fixture.check_profile(&fixture.trees.primary, None, "2", true);
    assert_ne!(after_go_edit_baseline, baseline);
    assert!(after_go_edit_baseline.contains("go-edited-bucket-0"));
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, None, "2", false),
        after_go_edit_baseline
    );
    let after_go_layers = record_bytes(&family, "layers");
    let after_go_files = record_bytes(&family, "analysis");
    assert_eq!(after_go_layers.len(), 65);
    assert_eq!(surviving_entries(&initial_layers, &after_go_layers), 64);
    assert_eq!(after_go_files.len(), 67);
    assert_eq!(surviving_entries(&initial_files, &after_go_files), 66);

    // Warm run after the Go edit hits all 64 active shards with zero additional writes.
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, None, "2", false),
        after_go_edit_baseline
    );
    assert_eq!(record_bytes(&family, "layers"), after_go_layers);

    // Editing 1 TS file in bucket 0 adds only 1 new TS shard record and 1 new per-file record.
    let edited_ts_rel = fixture
        .ts_files
        .iter()
        .find(|(bucket, _)| *bucket == 0)
        .map(|(_, path)| path.clone())
        .unwrap();
    write_file(
        &fixture.trees.primary.join(&edited_ts_rel),
        "export function tsEdited(): string {\n  return \"ts-edited-bucket-0\";\n}\n",
    );
    let after_ts_edit_baseline = fixture.check_profile(&fixture.trees.primary, None, "2", true);
    assert!(after_ts_edit_baseline.contains("ts-edited-bucket-0"));
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, None, "2", false),
        after_ts_edit_baseline
    );
    let after_ts_layers = record_bytes(&family, "layers");
    let after_ts_files = record_bytes(&family, "analysis");
    assert_eq!(after_ts_layers.len(), 66);
    assert_eq!(surviving_entries(&after_go_layers, &after_ts_layers), 65);
    assert_eq!(after_ts_files.len(), 68);
    assert_eq!(surviving_entries(&after_go_files, &after_ts_files), 67);

    // Inserting lexicographically earlier files shifts every subsequent FileId across both
    // languages; only the 2 affected buckets miss while the remaining 62 shards hit.
    let shift_go = "src/000_shift.go";
    let shift_ts = "src/000_shift.ts";
    write_file(
        &fixture.trees.primary.join(shift_go),
        "package shift\n\nfunc GoShift() string {\n\treturn \"go-shift\"\n}\n",
    );
    write_file(
        &fixture.trees.primary.join(shift_ts),
        "export function tsShift(): string {\n  return \"ts-shift\";\n}\n",
    );
    let after_insert_baseline = fixture.check_profile(&fixture.trees.primary, None, "2", true);
    assert!(
        after_insert_baseline.contains("go-shift") && after_insert_baseline.contains("ts-shift")
    );
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, None, "2", false),
        after_insert_baseline
    );
    let after_insert_layers = record_bytes(&family, "layers");
    assert_eq!(after_insert_layers.len(), 68);
    assert_eq!(
        surviving_entries(&after_ts_layers, &after_insert_layers),
        66
    );

    // Deleting the inserted files restores the prior snapshot without writing any new shards.
    fs::remove_file(fixture.trees.primary.join(shift_go)).unwrap();
    fs::remove_file(fixture.trees.primary.join(shift_ts)).unwrap();
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, None, "2", false),
        after_ts_edit_baseline
    );
    assert_eq!(record_bytes(&family, "layers"), after_insert_layers);

    // Renaming 1 of the 2 Go files in bucket 0 into bucket 2 keeps both shards populated
    // and adds exactly 2 new shard records while leaving the other 62 shards untouched.
    let (old_bucket, old_go_rel) = fixture
        .go_files
        .iter()
        .find(|(bucket, path)| *bucket == 0 && path != &edited_go_rel)
        .cloned()
        .unwrap();
    assert_eq!(old_bucket, 0);
    let renamed_go_rel = find_path_in_bucket("src/renamed", "go", 2);
    fs::rename(
        fixture.trees.primary.join(&old_go_rel),
        fixture.trees.primary.join(&renamed_go_rel),
    )
    .unwrap();
    let after_rename_baseline = fixture.check_profile(&fixture.trees.primary, None, "2", true);
    assert!(after_rename_baseline.contains(&renamed_go_rel));
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, None, "2", false),
        after_rename_baseline
    );
    let after_rename_layers = record_bytes(&family, "layers");
    assert_eq!(after_rename_layers.len(), 70);
    assert_eq!(
        surviving_entries(&after_insert_layers, &after_rename_layers),
        68
    );

    // Corrupting 2 shard records active for the linked worktree repairs only those 2 records
    // back to valid bytes while leaving the other 68 records untouched.
    let linked_targets: Vec<PathBuf> = initial_layers.keys().take(2).cloned().collect();
    for path in &linked_targets {
        let mut bytes = fs::read(path).unwrap();
        bytes[7] ^= 0x80;
        fs::write(path, bytes).unwrap();
    }
    let tampered_layers = record_bytes(&family, "layers");
    assert_eq!(
        fixture.check_profile(&fixture.trees.linked, None, "2", false),
        baseline
    );
    let after_corrupt_layers = record_bytes(&family, "layers");
    assert_eq!(after_corrupt_layers.len(), 70);
    for path in &linked_targets {
        assert_ne!(after_corrupt_layers.get(path), tampered_layers.get(path));
        assert_eq!(after_corrupt_layers.get(path), initial_layers.get(path));
    }
    assert_eq!(
        surviving_entries(&tampered_layers, &after_corrupt_layers),
        68
    );
    assert_eq!(after_corrupt_layers, after_rename_layers);

    // Obsolete unsharded layer rollover: replacing all layer records with an unrecognized
    // legacy record rebuilds all 64 linked shards while preserving every per-file .bin record.
    let files_before_rollover = record_bytes(&family, "analysis");
    for path in record_bytes(&family, "layers").keys() {
        fs::remove_file(path).unwrap();
    }
    let legacy_layer = family
        .join("layers")
        .join("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.bin");
    fs::write(&legacy_layer, b"legacy-unsharded-layer").unwrap();
    assert_eq!(
        fixture.check_profile(&fixture.trees.linked, None, "2", false),
        baseline
    );
    assert_eq!(record_bytes(&family, "analysis"), files_before_rollover);
    assert_eq!(record_bytes(&family, "layers").len(), 65);

    // Concurrent writers across primary and linked checkouts converge cleanly with no stale temps.
    let barrier = std::sync::Barrier::new(4);
    std::thread::scope(|scope| {
        for index in 0..4 {
            let repo = if index % 2 == 0 {
                &fixture.trees.primary
            } else {
                &fixture.trees.linked
            };
            let expected = if index % 2 == 0 {
                &after_rename_baseline
            } else {
                &baseline
            };
            let start = &barrier;
            let fx = &fixture;
            scope.spawn(move || {
                start.wait();
                assert_eq!(&fx.check_profile(repo, None, "2", false), expected);
            });
        }
    });
    let _ = record_bytes(&family, "layers");
    let _ = record_bytes(&family, "analysis");

    // Tight budget pressure still succeeds and matches --no-cache byte-for-byte.
    let pressured = stdout_string(
        fixture
            .trees
            .command(&fixture.trees.linked)
            .env("POLINT_FACT_CACHE_MAX_MB", "1")
            .args([
                "check",
                "--profile",
                "beta",
                "--format",
                "json",
                "--fail-on",
                "none",
            ])
            .assert()
            .success(),
    );
    assert_eq!(pressured, baseline);
}

#[test]
fn local_layer_cache_32_way_shards_retain_31_siblings_and_roll_over_legacy_manifests() {
    let fixture = ShardedWorktrees::new();
    let local_cache = fixture.trees.home.join("local-32-cache");
    let manifests_dir = local_cache.join("layers/manifests");
    let blobs_dir = local_cache.join("layers/blobs");
    let files_dir = local_cache.join("analysis");

    // Cold populate: 64 sharded manifests (32 Go + 32 TS), 64 blobs, 66 per-file records.
    let baseline = fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", true);
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", false),
        baseline
    );
    let initial_manifests = dir_bytes_with_ext(&manifests_dir, "bin");
    let initial_blobs = dir_bytes_with_ext(&blobs_dir, "bin");
    let initial_files = dir_bytes_with_ext(&files_dir, "bin");
    assert_eq!(initial_manifests.len(), 64);
    assert_eq!(initial_blobs.len(), 64);
    assert_eq!(initial_files.len(), 66);

    // Warm run + --jobs 1 vs --jobs 4 parity preserve every manifest, blob, and file record.
    for jobs in ["2", "1", "4"] {
        assert_eq!(
            fixture.check_profile(&fixture.trees.primary, Some(&local_cache), jobs, false),
            baseline
        );
        assert_eq!(dir_bytes_with_ext(&manifests_dir, "bin"), initial_manifests);
        assert_eq!(dir_bytes_with_ext(&blobs_dir, "bin"), initial_blobs);
        assert_eq!(dir_bytes_with_ext(&files_dir, "bin"), initial_files);
    }

    // Editing 1 Go file in bucket 0 replaces ONLY that 1 manifest and 1 blob on disk;
    // all 31 sibling Go manifests+blobs and all 32 TS manifests+blobs survive untouched!
    let edited_go_rel = fixture
        .go_files
        .iter()
        .find(|(bucket, _)| *bucket == 0)
        .map(|(_, path)| path.clone())
        .unwrap();
    write_file(
        &fixture.trees.primary.join(&edited_go_rel),
        "package localedited\n\nfunc GoLocalEdited() string {\n\treturn \"go-local-edit\"\n}\n",
    );
    let after_go_baseline =
        fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", true);
    assert_ne!(after_go_baseline, baseline);
    assert!(after_go_baseline.contains("go-local-edit"));
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", false),
        after_go_baseline
    );
    let after_go_manifests = dir_bytes_with_ext(&manifests_dir, "bin");
    let after_go_blobs = dir_bytes_with_ext(&blobs_dir, "bin");
    let after_go_files = dir_bytes_with_ext(&files_dir, "bin");
    assert_eq!(after_go_manifests.len(), 64);
    assert_eq!(after_go_blobs.len(), 64);
    assert_eq!(
        surviving_entries(&initial_manifests, &after_go_manifests),
        63
    );
    assert_eq!(surviving_entries(&initial_blobs, &after_go_blobs), 63);
    assert_eq!(after_go_files.len(), 67);
    assert_eq!(surviving_entries(&initial_files, &after_go_files), 66);

    // Warm run after the Go edit hits all 64 manifests and blobs with zero rewrites.
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", false),
        after_go_baseline
    );
    assert_eq!(
        dir_bytes_with_ext(&manifests_dir, "bin"),
        after_go_manifests
    );
    assert_eq!(dir_bytes_with_ext(&blobs_dir, "bin"), after_go_blobs);

    // Editing 1 TS file in bucket 0 replaces ONLY 1 TS manifest and 1 TS blob; 63 survive!
    let edited_ts_rel = fixture
        .ts_files
        .iter()
        .find(|(bucket, _)| *bucket == 0)
        .map(|(_, path)| path.clone())
        .unwrap();
    write_file(
        &fixture.trees.primary.join(&edited_ts_rel),
        "export function tsLocalEdited(): string {\n  return \"ts-local-edit\";\n}\n",
    );
    let after_ts_baseline =
        fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", true);
    assert!(after_ts_baseline.contains("ts-local-edit"));
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", false),
        after_ts_baseline
    );
    let after_ts_manifests = dir_bytes_with_ext(&manifests_dir, "bin");
    let after_ts_blobs = dir_bytes_with_ext(&blobs_dir, "bin");
    let after_ts_files = dir_bytes_with_ext(&files_dir, "bin");
    assert_eq!(after_ts_manifests.len(), 64);
    assert_eq!(after_ts_blobs.len(), 64);
    assert_eq!(
        surviving_entries(&after_go_manifests, &after_ts_manifests),
        63
    );
    assert_eq!(surviving_entries(&after_go_blobs, &after_ts_blobs), 63);
    assert_eq!(after_ts_files.len(), 68);
    assert_eq!(surviving_entries(&after_go_files, &after_ts_files), 67);

    // Inserting lexicographically earlier files shifts every FileId while retaining 62 siblings.
    write_file(
        &fixture.trees.primary.join("src/000_shift.go"),
        "package shift\n\nfunc ShiftGo() string {\n\treturn \"local-shift-go\"\n}\n",
    );
    write_file(
        &fixture.trees.primary.join("src/000_shift.ts"),
        "export function shiftTs(): string {\n  return \"local-shift-ts\";\n}\n",
    );
    let after_shift_baseline =
        fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", true);
    assert!(
        after_shift_baseline.contains("local-shift-go")
            && after_shift_baseline.contains("local-shift-ts")
    );
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", false),
        after_shift_baseline
    );
    let after_shift_manifests = dir_bytes_with_ext(&manifests_dir, "bin");
    let after_shift_blobs = dir_bytes_with_ext(&blobs_dir, "bin");
    assert_eq!(after_shift_manifests.len(), 64);
    assert_eq!(after_shift_blobs.len(), 64);
    assert_eq!(
        surviving_entries(&after_ts_manifests, &after_shift_manifests),
        62
    );
    assert_eq!(surviving_entries(&after_ts_blobs, &after_shift_blobs), 62);

    // Corrupting 1 local shard blob recovers cleanly back to valid bytes while leaving the
    // other 63 blobs and all 64 manifests intact.
    let corrupted_blob = after_shift_blobs.keys().next().unwrap().clone();
    let mut bytes = fs::read(&corrupted_blob).unwrap();
    bytes[0] ^= 0xff;
    fs::write(&corrupted_blob, bytes).unwrap();
    let tampered_blobs = dir_bytes_with_ext(&blobs_dir, "bin");
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", false),
        after_shift_baseline
    );
    let after_corrupt_manifests = dir_bytes_with_ext(&manifests_dir, "bin");
    let after_corrupt_blobs = dir_bytes_with_ext(&blobs_dir, "bin");
    assert_eq!(after_corrupt_manifests, after_shift_manifests);
    assert_eq!(after_corrupt_blobs, after_shift_blobs);
    assert_eq!(surviving_entries(&tampered_blobs, &after_corrupt_blobs), 63);

    // Corrupting 1 local shard manifest recovers cleanly back to valid bytes while leaving the
    // other 63 manifests and all 64 blobs intact.
    let corrupted_manifest = after_shift_manifests.keys().next().unwrap().clone();
    let mut manifest_bytes = fs::read(&corrupted_manifest).unwrap();
    manifest_bytes[0] ^= 0xff;
    fs::write(&corrupted_manifest, manifest_bytes).unwrap();
    let tampered_manifests = dir_bytes_with_ext(&manifests_dir, "bin");
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", false),
        after_shift_baseline
    );
    let after_manifest_repair = dir_bytes_with_ext(&manifests_dir, "bin");
    assert_eq!(after_manifest_repair, after_shift_manifests);
    assert_eq!(
        surviving_entries(&tampered_manifests, &after_manifest_repair),
        63
    );
    assert_eq!(dir_bytes_with_ext(&blobs_dir, "bin"), after_shift_blobs);

    // Legacy layer rollover: dropping layers/ while preserving analysis/*.bin rebuilds all 64
    // sharded manifests cleanly while preserving every single per-file .bin record.
    let files_before_rollover = dir_bytes_with_ext(&files_dir, "bin");
    fs::remove_dir_all(local_cache.join("layers")).unwrap();
    assert_eq!(
        fixture.check_profile(&fixture.trees.primary, Some(&local_cache), "2", false),
        after_shift_baseline
    );
    assert_eq!(dir_bytes_with_ext(&files_dir, "bin"), files_before_rollover);
    let rebuilt_manifests = dir_bytes_with_ext(&manifests_dir, "bin");
    let rebuilt_blobs = dir_bytes_with_ext(&blobs_dir, "bin");
    assert_eq!(rebuilt_manifests.len(), 64);
    assert_eq!(rebuilt_blobs.len(), 64);
    let rebuilt_paths: BTreeSet<&PathBuf> = rebuilt_manifests.keys().collect();
    let prior_paths: BTreeSet<&PathBuf> = after_manifest_repair.keys().collect();
    assert_eq!(rebuilt_paths, prior_paths);
}
