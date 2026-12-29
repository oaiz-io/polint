//! The packages installed in a repository, as corrections name them.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};

use super::format::hex_sha256;
use crate::analysis_neutral::package_graph::{content_digest, read_manifest_json};
use crate::core::Language;

/// Bounds on hashing one package, far above any published one.
const PACKAGE_MAX_FILES: usize = 100_000;
const PACKAGE_MAX_BYTES: u64 = 1_024 * 1_048_576;

/// One installed copy of a package.
#[derive(Debug, Clone)]
pub(crate) struct Install {
    pub(crate) directory: PathBuf,
    pub(crate) name: String,
    pub(crate) version: String,
}

impl Install {
    /// The package at `directory` by its manifest, or `None` when the manifest
    /// gives no name or version.
    pub(crate) fn read(directory: &Path) -> Option<Self> {
        let manifest = read_manifest_json(directory);
        let text = |field: &str| Some(manifest.get(field)?.as_str()?.to_string());
        Some(Self {
            directory: directory.to_path_buf(),
            name: text("name")?,
            version: text("version")?,
        })
    }

    /// The digest of every JavaScript and TypeScript source of the package,
    /// whether or not a check analyses it. Packages nested in it are left out.
    pub(crate) fn digest(&self) -> anyhow::Result<String> {
        let mut files = Vec::new();
        for path in source_files(&self.directory)? {
            let bytes = std::fs::read(self.directory.join(&path))
                .with_context(|| format!("cannot read `{path}`"))?;
            files.push((path, hex_sha256(&bytes)));
        }
        Ok(content_digest(
            files
                .iter()
                .map(|(path, hash)| (path.as_str(), hash.as_str())),
        ))
    }
}

/// The source files of the package at `root`, by their paths in it, sorted.
/// Links are not followed.
pub(crate) fn source_files(root: &Path) -> anyhow::Result<Vec<String>> {
    let mut files = Vec::new();
    let mut bytes = 0;
    let mut pending = vec![String::new()];
    while let Some(parent) = pending.pop() {
        let entries = std::fs::read_dir(root.join(&parent))
            .with_context(|| format!("cannot read the package directory `{parent}`"))?;
        for entry in entries {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let path = if parent.is_empty() {
                name.clone()
            } else {
                format!("{parent}/{name}")
            };
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if name != "node_modules" {
                    pending.push(path);
                }
            } else if kind.is_file() && Language::from_path(Path::new(&name)).is_ts_family() {
                bytes += entry.metadata()?.len();
                files.push(path);
            }
            if files.len() > PACKAGE_MAX_FILES || bytes > PACKAGE_MAX_BYTES {
                bail!("the package is too large");
            }
        }
    }
    files.sort_unstable();
    Ok(files)
}
