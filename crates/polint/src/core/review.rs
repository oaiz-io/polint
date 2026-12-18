//! Review changeset types for `polint review` diffs.
//!
//! Extracted from the core monolith without behaviour changes.

use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// How a path changed relative to the target ref, in a `polint review` diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ChangeStatus {
    /// The file is new on the working side.
    Added,
    /// The file existed on both sides and its content changed.
    Modified,
    /// The file was removed on the working side.
    Deleted,
    /// The file was renamed; the carried path is the new-side path.
    Renamed,
}

/// One changed file in a `polint review` diff against the target ref.
///
/// Crate-internal: rule authors read changed files through the `ChangedFiles`
/// fact view and its `ChangedFileRef` items, never this struct directly.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct ChangedFile {
    /// Repo-relative, `/`-normalized path, identical in form to `Diagnostic.file`.
    pub(crate) path: String,
    /// How this file changed relative to the target ref.
    pub(crate) status: ChangeStatus,
    /// New-side changed line ranges, inclusive and 1-based; empty for `Deleted`.
    pub(crate) new_line_ranges: Vec<(u32, u32)>,
}

/// The set of files changed in a `polint review` diff against the target ref.
///
/// Injected on the [`AnalysisDb`] by the host runner; read through the
/// `ChangedFiles` SDK fact view. Empty under `polint check`. Crate-internal:
/// it travels outer→host as a JSON cache file, so it derives `Serialize`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[cfg_attr(any(feature = "engine", test), derive(Serialize))]
pub(crate) struct ReviewChangeset {
    /// Changed files, sorted by `path` for deterministic output.
    pub(crate) files: Vec<ChangedFile>,
}

impl ReviewChangeset {
    /// Validates path ordering once and returns a reusable lookup handle bound
    /// to this changeset without reordering [`Self::files`].
    #[cfg(any(feature = "engine", test))]
    pub(crate) fn path_lookup(&self) -> ChangesetLookup<'_> {
        ChangesetLookup {
            changeset: self,
            index: PathLookupIndex::new(&self.files),
        }
    }
}

/// Private path-lookup index state. Always paired with its matching
/// [`ReviewChangeset`] inside [`ChangesetLookup`] (borrowed) or
/// [`IndexedChangeset`] (owned) so callers cannot query a mismatched changeset.
#[derive(Debug, Clone)]
struct PathLookupIndex {
    is_sorted: bool,
    unsorted_order: OnceLock<Box<[usize]>>,
}

impl PathLookupIndex {
    fn new(files: &[ChangedFile]) -> Self {
        let is_sorted = files.windows(2).all(|pair| pair[0].path <= pair[1].path);
        Self {
            is_sorted,
            unsorted_order: OnceLock::new(),
        }
    }

    fn find<'a>(&self, files: &'a [ChangedFile], path: &str) -> Option<&'a ChangedFile> {
        if files.is_empty() {
            return None;
        }
        if self.is_sorted {
            let index = files.partition_point(|file| file.path.as_str() < path);
            return files.get(index).filter(|file| file.path == path);
        }
        let order = self.unsorted_order.get_or_init(|| {
            let mut indices: Vec<usize> = (0..files.len()).collect();
            #[cfg(feature = "engine")]
            indices.sort_by(|&left, &right| {
                files[left]
                    .path
                    .cmp(&files[right].path)
                    .then_with(|| left.cmp(&right))
            });
            #[cfg(not(feature = "engine"))]
            crate::internal_core::sort_by_dyn(&mut indices, |&left, &right| {
                files[left]
                    .path
                    .cmp(&files[right].path)
                    .then_with(|| left.cmp(&right))
            });
            indices.into_boxed_slice()
        });
        let pos = order.partition_point(|&index| files[index].path.as_str() < path);
        order
            .get(pos)
            .and_then(|&index| files.get(index))
            .filter(|file| file.path == path)
    }
}

/// Validated path lookup borrowed from a [`ReviewChangeset`] that preserves
/// stored slice order for iteration while avoiding repeated linear scans.
///
/// The handle borrows the changeset it was built from, so callers cannot pass a
/// mismatched changeset to [`Self::find`].
///
/// When `files` is already in non-decreasing path order, lookups use a
/// lower-bound binary search directly with zero heap allocation. If an unsorted
/// changeset arrives, a fallback index table is built lazily on first lookup
/// and preserves exact first-match semantics without reordering `files`.
#[cfg(any(feature = "engine", test))]
#[derive(Debug)]
pub(crate) struct ChangesetLookup<'a> {
    changeset: &'a ReviewChangeset,
    index: PathLookupIndex,
}

