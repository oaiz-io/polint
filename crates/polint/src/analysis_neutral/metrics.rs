//! Language-neutral metric fact derivation.
//!
//! Cache orchestration remains in the facade; this module owns deterministic
//! metric projection and normalization over the shared analysis host.

use crate::analysis_api::{
    ComplexityMetricFact, FileMetricFact, FunctionFact, FunctionMetricFact, SourceFile,
    is_synthetic_ts_js_module_function,
};
use crate::internal_core::{FileId, Language, Span};
use std::collections::BTreeMap;

use crate::analysis_neutral::AnalysisHost;

/// Whether a plan requests any of the metric fact families.
pub const METRIC_CAPABILITIES: &[&str] =
    &["file_metrics", "function_metrics", "complexity_metrics"];

/// Cache payload for normalized metric facts.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MetricsLayerPayload {
    pub schema: String,
    pub file_metrics: Vec<FileMetricFact>,
    pub function_metrics: Vec<FunctionMetricFact>,
    pub complexity_metrics: Vec<ComplexityMetricFact>,
}

/// Newly projected metric rows, before they are installed by a composition root.
#[derive(Debug, Clone, Default)]
pub struct MetricsOutput {
    pub file_metrics: Vec<FileMetricFact>,
    pub function_metrics: Vec<FunctionMetricFact>,
    pub complexity_metrics: Vec<ComplexityMetricFact>,
}

/// Source statistics validated once by the composition root and reused while
/// deriving metric facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MetricFileSummary {
    pub(crate) line_count: u32,
    pub(crate) non_empty_line_count: u32,
    pub(crate) byte_count: u32,
    pub(crate) function_count: u32,
}

/// Schema label for the normalized metric layer.
pub const METRICS_LAYER_SCHEMA: &str = "metrics-facts-v1";

/// Derive deterministic file, function, and complexity metrics when requested.
pub fn derive_requested_metrics(
    db: &(impl AnalysisHost + ?Sized),
    requested: bool,
    file_summaries: &BTreeMap<FileId, MetricFileSummary>,
) -> Option<MetricsOutput> {
    if !requested {
        return None;
    }

    let mut file_metrics = db
        .files()
        .iter()
        .map(|file| {
            let summary = file_summaries
                .get(&file.id)
                .expect("validated metrics context covers every source file");
            FileMetricFact::new(
                file.id,
                file.language,
                summary.line_count,
                summary.non_empty_line_count,
                summary.byte_count,
                summary.function_count,
            )
        })
        .collect::<Vec<_>>();

    let mut function_metrics = db
        .functions()
        .iter()
        .filter(|function| !is_synthetic_ts_js_module_function(function))
        .map(|function| {
            FunctionMetricFact::new(
                function.id,
                function.file,
                function.name.clone(),
                function.span.clone(),
                function.language,
                span_line_count(&function.span),
                function
                    .span
                    .end_byte
                    .saturating_sub(function.span.start_byte),
            )
        })
        .collect::<Vec<_>>();

    let mut complexity_metrics = db
        .functions()
        .iter()
        .filter(|function| !is_synthetic_ts_js_module_function(function))
        .map(|function| {
            ComplexityMetricFact::new(
                function.id,
                function.file,
                function.name.clone(),
                function.span.clone(),
                function.language,
                function.cyclomatic_complexity,
            )
        })
        .collect::<Vec<_>>();

    sort_file_metrics(&mut file_metrics);
    sort_function_metrics(&mut function_metrics);
    sort_complexity_metrics(&mut complexity_metrics);

    Some(MetricsOutput {
        file_metrics,
        function_metrics,
        complexity_metrics,
    })
}

/// Derive file, function, and complexity metrics directly in memory from the
/// current database without building a canonical projection or touching the
/// on-disk metrics layer cache.
pub fn derive_requested_metrics_direct(db: &(impl AnalysisHost + Sync + ?Sized)) -> MetricsOutput {
    use rayon::prelude::*;

    let files = db.files();
    let max_file_id = files
        .iter()
        .map(|file| file.id.raw() as usize)
        .max()
        .unwrap_or(0);
    let mut function_counts = vec![0u32; max_file_id.saturating_add(1)];
    let functions = db.functions();
    let mut non_synthetic_count = 0usize;
    for function in functions {
        if is_synthetic_ts_js_module_function(function) {
            continue;
        }
        non_synthetic_count += 1;
        let idx = function.file.raw() as usize;
        if let Some(slot) = function_counts.get_mut(idx) {
            *slot = slot.saturating_add(1);
        }
    }

    let mut file_metrics = files
        .par_iter()
        .map(|file| {
            let function_count = function_counts
                .get(file.id.raw() as usize)
                .copied()
                .unwrap_or(0);
            FileMetricFact::new(
                file.id,
                file.language,
                u32::try_from(file.line_count()).unwrap_or(u32::MAX),
                u32::try_from(file.non_empty_line_count()).unwrap_or(u32::MAX),
                u32::try_from(file.byte_count()).unwrap_or(u32::MAX),
                function_count,
            )
        })
        .collect::<Vec<_>>();

    let mut function_metrics = Vec::with_capacity(non_synthetic_count);
    let mut complexity_metrics = Vec::with_capacity(non_synthetic_count);
    for function in functions {
        if is_synthetic_ts_js_module_function(function) {
            continue;
        }
        function_metrics.push(FunctionMetricFact::new(
            function.id,
            function.file,
            function.name.clone(),
            function.span.clone(),
            function.language,
            span_line_count(&function.span),
            function
                .span
                .end_byte
                .saturating_sub(function.span.start_byte),
        ));
        complexity_metrics.push(ComplexityMetricFact::new(
            function.id,
            function.file,
            function.name.clone(),
            function.span.clone(),
            function.language,
            function.cyclomatic_complexity,
        ));
    }

    sort_file_metrics(&mut file_metrics);
    sort_function_metrics(&mut function_metrics);
    sort_complexity_metrics(&mut complexity_metrics);

    MetricsOutput {
        file_metrics,
        function_metrics,
        complexity_metrics,
    }
}

