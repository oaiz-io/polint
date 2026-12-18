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

/// Applies an in-place cycle permutation where `order[dst]` names the source
/// slot whose element belongs at `dst`.
fn permute_in_place<T>(rows: &mut [T], order: &mut [usize]) {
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

/// Non-generic stable sort core over pre-extracted `(&str, usize)` pairs.
///
/// Compares primary `&str` key text inline without dynamic dispatch, calls
/// `tie_cmp` only when primary key texts are equal, and breaks remaining ties
/// by original index to preserve stability.
#[cfg(any(feature = "engine", test))]
#[inline(never)]
fn sort_keyed_indices_by(
    order: &mut [(&str, usize)],
    tie_cmp: &mut dyn FnMut(usize, usize) -> std::cmp::Ordering,
) {
    order.sort_unstable_by(|&(left_text, left_index), &(right_text, right_index)| {
        left_text
            .cmp(right_text)
            .then_with(|| tie_cmp(left_index, right_index))
            .then_with(|| left_index.cmp(&right_index))
    });
}

/// Applies an in-place cycle permutation from `(&str, usize)` pairs where
/// `order[dst].1` names the source slot whose element belongs at `dst`.
#[cfg(any(feature = "engine", test))]
fn permute_keyed_in_place<T>(rows: &mut [T], order: &mut [(&str, usize)]) {
    for start in 0..rows.len() {
        let mut dst = start;
        let mut src = order[dst].1;
        order[dst].1 = dst;
        while src != start {
            rows.swap(dst, src);
            dst = src;
            src = order[dst].1;
            order[dst].1 = dst;
        }
    }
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
    permute_in_place(rows, &mut order);
}

pub(crate) fn sort_dyn<T: Ord>(rows: &mut [T]) {
    sort_by_dyn(rows, Ord::cmp);
}

/// Stable-sorts `rows` by resolved [`StableKeyId`] text and a secondary
/// tie-breaker using an already-acquired [`StableKeyReadView`].
///
/// Key text is resolved once per row into compact `(&str, usize)` pairs so the
/// shared non-generic sort core compares primary keys inline without per-compare
/// interner lookups or dynamic dispatch when primary keys are distinct, then
/// moves rows in place via cycle permutation.
#[cfg(any(feature = "engine", test))]
pub(crate) fn sort_by_stable_key_view_dyn<T>(
    keys: &StableKeyReadView<'_>,
    rows: &mut [T],
    key: impl Fn(&T) -> StableKeyId,
    mut tie_cmp: impl FnMut(&T, &T) -> std::cmp::Ordering,
) {
    if rows.len() <= 1 {
        return;
    }
    let mut order: Vec<(&str, usize)> = rows
        .iter()
        .enumerate()
        .map(|(index, row)| (keys.text(key(row)), index))
        .collect();
    sort_keyed_indices_by(&mut order, &mut |left, right| {
        tie_cmp(&rows[left], &rows[right])
    });
    permute_keyed_in_place(rows, &mut order);
}

/// Stable-sorts `rows` by resolved [`StableKeyId`] text and a secondary
/// tie-breaker under one interner read view, reusing the shared non-generic
/// `(&str, usize)` sort core.
#[cfg(any(feature = "engine", test))]
pub(crate) fn sort_by_stable_key_dyn<T>(
    interner: &StableKeyInterner,
    rows: &mut [T],
    key: impl Fn(&T) -> StableKeyId,
    tie_cmp: impl FnMut(&T, &T) -> std::cmp::Ordering,
) {
    if rows.len() <= 1 {
        return;
    }
    let keys = interner.read_view();
    sort_by_stable_key_view_dyn(&keys, rows, key, tie_cmp);
}

#[cfg(test)]
mod sort_dyn_tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::{
        StableKeyId, StableKeyInterner, sort_by_dyn, sort_by_stable_key_dyn,
        sort_by_stable_key_view_dyn, sort_dyn,
    };

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct LargePayload {
        key: u32,
        seq: usize,
        words: [u64; 32],
        label: String,
    }

    struct DropTracked {
        key: u32,
        seq: usize,
        drops: Rc<Cell<usize>>,
    }

    impl Drop for DropTracked {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    fn next_u64(state: &mut u64) -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    }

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

    #[test]
    fn sort_dyn_handles_reversed_all_equal_and_duplicate_representatives() {
        let mut reversed: Vec<u32> = (0..128).rev().collect();
        let mut expected_reversed = reversed.clone();
        sort_dyn(&mut reversed);
        expected_reversed.sort();
        assert_eq!(reversed, expected_reversed);

        let mut all_equal: Vec<(u32, usize)> = (0..96).map(|seq| (7, seq)).collect();
        let expected_equal = all_equal.clone();
        sort_by_dyn(&mut all_equal, |left, right| left.0.cmp(&right.0));
        assert_eq!(all_equal, expected_equal);

        let mut dedup_actual: Vec<(u32, usize)> = (0..120)
            .map(|seq| (((seq * 7 + 3) % 11) as u32, seq))
            .collect();
        let mut dedup_expected = dedup_actual.clone();
        sort_by_dyn(&mut dedup_actual, |left, right| left.0.cmp(&right.0));
        dedup_actual.dedup_by(|left, right| left.0 == right.0);
        dedup_expected.sort_by_key(|left| left.0);
        dedup_expected.dedup_by(|left, right| left.0 == right.0);
        assert_eq!(dedup_actual, dedup_expected);
    }

    #[test]
    fn sort_by_dyn_matches_slice_sort_across_random_sizes_and_large_payloads() {
        let mut seed = 0x5EED_C0DE_1234_5678u64;
        for len in [0usize, 1, 2, 3, 5, 16, 64, 65, 257, 1024] {
            let mut actual: Vec<(u32, usize)> = (0..len)
                .map(|seq| ((next_u64(&mut seed) % 37) as u32, seq))
                .collect();
            let mut expected = actual.clone();
            sort_by_dyn(&mut actual, |left, right| left.0.cmp(&right.0));
            expected.sort_by_key(|left| left.0);
            assert_eq!(actual, expected);

            let mut total_actual: Vec<u64> = (0..len).map(|_| next_u64(&mut seed)).collect();
            let mut total_expected = total_actual.clone();
            sort_dyn(&mut total_actual);
            total_expected.sort();
            assert_eq!(total_actual, total_expected);
        }

        let mut large_actual: Vec<LargePayload> = (0..180)
            .map(|seq| {
                let key = (next_u64(&mut seed) % 19) as u32;
                let word = u64::from(key).wrapping_mul(31).wrapping_add(seq as u64);
                LargePayload {
                    key,
                    seq,
                    words: [word; 32],
                    label: format!("row-{key}-{seq}"),
                }
            })
            .collect();
        let mut large_expected = large_actual.clone();
        sort_by_dyn(&mut large_actual, |left, right| left.key.cmp(&right.key));
        large_expected.sort_by_key(|left| left.key);
        assert_eq!(large_actual, large_expected);
    }

    #[test]
    fn sort_by_dyn_is_panic_safe_and_drops_all_elements_once() {
        let drops = Rc::new(Cell::new(0usize));
        let count = 64usize;
        {
            let mut items: Vec<DropTracked> = (0..count)
                .map(|seq| DropTracked {
                    key: ((seq * 17 + 11) % 13) as u32,
                    seq,
                    drops: Rc::clone(&drops),
                })
                .collect();
            let original_seqs: Vec<usize> = items.iter().map(|item| item.seq).collect();
            let mut comparisons = 0usize;

            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sort_by_dyn(&mut items, |left, right| {
                    comparisons += 1;
                    assert!(comparisons < 12, "intentional comparator panic");
                    left.key.cmp(&right.key)
                });
            }));
            assert!(outcome.is_err());

            let remaining_seqs: Vec<usize> = items.iter().map(|item| item.seq).collect();
            assert_eq!(remaining_seqs, original_seqs);
            assert_eq!(drops.get(), 0);
        }
        assert_eq!(drops.get(), count);
    }

    #[test]
    fn sort_by_stable_key_dyn_matches_sort_by_key_text_across_cases() {
        #[derive(Clone, Debug, PartialEq, Eq)]
        struct WideKeyedRow {
            key: StableKeyId,
            tie: u32,
            seq: usize,
            payload: [u64; 24],
        }

        let interner = StableKeyInterner::default();
        let keys: Vec<StableKeyId> = (0..25)
            .rev()
            .map(|idx| interner.intern(format!("key:{idx:02}")))
            .collect();

        let mut empty: Vec<WideKeyedRow> = Vec::new();
        sort_by_stable_key_dyn(
            &interner,
            &mut empty,
            |row| row.key,
            |left, right| left.tie.cmp(&right.tie),
        );
        assert!(empty.is_empty());

        let mut single = vec![WideKeyedRow {
            key: keys[0],
            tie: 1,
            seq: 0,
            payload: [1; 24],
        }];
        sort_by_stable_key_dyn(
            &interner,
            &mut single,
            |row| row.key,
            |left, right| left.tie.cmp(&right.tie),
        );
        assert_eq!(single.len(), 1);

        let mut seed = 0xCAFE_BABE_1029_3847u64;
        for len in [2usize, 3, 16, 64, 65, 257, 1024] {
            let mut actual: Vec<WideKeyedRow> = (0..len)
                .map(|seq| {
                    let key_idx = (next_u64(&mut seed) as usize) % keys.len();
                    let tie = (next_u64(&mut seed) % 5) as u32;
                    WideKeyedRow {
                        key: keys[key_idx],
                        tie,
                        seq,
                        payload: [seq as u64; 24],
                    }
                })
                .collect();
            let mut expected = actual.clone();
            sort_by_stable_key_dyn(
                &interner,
                &mut actual,
                |row| row.key,
                |left, right| left.tie.cmp(&right.tie),
            );
            interner.sort_by_key_text(&mut expected, |row| row.key, |row| row.tie);
            assert_eq!(actual, expected);
        }

        // All-equal primary keys and ties preserve input order under a shared read view.
        let mut all_equal: Vec<WideKeyedRow> = (0..96)
            .map(|seq| WideKeyedRow {
                key: keys[0],
                tie: 3,
                seq,
                payload: [seq as u64; 24],
            })
            .collect();
        let expected_equal = all_equal.clone();
        let view = interner.read_view();
        sort_by_stable_key_view_dyn(
            &view,
            &mut all_equal,
            |row| row.key,
            |left, right| left.tie.cmp(&right.tie),
        );
        assert_eq!(all_equal, expected_equal);
    }

    #[test]
    fn sort_by_stable_key_dyn_is_panic_safe_and_drops_all_elements_once() {
        let interner = StableKeyInterner::default();
        let shared_key = interner.intern("dup:key");
        let drops = Rc::new(Cell::new(0usize));
        let count = 64usize;
        {
            let mut items: Vec<(StableKeyId, DropTracked)> = (0..count)
                .map(|seq| {
                    (
                        shared_key,
                        DropTracked {
                            key: ((seq * 11 + 7) % 9) as u32,
                            seq,
                            drops: Rc::clone(&drops),
                        },
                    )
                })
                .collect();
            let original_seqs: Vec<usize> = items.iter().map(|(_, item)| item.seq).collect();
            let mut comparisons = 0usize;

            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sort_by_stable_key_dyn(
                    &interner,
                    &mut items,
                    |row| row.0,
                    |left, right| {
                        comparisons += 1;
                        assert!(comparisons < 10, "intentional tie comparator panic");
                        left.1.key.cmp(&right.1.key)
                    },
                );
            }));
            assert!(outcome.is_err());

            let remaining_seqs: Vec<usize> = items.iter().map(|(_, item)| item.seq).collect();
            assert_eq!(remaining_seqs, original_seqs);
            assert_eq!(drops.get(), 0);
        }
        assert_eq!(drops.get(), count);
    }
}
