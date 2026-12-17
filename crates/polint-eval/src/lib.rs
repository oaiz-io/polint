//! Evaluation harness package for polint.
//!
//! Harness sources live under `src/harness/` and are compiled into `polint` as
//! `crate::eval` under `cfg(all(test, feature = "eval"))` (`--features eval`) via
//! a `#[path]` include from `polint`'s `lib.rs`. Release and default builds of
//! `polint` do not compile them.
//!
//! This crate's library target is intentionally empty so the harness is never
//! linked as a standalone product dependency.
