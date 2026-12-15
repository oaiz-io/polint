//! Verifies `cargo install --path crates/polint` from the workspace root produces a
//! runnable binary on Linux, macOS, and Windows.
//!
//! This is `#[ignore]` by default (slow: full release install). Run locally with:
//! `cargo test -p polint --test cargo_install_smoke --locked -- --ignored`.
//! CI exercises the same locked install and `--version` checks directly in the
//! `install-smoke` workflow job.

#![cfg(feature = "engine")]

use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("polint crate should be at <root>/crates/polint")
        .to_path_buf()
}

fn installed_polint(root: &Path) -> PathBuf {
    let name = if cfg!(windows) {
        "polint.exe"
    } else {
        "polint"
    };
    root.join("bin").join(name)
}

#[test]
#[ignore = "slow: run locally with: cargo test -p polint --test cargo_install_smoke --locked -- --ignored"]
fn cargo_install_to_custom_prefix_runs_version() {
    let temp = tempfile::tempdir().expect("create tempdir for cargo install smoke");
    let install_root = temp.path();
    let ws = workspace_root();

    let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.current_dir(&ws).args([
        "install",
        "--locked",
        "--path",
        "crates/polint",
        "--root",
        install_root
            .to_str()
            .expect("install root path should be valid UTF-8 for cargo"),
        "--force",
    ]);
    if let Some(target_dir) = std::env::var_os("CARGO_TARGET_DIR").filter(|dir| !dir.is_empty()) {
        cmd.arg("--target-dir").arg(target_dir);
    }
    let status = cmd.status().expect("spawn cargo install");
    assert!(
        status.success(),
        "cargo install failed (run from workspace root with same layout as CI)",
    );

    let bin = installed_polint(install_root);
    assert!(
        bin.exists(),
        "expected installed binary at {}",
        bin.display()
    );

    let output = Command::new(&bin)
        .arg("--version")
        .output()
        .expect("spawn installed polint");
    assert!(
        output.status.success(),
        "polint --version failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected_version = env!("CARGO_PKG_VERSION");
    assert!(
        stdout.contains("polint") && stdout.contains(expected_version),
        "unexpected --version stdout: {stdout:?} (expected polint {expected_version})",
    );
}
