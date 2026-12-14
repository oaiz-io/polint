use super::{polint_cmd, stdout_json, stdout_string, write_file, write_syntax_cache_rule_repo};
use std::collections::BTreeMap;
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
            assert_eq!(record.path().extension().unwrap(), "bin");
            (record.path(), record.metadata().unwrap().ino())
        })
        .collect()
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
    assert_eq!(layers.len(), 2);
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
        6
    );
}

#[test]
fn branches_coexist_across_parallel_reads_and_publication() {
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
    for workers in [8, 4] {
        let barrier = std::sync::Barrier::new(workers);
        std::thread::scope(|scope| {
            for index in 0..workers {
                let (repo, expected) = if index % 2 == 0 {
                    (&trees.primary, &original)
                } else {
                    (&trees.linked, &edited)
                };
                let fixture = &trees;
                let start = &barrier;
                scope.spawn(move || {
                    start.wait();
                    assert_eq!(&fixture.sample(repo, false), expected);
                });
            }
        });
    }
    let generations = records(&family, "layers");
    assert_eq!(generations.len(), 4);
    assert_eq!(records(&family, "analysis").len(), 4);
    for (repo, expected) in [
        (&trees.primary, &original),
        (&trees.linked, &edited),
        (&trees.primary, &original),
    ] {
        assert_eq!(&trees.sample(repo, false), expected);
        assert_eq!(records(&family, "layers"), generations);
    }
    let files = records(&family, "analysis");
    for path in generations.keys() {
        fs::remove_file(path).unwrap();
    }
    assert_eq!(trees.sample(&trees.primary, false), original);
    assert_eq!(records(&family, "analysis"), files);
    assert_eq!(records(&family, "layers").len(), 2);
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
