//! Typed errors for rule implementations.
//!
//! This module is crate-private; use [`crate::sdk::prelude::RuleError`] and
//! [`crate::sdk::prelude::RuleResult`] from rule packs.
//!
//! Rules return [`RuleResult`] from `#[polint::rule]` functions. Use `?` with
//! operations that produce [`anyhow::Error`] (including [`anyhow::bail!`]) —
//! they convert through [`From`].

/// Error returned when a rule function fails.
///
/// Wraps [`anyhow::Error`] so rule authors keep context chains behind a single
/// SDK error type.
#[derive(Debug)]
#[non_exhaustive]
pub struct RuleError(anyhow::Error);

impl std::fmt::Display for RuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for RuleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

impl From<anyhow::Error> for RuleError {
    fn from(error: anyhow::Error) -> Self {
        Self(error)
    }
}

/// Convenient [`Result`] alias for rule implementations.
pub type RuleResult<T = ()> = std::result::Result<T, RuleError>;
