//! Corrections to the call graph of installed packages, kept in files under
//! `.polint/corrections`.
//!
//! A file holds edges that a recorded run or a review adds, and edges a review
//! rejects, each anchored to one package by the text of its code and never by a
//! position. [`join`] matches them against the functions and calls of a run and
//! changes the finished call rows. The solver, the stored package graphs and the
//! engine's own edges never depend on a correction.

// Only `create` describes what it finds, and it needs the TypeScript frontend.
#[cfg_attr(not(feature = "lang-typescript"), allow(dead_code))]
mod anchors;
#[cfg(feature = "lang-typescript")]
pub(crate) mod create;
mod format;
mod install;
mod join;
#[cfg(feature = "lang-typescript")]
mod recording;
#[cfg(feature = "lang-typescript")]
mod sandbox;
mod status;

pub(crate) use join::Report;

use std::path::Path;

use crate::analysis_neutral::error::AnalysisError;
use crate::core::AnalysisDb;

/// Reads the corrections of the repository at `root`, joins them to the finished
/// call rows and keeps the report in `db`. A repository without any costs one
/// failed directory read.
pub(crate) fn apply(db: &mut AnalysisDb, root: &Path) -> Result<(), AnalysisError> {
    let loaded = format::load(root);
    if !loaded.is_empty() {
        let report = join::join(db, root, loaded)?;
        db.set_corrections_report(report);
    }
    Ok(())
}
