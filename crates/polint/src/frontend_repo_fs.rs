//! Repository-bounded filesystem helpers shared by the Go and TypeScript language frontends.
//!
//! Provides frontend manifest/lockfile reads, path normalization, and symlink-escape
//! checks in a single crate-private module, separate from the root `repo_fs` contract
//! used by the analysis kernel and cache layers. Atomic write helpers in this module are
//! compiled only for tests (`#[cfg(test)]`) to support frontend cache fixtures.

use std::fs;
use std::io::Read;
#[cfg(test)]
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

pub(crate) const TOPOLOGY_MANIFEST_MAX_BYTES: u64 = 1_048_576;
pub(crate) const TOPOLOGY_LOCKFILE_MAX_BYTES: u64 = 16 * 1_048_576;

#[derive(Debug, Error)]
pub(crate) enum RepoFileReadError {
    #[error("absolute path")]
    AbsolutePath,
    #[error("path escapes repository root")]
    EscapesRepo,
    #[error("repository root unavailable")]
    RootUnavailable,
    #[error("not found")]
    NotFound,
    #[error("not a file")]
    NotFile,
    #[error("not a directory")]
    NotDirectory,
    #[error("metadata unavailable")]
    Metadata,
    #[error("file exceeds topology input size limit")]
    TooLarge { max_bytes: u64 },
    #[error("invalid utf-8")]
    InvalidUtf8,
    #[error("read failed")]
    Read,
    #[cfg(test)]
    #[error("create directory failed")]
    CreateDir,
    #[cfg(test)]
    #[error("write failed")]
    Write,
    #[cfg(test)]
    #[error("atomic persist failed")]
    Persist,
}

impl RepoFileReadError {
    pub(crate) fn stable_reason(&self) -> &'static str {
        match self {
            Self::AbsolutePath => "absolute path",
            Self::EscapesRepo => "path escapes repository root",
            Self::RootUnavailable => "repository root unavailable",
            Self::NotFound => "not found",
            Self::NotFile => "not a file",
            Self::NotDirectory => "not a directory",
            Self::Metadata => "metadata unavailable",
            Self::TooLarge { max_bytes } => {
                let _ = max_bytes;
                "file exceeds topology input size limit"
            }
            Self::InvalidUtf8 => "invalid utf-8",
            Self::Read => "read failed",
            #[cfg(test)]
            Self::CreateDir => "directory creation failed",
            #[cfg(test)]
            Self::Write => "write failed",
            #[cfg(test)]
            Self::Persist => "atomic persist failed",
        }
    }

    pub(crate) fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound)
    }
}

pub(crate) fn normalize_repo_relative(path: impl AsRef<str>) -> Option<String> {
    let path = path.as_ref().replace('\\', "/");
    let mut parts = Vec::new();

    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            segment => parts.push(segment),
        }
    }

    if parts.is_empty() {
        Some(".".to_string())
    } else {
        Some(parts.join("/"))
    }
}

pub(crate) fn normalize_path(path: &Path) -> Option<PathBuf> {
    let mut normalized = PathBuf::new();

    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::Normal(segment) => normalized.push(segment),
        }
    }

    Some(normalized)
}

pub(crate) fn normalize_repo_relative_input(path: impl AsRef<Path>) -> Option<PathBuf> {
    let path = path.as_ref();
    if path.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(segment) => normalized.push(segment),
            Component::ParentDir => {
                if !normalized.pop() {
                    return None;
                }
            }
            Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    Some(normalized)
}

pub(crate) fn repo_file_path(
    root: &Path,
    relative_path: impl AsRef<Path>,
) -> Result<PathBuf, RepoFileReadError> {
    let target = canonical_repo_target(root, relative_path)?;
    let metadata = fs::metadata(&target).map_err(|_| RepoFileReadError::Metadata)?;
    if !metadata.is_file() {
        return Err(RepoFileReadError::NotFile);
    }
    Ok(target)
}