#[cfg(any(feature = "engine", test))]
impl<'a> ChangesetLookup<'a> {
    pub(crate) fn find(&self, path: &str) -> Option<&'a ChangedFile> {
        self.index.find(&self.changeset.files, path)
    }
}

/// A [`ReviewChangeset`] paired with its validated path lookup state.
///
/// Constructed once at injection or snapshot hydration so lookup state is
/// atomically replaced whenever the changeset changes.
#[derive(Debug, Clone)]
pub(crate) struct IndexedChangeset {
    changeset: ReviewChangeset,
    index: PathLookupIndex,
}

impl IndexedChangeset {
    pub(crate) fn new(changeset: ReviewChangeset) -> Self {
        let index = PathLookupIndex::new(&changeset.files);
        Self { changeset, index }
    }

    pub(crate) fn changeset(&self) -> &ReviewChangeset {
        &self.changeset
    }

    pub(crate) fn find(&self, path: &str) -> Option<&ChangedFile> {
        self.index.find(&self.changeset.files, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, status: ChangeStatus, ranges: &[(u32, u32)]) -> ChangedFile {
        ChangedFile {
            path: path.to_string(),
            status,
            new_line_ranges: ranges.to_vec(),
        }
    }

    #[test]
    fn sorted_changeset_uses_zero_alloc_lower_bound_with_first_match() {
        let changeset = ReviewChangeset {
            files: vec![
                entry("a.go", ChangeStatus::Added, &[(1, 3)]),
                entry("b.go", ChangeStatus::Modified, &[(10, 12)]),
                entry("b.go", ChangeStatus::Deleted, &[]),
                entry("c.go", ChangeStatus::Renamed, &[(4, 4)]),
            ],
        };
        let lookup = changeset.path_lookup();
        assert!(lookup.index.is_sorted);
        assert!(lookup.index.unsorted_order.get().is_none());

        assert_eq!(
            lookup
                .find("b.go")
                .map(|file| file.new_line_ranges.as_slice()),
            Some(&[(10, 12)][..])
        );
        assert_eq!(
            lookup.find("a.go").map(|file| file.status),
            Some(ChangeStatus::Added)
        );
        assert_eq!(
            lookup.find("c.go").map(|file| file.status),
            Some(ChangeStatus::Renamed)
        );
        assert!(lookup.find("missing.go").is_none());
        assert!(lookup.index.unsorted_order.get().is_none());
    }

    #[test]
    fn unsorted_changeset_builds_fallback_lazily_and_preserves_first_match_and_order() {
        let changeset = ReviewChangeset {
            files: vec![
                entry("src/z.ts", ChangeStatus::Modified, &[(5, 9)]),
                entry("src/a.ts", ChangeStatus::Added, &[(1, 2)]),
                entry("src/z.ts", ChangeStatus::Modified, &[(20, 25)]),
                entry("src/m.ts", ChangeStatus::Deleted, &[]),
            ],
        };
        let indexed = IndexedChangeset::new(changeset);
        assert!(!indexed.index.is_sorted);
        assert!(indexed.index.unsorted_order.get().is_none());

        // Iteration order is never reordered.
        let stored_paths = indexed
            .changeset()
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            stored_paths,
            ["src/z.ts", "src/a.ts", "src/z.ts", "src/m.ts"]
        );

        // First lookup materializes fallback index and matches first occurrence.
        assert_eq!(
            indexed
                .find("src/z.ts")
                .map(|file| file.new_line_ranges.as_slice()),
            Some(&[(5, 9)][..])
        );
        assert!(indexed.index.unsorted_order.get().is_some());
        assert_eq!(
            indexed
                .find("src/a.ts")
                .map(|file| file.new_line_ranges.as_slice()),
            Some(&[(1, 2)][..])
        );
        assert!(
            indexed
                .find("src/m.ts")
                .is_some_and(|file| file.new_line_ranges.is_empty())
        );
        assert!(indexed.find("src/missing.ts").is_none());
    }

    #[test]
    fn empty_changeset_lookup_returns_none_without_allocating() {
        let changeset = ReviewChangeset::default();
        let lookup = changeset.path_lookup();
        assert!(lookup.index.is_sorted);
        assert!(lookup.find("any.go").is_none());
        assert!(lookup.index.unsorted_order.get().is_none());
    }
}
