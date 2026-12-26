//! Counts steps of the solve, so tests can bound how its work grows without
//! measuring time.

use std::cell::RefCell;
use std::collections::BTreeMap;

thread_local! {
    static STEPS: RefCell<BTreeMap<&'static str, usize>> = const { RefCell::new(BTreeMap::new()) };
}

pub(super) fn count(what: &'static str, steps: usize) {
    STEPS.with_borrow_mut(|counted| *counted.entry(what).or_default() += steps);
}

/// The steps counted as `what` while `run` runs.
#[cfg(feature = "lang-typescript")]
pub(super) fn steps(what: &'static str, run: impl FnOnce()) -> usize {
    STEPS.with_borrow_mut(BTreeMap::clear);
    run();
    STEPS.with_borrow(|counted| counted.get(what).copied().unwrap_or(0))
}