pub(crate) fn repo_dir_path(
    root: &Path,
    relative_path: impl AsRef<Path>,
) -> Result<PathBuf, RepoFileReadError> {
    let target = canonical_repo_target(root, relative_path)?;
    let metadata = fs::metadata(&target).map_err(|_| RepoFileReadError::Metadata)?;
    if !metadata.is_dir() {
        return Err(RepoFileReadError::NotDirectory);
    }
    Ok(target)
}

pub(crate) fn repo_file_exists(root: &Path, relative_path: impl AsRef<Path>) -> bool {
    repo_file_path(root, relative_path).is_ok()
}

fn read_repo_file(
    root: &Path,
    relative_path: impl AsRef<Path>,
) -> Result<Vec<u8>, RepoFileReadError> {
    let target = repo_file_path(root, relative_path)?;
    fs::read(target).map_err(|_| RepoFileReadError::Read)
}

fn read_repo_file_with_limit(
    root: &Path,
    relative_path: impl AsRef<Path>,
    max_bytes: u64,
) -> Result<Vec<u8>, RepoFileReadError> {
    if max_bytes == u64::MAX {
        return read_repo_file(root, relative_path);
    }
    let target = repo_file_path(root, relative_path)?;
    read_file_with_limit(&target, max_bytes)
}

pub(crate) fn read_file_with_limit(
    target: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, RepoFileReadError> {
    let metadata = fs::metadata(target).map_err(|_| RepoFileReadError::Metadata)?;
    if metadata.len() > max_bytes {
        return Err(RepoFileReadError::TooLarge { max_bytes });
    }
    let mut file = fs::File::open(target).map_err(|_| RepoFileReadError::Read)?;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| RepoFileReadError::Read)?;
    if bytes.len() as u64 > max_bytes {
        return Err(RepoFileReadError::TooLarge { max_bytes });
    }
    Ok(bytes)
}

pub(crate) fn read_repo_file_to_string_with_limit(
    root: &Path,
    relative_path: impl AsRef<Path>,
    max_bytes: u64,
) -> Result<String, RepoFileReadError> {
    let bytes = read_repo_file_with_limit(root, relative_path, max_bytes)?;
    String::from_utf8(bytes).map_err(|_| RepoFileReadError::InvalidUtf8)
}

pub(crate) fn repo_relative_existing_path(root: &Path, path: &Path) -> Option<String> {
    let root = root.canonicalize().ok()?;
    let path = path.canonicalize().ok()?;
    let relative = path.strip_prefix(root).ok()?;
    normalize_repo_relative(relative.to_string_lossy())
}

#[cfg(test)]
fn create_dir_all_no_symlink(path: &Path) -> Result<(), RepoFileReadError> {
    ensure_no_symlink_ancestors(path)?;
    fs::create_dir_all(path).map_err(|_| RepoFileReadError::CreateDir)?;
    ensure_no_symlink_ancestors(path)?;
    let metadata = fs::symlink_metadata(path).map_err(|_| RepoFileReadError::Metadata)?;
    if metadata.file_type().is_symlink() {
        return Err(RepoFileReadError::EscapesRepo);
    }
    if !metadata.is_dir() {
        return Err(RepoFileReadError::NotDirectory);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn write_file_atomic_no_symlink(
    path: &Path,
    contents: impl AsRef<[u8]>,
) -> Result<(), RepoFileReadError> {
    let parent = path.parent().ok_or(RepoFileReadError::NotDirectory)?;
    create_dir_all_no_symlink(parent)?;
    if let Ok(metadata) = fs::symlink_metadata(path)
        && metadata.is_dir()
    {
        return Err(RepoFileReadError::NotFile);
    }
    write_file_atomic_in_existing_dir(parent, path, contents)
}

#[cfg(test)]
pub(crate) fn ensure_no_symlink_ancestors(path: &Path) -> Result<(), RepoFileReadError> {
    let mut existing = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        match fs::symlink_metadata(&existing) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(RepoFileReadError::EscapesRepo);
            }
            Ok(metadata) => {
                if !missing.is_empty() && !metadata.is_dir() {
                    return Err(RepoFileReadError::NotDirectory);
                }
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(name) = existing.file_name().map(ToOwned::to_owned) {
                    missing.push(name);
                }
                if !existing.pop() {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
                return Err(RepoFileReadError::NotDirectory);
            }
            Err(_) => return Err(RepoFileReadError::Metadata),
        }
    }
    for (index, name) in missing.iter().rev().enumerate() {
        existing.push(name);
        match fs::symlink_metadata(&existing) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(RepoFileReadError::EscapesRepo);
            }
            Ok(metadata) if !metadata.is_dir() && index + 1 < missing.len() => {
                return Err(RepoFileReadError::NotDirectory);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {
                return Err(RepoFileReadError::NotDirectory);
            }
            Err(_) => return Err(RepoFileReadError::Metadata),
        }
    }
    Ok(())
}

