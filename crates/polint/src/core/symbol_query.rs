//! Deterministic slice queries over symbol and reference facts.

use crate::core::{
    ReferenceFact, Span, StableKeyInterner, SymbolFact, SymbolId, SymbolResolutionStatus,
};

pub(crate) fn symbols_by_name<'a>(
    symbols: &'a [SymbolFact],
    name: &str,
) -> impl Iterator<Item = &'a SymbolFact> {
    symbols.iter().filter(move |symbol| symbol.name == name)
}

pub(crate) fn references_to_symbol(
    references: &[ReferenceFact],
    symbol: SymbolId,
) -> impl Iterator<Item = &ReferenceFact> {
    references
        .iter()
        .filter(move |reference| reference.target == Some(symbol))
}

pub(crate) fn unresolved_references<'a>(
    references: &'a [ReferenceFact],
    interner: &StableKeyInterner,
) -> std::vec::IntoIter<&'a ReferenceFact> {
    references_with_status(references, interner, SymbolResolutionStatus::Unresolved)
}

pub(crate) fn ambiguous_references<'a>(
    references: &'a [ReferenceFact],
    interner: &StableKeyInterner,
) -> std::vec::IntoIter<&'a ReferenceFact> {
    references_with_status(references, interner, SymbolResolutionStatus::Ambiguous)
}

fn references_with_status<'a>(
    references: &'a [ReferenceFact],
    interner: &StableKeyInterner,
    status: SymbolResolutionStatus,
) -> std::vec::IntoIter<&'a ReferenceFact> {
    let mut matched = references
        .iter()
        .filter(move |reference| reference.status == status)
        .collect::<Vec<_>>();
    #[cfg(feature = "engine")]
    matched.sort_by(|left, right| reference_order(interner, left, right));
    #[cfg(not(feature = "engine"))]
    crate::internal_core::sort_by_dyn(&mut matched, |left, right| {
        reference_order(interner, left, right)
    });
    matched.into_iter()
}

fn reference_order(
    interner: &StableKeyInterner,
    left: &ReferenceFact,
    right: &ReferenceFact,
) -> std::cmp::Ordering {
    let left_stable_key = interner.resolve(left.stable_key);
    let right_stable_key = interner.resolve(right.stable_key);
    (
        left.id,
        left.name.as_str(),
        span_key(left.primary_span.as_ref()),
        left_stable_key.as_ref(),
    )
        .cmp(&(
            right.id,
            right.name.as_str(),
            span_key(right.primary_span.as_ref()),
            right_stable_key.as_ref(),
        ))
}

fn span_key(span: Option<&Span>) -> (u32, u32) {
    span.map(|span| (span.start_byte, span.end_byte))
        .unwrap_or((u32::MAX, u32::MAX))
}