/// Return source files in stable relative-path order.
pub fn sorted_files(db: &(impl AnalysisHost + ?Sized)) -> Vec<&SourceFile> {
    let mut files = db.files().iter().collect::<Vec<_>>();
    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    files
}

/// Return non-synthetic functions in stable source order.
pub fn sorted_functions(db: &(impl AnalysisHost + ?Sized)) -> Vec<&FunctionFact> {
    let mut functions = db
        .functions()
        .iter()
        .filter(|function| !is_synthetic_ts_js_module_function(function))
        .collect::<Vec<_>>();
    functions.sort_by(|left, right| {
        (
            db.path_for(left.file),
            left.span.start_byte,
            left.span.end_byte,
            left.name.as_str(),
            left.id,
        )
            .cmp(&(
                db.path_for(right.file),
                right.span.start_byte,
                right.span.end_byte,
                right.name.as_str(),
                right.id,
            ))
    });
    functions
}

/// Return a cache-stable digest for the metric projection parameters.
///
/// The `dependency-edges` component names the shape of the dependency edges the
/// metrics layer writes into its manifest. Bumping it retires manifests written
/// under the previous shape in one deterministic regeneration instead of leaving
/// them to linger until something else invalidates the layer.
pub fn metrics_parameter_digest() -> crate::analysis_api::Digest {
    crate::analysis_api::Digest::from_parts(
        crate::analysis_api::DigestKind::ProviderParameters,
        "metrics_parameters",
        &[
            "output=file_metrics",
            "output=function_metrics",
            "output=complexity_metrics",
            "dependency-edges=v2",
        ],
    )
}

/// Return the normalized metric payload currently held by the host.
pub fn metrics_layer_payload(db: &(impl AnalysisHost + ?Sized)) -> MetricsLayerPayload {
    let mut file_metrics = db.file_metrics().to_vec();
    let mut function_metrics = db.function_metrics().to_vec();
    let mut complexity_metrics = db.complexity_metrics().to_vec();
    sort_file_metrics(&mut file_metrics);
    sort_function_metrics(&mut function_metrics);
    sort_complexity_metrics(&mut complexity_metrics);

    MetricsLayerPayload {
        schema: METRICS_LAYER_SCHEMA.to_string(),
        file_metrics,
        function_metrics,
        complexity_metrics,
    }
}

/// Restore a normalized metric payload into the host.
pub fn restore_metrics_layer_payload(payload: &MetricsLayerPayload) -> MetricsOutput {
    let mut file_metrics = payload.file_metrics.clone();
    let mut function_metrics = payload.function_metrics.clone();
    let mut complexity_metrics = payload.complexity_metrics.clone();
    sort_file_metrics(&mut file_metrics);
    sort_function_metrics(&mut function_metrics);
    sort_complexity_metrics(&mut complexity_metrics);
    MetricsOutput {
        file_metrics,
        function_metrics,
        complexity_metrics,
    }
}

pub fn sort_file_metrics(metrics: &mut [FileMetricFact]) {
    metrics.sort_by_key(|metric| (metric.file, metric.language));
}

pub fn sort_function_metrics(metrics: &mut [FunctionMetricFact]) {
    metrics.sort_by(|left, right| {
        metric_order_key(left.file, left.function, &left.name, &left.span).cmp(&metric_order_key(
            right.file,
            right.function,
            &right.name,
            &right.span,
        ))
    });
}

pub fn sort_complexity_metrics(metrics: &mut [ComplexityMetricFact]) {
    metrics.sort_by(|left, right| {
        metric_order_key(left.file, left.function, &left.name, &left.span).cmp(&metric_order_key(
            right.file,
            right.function,
            &right.name,
            &right.span,
        ))
    });
}

fn metric_order_key<'a>(
    file: FileId,
    function: crate::internal_core::FunctionId,
    name: &'a str,
    span: &Span,
) -> (FileId, u64, u32, u32, &'a str) {
    (file, function.0, span.start_byte, span.end_byte, name)
}

pub fn language_cache_label(language: Language) -> &'static str {
    match language {
        Language::Go => "go",
        Language::TypeScript => "typescript",
        Language::Tsx => "tsx",
        Language::JavaScript => "javascript",
        Language::Jsx => "jsx",
        Language::Unknown => "unknown",
        _ => unreachable!(),
    }
}

fn span_line_count(span: &Span) -> u32 {
    if span.end_line < span.start_line {
        return 0;
    }
    span.end_line
        .saturating_sub(span.start_line)
        .saturating_add(1)
}