#[cfg(test)]
fn write_file_atomic_in_existing_dir(
    parent: &Path,
    target: &Path,
    contents: impl AsRef<[u8]>,
) -> Result<(), RepoFileReadError> {
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| RepoFileReadError::Write)?;
    file.write_all(contents.as_ref())
        .map_err(|_| RepoFileReadError::Write)?;
    file.flush().map_err(|_| RepoFileReadError::Write)?;
    file.persist(target)
        .map(|_| ())
        .map_err(|_| RepoFileReadError::Persist)
}

fn canonical_repo_target(
    root: &Path,
    relative_path: impl AsRef<Path>,
) -> Result<PathBuf, RepoFileReadError> {
    let relative_path =
        normalize_repo_relative_input(relative_path).ok_or(RepoFileReadError::AbsolutePath)?;
    let root = root
        .canonicalize()
        .map_err(|_| RepoFileReadError::RootUnavailable)?;
    let joined = root.join(relative_path);
    let target = joined.canonicalize().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            RepoFileReadError::NotFound
        } else {
            RepoFileReadError::Metadata
        }
    })?;
    if !target.starts_with(&root) {
        return Err(RepoFileReadError::EscapesRepo);
    }
    Ok(target)
}

pub(crate) fn normalize_repo_relative_path(root: &Path, path: &Path) -> Option<String> {
    let root = normalize_path(root)?;
    let path = normalize_path(path)?;
    let relative = path.strip_prefix(root).ok()?;
    normalize_repo_relative(relative.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_repo_file_with_limit_rejects_oversized_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("package.json"), "{}\n").expect("write manifest");

        let error =
            read_repo_file_to_string_with_limit(temp.path(), "package.json", 2).unwrap_err();

        assert!(matches!(
            error,
            RepoFileReadError::TooLarge { max_bytes: 2 }
        ));
    }

    #[test]
    fn read_repo_file_rejects_absolute_inputs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let error = read_repo_file(temp.path(), temp.path().join("package.json")).unwrap_err();

        assert!(matches!(error, RepoFileReadError::AbsolutePath));
    }

    #[cfg(unix)]
    #[test]
    fn read_repo_file_rejects_symlink_escape() {
        let repo = tempfile::tempdir().expect("repo");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("package.json"), r#"{"name":"outside"}"#)
            .expect("write outside manifest");
        std::os::unix::fs::symlink(
            outside.path().join("package.json"),
            repo.path().join("package.json"),
        )
        .expect("symlink package.json");

        let error = read_repo_file_to_string_with_limit(repo.path(), "package.json", 1_048_576)
            .unwrap_err();

        assert!(matches!(error, RepoFileReadError::EscapesRepo));
    }

    #[test]
    fn ensure_no_symlink_ancestors_rejects_missing_path_below_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        std::fs::write(temp.path().join("cache"), "not a directory").expect("write file");

        let error = ensure_no_symlink_ancestors(
            &temp.path().join("cache").join("layers").join("blob.json"),
        )
        .expect_err("file ancestor should be rejected");

        assert!(matches!(error, RepoFileReadError::NotDirectory));
    }

    #[test]
    fn read_repo_file_with_limit_accepts_exact_bound_and_rejects_non_utf8() {
        let temp = tempfile::tempdir().expect("tempdir");
        let manifest = "module demo\n";
        let manifest_path = temp.path().join("go.mod");
        std::fs::write(&manifest_path, manifest).expect("write go.mod");
        let exact_len = manifest.len() as u64;

        let exact =
            read_repo_file_to_string_with_limit(temp.path(), "go.mod", exact_len).expect("exact");
        assert_eq!(exact, manifest);

        let unbounded =
            read_repo_file_to_string_with_limit(temp.path(), "go.mod", u64::MAX).expect("max");
        assert_eq!(unbounded, manifest);

        let direct_exact = read_file_with_limit(&manifest_path, exact_len).expect("direct exact");
        assert_eq!(direct_exact, manifest.as_bytes());

        let direct_over = read_file_with_limit(&manifest_path, exact_len - 1).unwrap_err();
        assert!(matches!(
            direct_over,
            RepoFileReadError::TooLarge { max_bytes } if max_bytes == exact_len - 1
        ));

        let bad_utf8_path = temp.path().join("invalid.txt");
        std::fs::write(&bad_utf8_path, [0xff_u8, 0xfe]).expect("write invalid utf8");
        let err_repo =
            read_repo_file_to_string_with_limit(temp.path(), "invalid.txt", 16).unwrap_err();
        assert!(matches!(err_repo, RepoFileReadError::InvalidUtf8));
    }

    #[test]
    fn normalize_and_repo_lookup_enforce_repo_boundaries() {
        assert_eq!(normalize_repo_relative(""), Some(".".to_string()));
        assert_eq!(
            normalize_repo_relative("./a\\b/../c"),
            Some("a/c".to_string())
        );
        assert_eq!(normalize_repo_relative("../escape"), None);

        assert_eq!(
            normalize_path(Path::new("a/./b/../c")),
            Some(PathBuf::from("a/c"))
        );
        assert_eq!(normalize_path(Path::new("../escape")), None);

        assert_eq!(
            normalize_repo_relative_input("./pkg/./go.mod"),
            Some(PathBuf::from("pkg/go.mod"))
        );
        assert_eq!(normalize_repo_relative_input("../escape"), None);

        let repo = tempfile::tempdir().expect("repo");
        let outside = tempfile::tempdir().expect("outside");
        let sub_dir = repo.path().join("sub");
        std::fs::create_dir_all(&sub_dir).expect("create sub");
        let file_path = sub_dir.join("file.txt");
        std::fs::write(&file_path, "ok").expect("write file");
        let outside_file = outside.path().join("outside.txt");
        std::fs::write(&outside_file, "outside").expect("write outside");

        assert!(repo_file_exists(repo.path(), "sub/file.txt"));
        assert!(!repo_file_exists(repo.path(), "sub"));
        assert!(!repo_file_exists(repo.path(), "missing.txt"));
        assert!(!repo_file_exists(repo.path(), "../outside.txt"));

        assert!(repo_file_path(repo.path(), "sub/file.txt").is_ok());
        assert!(matches!(
            repo_file_path(repo.path(), "sub").unwrap_err(),
            RepoFileReadError::NotFile
        ));
        assert!(repo_dir_path(repo.path(), "sub").is_ok());
        assert!(matches!(
            repo_dir_path(repo.path(), "sub/file.txt").unwrap_err(),
            RepoFileReadError::NotDirectory
        ));
        assert!(matches!(
            repo_file_path(repo.path(), "missing.txt").unwrap_err(),
            RepoFileReadError::NotFound
        ));
        assert!(matches!(
            repo_file_path(repo.path(), "../escape").unwrap_err(),
            RepoFileReadError::AbsolutePath
        ));
        assert!(matches!(
            repo_file_path(&repo.path().join("missing-root"), "sub/file.txt").unwrap_err(),
            RepoFileReadError::RootUnavailable
        ));

        assert_eq!(
            repo_relative_existing_path(repo.path(), &file_path),
            Some("sub/file.txt".to_string())
        );
        assert_eq!(
            repo_relative_existing_path(repo.path(), &outside_file),
            None
        );
        assert_eq!(
            normalize_repo_relative_path(repo.path(), &repo.path().join("sub/./file.txt")),
            Some("sub/file.txt".to_string())
        );
        assert_eq!(
            normalize_repo_relative_path(repo.path(), &outside_file),
            None
        );
    }

    #[test]
    fn stable_reason_and_is_not_found_cover_every_error_variant() {
        let cases = [
            (
                RepoFileReadError::AbsolutePath,
                "absolute path",
                "absolute path",
                false,
            ),
            (
                RepoFileReadError::EscapesRepo,
                "path escapes repository root",
                "path escapes repository root",
                false,
            ),
            (
                RepoFileReadError::RootUnavailable,
                "repository root unavailable",
                "repository root unavailable",
                false,
            ),
            (RepoFileReadError::NotFound, "not found", "not found", true),
            (
                RepoFileReadError::NotFile,
                "not a file",
                "not a file",
                false,
            ),
            (
                RepoFileReadError::NotDirectory,
                "not a directory",
                "not a directory",
                false,
            ),
            (
                RepoFileReadError::Metadata,
                "metadata unavailable",
                "metadata unavailable",
                false,
            ),
            (
                RepoFileReadError::TooLarge { max_bytes: 4 },
                "file exceeds topology input size limit",
                "file exceeds topology input size limit",
                false,
            ),
            (
                RepoFileReadError::InvalidUtf8,
                "invalid utf-8",
                "invalid utf-8",
                false,
            ),
            (RepoFileReadError::Read, "read failed", "read failed", false),
            (
                RepoFileReadError::CreateDir,
                "directory creation failed",
                "create directory failed",
                false,
            ),
            (
                RepoFileReadError::Write,
                "write failed",
                "write failed",
                false,
            ),
            (
                RepoFileReadError::Persist,
                "atomic persist failed",
                "atomic persist failed",
                false,
            ),
        ];

        for (error, expected_reason, expected_display, expected_not_found) in cases {
            assert_eq!(error.stable_reason(), expected_reason);
            assert_eq!(error.to_string(), expected_display);
            assert_eq!(error.is_not_found(), expected_not_found);
        }
    }

    #[test]
    fn write_file_atomic_no_symlink_writes_replaces_and_rejects_directories() {
        let temp = tempfile::tempdir().expect("tempdir");
        let target = temp.path().join("cache").join("layer").join("entry.json");

        write_file_atomic_no_symlink(&target, b"first").expect("first write");
        assert_eq!(
            read_file_with_limit(&target, TOPOLOGY_MANIFEST_MAX_BYTES).expect("read first"),
            b"first"
        );

        write_file_atomic_no_symlink(&target, b"second").expect("overwrite");
        assert_eq!(
            read_file_with_limit(&target, TOPOLOGY_MANIFEST_MAX_BYTES).expect("read second"),
            b"second"
        );

        let dir_target = temp.path().join("cache").join("layer");
        assert!(matches!(
            write_file_atomic_no_symlink(&dir_target, b"bad").unwrap_err(),
            RepoFileReadError::NotFile
        ));
    }

    #[cfg(unix)]
    #[test]
    fn write_file_atomic_no_symlink_rejects_symlink_ancestor() {
        let root = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), root.path().join("cache"))
            .expect("symlink cache");

        let error = write_file_atomic_no_symlink(
            &root.path().join("cache").join("nested").join("entry.json"),
            b"blocked",
        )
        .unwrap_err();

        assert!(matches!(error, RepoFileReadError::EscapesRepo));
        assert!(!outside.path().join("nested").join("entry.json").exists());
    }
}
