//! Counts steps of the solve, so tests can bound how its work grows without
//! measuring time, and lets them solve without reusing any answer.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

thread_local! {
    static STEPS: RefCell<BTreeMap<&'static str, usize>> = const { RefCell::new(BTreeMap::new()) };
    static AFRESH: Cell<bool> = const { Cell::new(false) };
    static ROOM: Cell<usize> = const { Cell::new(usize::MAX) };
}

pub(super) fn count(what: &'static str, steps: usize) {
    STEPS.with_borrow_mut(|counted| *counted.entry(what).or_default() += steps);
}

/// Notes that `entries` are kept at once. The steps counted as `what` are the
/// most there ever were.
pub(super) fn keep(what: &'static str, entries: usize) {
    STEPS.with_borrow_mut(|counted| {
        let most = counted.entry(what).or_default();
        *most = entries.max(*most);
    });
}

/// The steps counted as `what` while `run` runs.
#[cfg(feature = "lang-typescript")]
pub(super) fn steps(what: &'static str, run: impl FnOnce()) -> usize {
    STEPS.with_borrow_mut(BTreeMap::clear);
    run();
    STEPS.with_borrow(|counted| counted.get(what).copied().unwrap_or(0))
}

/// Whether the solve works out every answer again.
pub(super) fn afresh() -> bool {
    AFRESH.get()
}

#[cfg(feature = "lang-typescript")]
pub(super) fn without_reuse<T>(run: impl FnOnce() -> T) -> T {
    AFRESH.set(true);
    let result = run();
    AFRESH.set(false);
    result
}

/// The most entries kept answers may hold.
pub(super) fn room() -> usize {
    ROOM.get()
}

#[cfg(feature = "lang-typescript")]
pub(super) fn with_room<T>(room: usize, run: impl FnOnce() -> T) -> T {
    ROOM.set(room);
    let result = run();
    ROOM.set(usize::MAX);
    result
}
