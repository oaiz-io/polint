//! Foundational types for the polint workspace.
//!
//! This crate must not name concrete analysis facts or depend on other polint crates.

mod diagnostic;
mod ids;
mod lang;
mod language_id;
mod repo_path;
mod span;
mod stable_key;

pub use diagnostic::{
    Diagnostic, Evidence, EvidenceBundleId, EvidenceBundleRef, Fix, Label, Severity,
    StructuredEvidenceV1, Suggestion, TextRange as DiagnosticRange, diagnostic_fingerprint,
    fingerprint, stable_hash,
};
pub use ids::{
    BranchId, DefinitionId, FileId, FunctionId, ImportId, ModuleEdgeId, ModuleNodeId, NodeId,
    PackageId, ReferenceId, ResolvedImportId, RuleId, SymbolId,
};
pub use lang::Language;
pub use language_id::{
    LANGUAGE_IDS_GO, LANGUAGE_IDS_GO_AND_TS, LANGUAGE_IDS_NONE, LANGUAGE_IDS_TS, LanguageId,
};
pub use repo_path::escapes_repository;
pub(crate) use span::{SourceTextIndex, span_from_byte_range};
pub use span::{Span, TextRange};
pub use stable_key::{StableKeyId, StableKeyInterner};
pub(crate) use stable_key::{StableKeyReadView, StableKeyRemap};

#[doc(hidden)]
pub use stable_key::{stable_key_for_test, test_stable_key_interner};

/// Non-generic stable sort core so cold slices share one `core::slice::sort`
/// monomorphization instead of instantiating driftsort per element type.
#[inline(never)]
fn sort_indices_by(
    len: usize,
    cmp: &mut dyn FnMut(usize, usize) -> std::cmp::Ordering,
) -> Vec<usize> {
    let mut order: Vec<usize> = (0..len).collect();
    order.sort_by(|&left, &right| cmp(left, right));
    order
}

/// Stable-sorts `rows` via one shared `usize` sort instantiation and an
/// in-place cycle permutation.
pub(crate) fn sort_by_dyn<T>(rows: &mut [T], mut cmp: impl FnMut(&T, &T) -> std::cmp::Ordering) {
    if rows.len() <= 1 {
        return;
    }
    let mut order = sort_indices_by(rows.len(), &mut |left, right| {
        cmp(&rows[left], &rows[right])
    });
    for start in 0..rows.len() {
        let mut dst = start;
        let mut src = order[dst];
        order[dst] = dst;
        while src != start {
            rows.swap(dst, src);
            dst = src;
            src = order[dst];
            order[dst] = dst;
        }
    }
}

pub(crate) fn sort_dyn<T: Ord>(rows: &mut [T]) {
    sort_by_dyn(rows, Ord::cmp);
}

#[cfg(test)]
mod sort_dyn_tests {
    use super::{sort_by_dyn, sort_dyn};

    #[test]
    fn sort_by_dyn_matches_stable_slice_sort() {
        let mut empty: Vec<u32> = Vec::new();
        sort_dyn(&mut empty);
        assert!(empty.is_empty());

        let mut single = vec![42u32];
        sort_dyn(&mut single);
        assert_eq!(single, vec![42]);

        let mut actual: Vec<(u32, usize)> = (0..64)
            .map(|seq| (((seq * 13 + 5) % 9) as u32, seq))
            .collect();
        let mut expected = actual.clone();
        sort_by_dyn(&mut actual, |left, right| left.0.cmp(&right.0));
        expected.sort_by_key(|left| left.0);
        assert_eq!(actual, expected);
    }
}
