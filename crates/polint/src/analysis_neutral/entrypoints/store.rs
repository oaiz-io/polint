use std::collections::{BTreeMap, BTreeSet};

use crate::analysis_neutral::entrypoints::facts::{
    EntrypointFact, EntrypointKind, FrameworkDispatchEdgeFact, TrustBoundaryFact,
    UnresolvedFrameworkFact, UnresolvedFrameworkReason,
};
use crate::analysis_neutral::error::AnalysisError;
use crate::analysis_neutral::ids::{
    DispatchEdgeId, EntrypointId, TrustBoundaryId, UnresolvedFrameworkId,
};
use crate::internal_core::{FileId, StableKeyId, StableKeyInterner};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntrypointOutput {
    pub entrypoints: Vec<EntrypointFact>,
    pub trust_boundaries: Vec<TrustBoundaryFact>,
    pub dispatch_edges: Vec<FrameworkDispatchEdgeFact>,
    pub unresolved: Vec<UnresolvedFrameworkFact>,
}

impl EntrypointOutput {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn normalized(mut self, interner: &StableKeyInterner) -> Self {
        let keys = interner.read_view();
        // Sort entrypoints by (stable_key, id)
        crate::internal_core::sort_by_dyn(&mut self.entrypoints, |left, right| {
            keys.text(left.stable_key)
                .cmp(keys.text(right.stable_key))
                .then_with(|| left.id.cmp(&right.id))
        });
        // Reassign sequential IDs after sorting
        for (index, entrypoint) in self.entrypoints.iter_mut().enumerate() {
            entrypoint.id = EntrypointId(index as u64);
        }

        // Sort trust_boundaries by (entrypoint_stable_key, stable_key, id)
        crate::internal_core::sort_by_dyn(&mut self.trust_boundaries, |left, right| {
            (
                keys.text(left.entrypoint_stable_key),
                keys.text(left.stable_key),
                left.id,
            )
                .cmp(&(
                    keys.text(right.entrypoint_stable_key),
                    keys.text(right.stable_key),
                    right.id,
                ))
        });
        for (index, boundary) in self.trust_boundaries.iter_mut().enumerate() {
            boundary.id = TrustBoundaryId(index as u64);
        }

        // Sort dispatch_edges by (from_source, stable_key, id)
        crate::internal_core::sort_by_dyn(&mut self.dispatch_edges, |left, right| {
            (
                left.from_source.as_str(),
                keys.text(left.stable_key),
                left.id,
            )
                .cmp(&(
                    right.from_source.as_str(),
                    keys.text(right.stable_key),
                    right.id,
                ))
        });
        for (index, edge) in self.dispatch_edges.iter_mut().enumerate() {
            edge.id = DispatchEdgeId(index as u64);
        }

        // Sort unresolved by (stable_key, id)
        crate::internal_core::sort_by_dyn(&mut self.unresolved, |left, right| {
            keys.text(left.stable_key)
                .cmp(keys.text(right.stable_key))
                .then_with(|| left.id.cmp(&right.id))
        });
        for (index, fact) in self.unresolved.iter_mut().enumerate() {
            fact.id = UnresolvedFrameworkId(index as u64);
        }

        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct EntrypointStore {
    output: EntrypointOutput,
}

impl EntrypointStore {
    pub fn from_output(
        output: EntrypointOutput,
        interner: &StableKeyInterner,
    ) -> Result<Self, AnalysisError> {
        let output = output.normalized(interner);

        // Collect valid entrypoint stable keys for referential integrity checks
        let entrypoint_keys: BTreeSet<StableKeyId> =
            output.entrypoints.iter().map(|ep| ep.stable_key).collect();
        let entrypoint_key_texts = entrypoint_keys
            .iter()
            .map(|key| interner.resolve(*key))
            .collect::<BTreeSet<_>>();

        // Validate: every trust boundary must reference an existing entrypoint
        for boundary in &output.trust_boundaries {
            if !entrypoint_keys.contains(&boundary.entrypoint_stable_key) {
                return Err(AnalysisError::InvalidFact {
                    provider: "polint.entrypoints",
                    reason: format!(
                        "dangling entrypoint stable key {:?} for trust boundary `{}`",
                        interner.resolve(boundary.entrypoint_stable_key),
                        interner.resolve(boundary.stable_key)
                    ),
                });
            }
        }

        // Validate: every dispatch edge must reference an existing entrypoint
        for edge in &output.dispatch_edges {
            if !entrypoint_key_texts.contains(edge.from_source.as_str()) {
                return Err(AnalysisError::InvalidFact {
                    provider: "polint.entrypoints",
                    reason: format!(
                        "dangling entrypoint stable key {:?} for dispatch edge `{}`",
                        edge.from_source,
                        interner.resolve(edge.stable_key)
                    ),
                });
            }
        }

        Ok(Self { output })
    }

    pub fn entrypoints(&self) -> &[EntrypointFact] {
        &self.output.entrypoints
    }

    pub fn trust_boundaries(&self) -> &[TrustBoundaryFact] {
        &self.output.trust_boundaries
    }

    pub fn dispatch_edges(&self) -> &[FrameworkDispatchEdgeFact] {
        &self.output.dispatch_edges
    }

    pub fn unresolved(&self) -> &[UnresolvedFrameworkFact] {
        &self.output.unresolved
    }

    pub fn output(&self) -> &EntrypointOutput {
        &self.output
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_neutral::entrypoints::facts::{
        DispatchEdgeKind, EntrypointConfidence, EntrypointPrecision, EntrypointProvenance,
        EntrypointStatus, TriggerMetadata, TrustBoundarySourceKind,
    };
    use crate::analysis_neutral::ids::{
        DispatchEdgeId, EntrypointId, TrustBoundaryId, UnresolvedFrameworkId,
    };
    use crate::internal_core::{FileId, FunctionId, Language, Span, SymbolId};

    fn span() -> Span {
        Span::point(FileId::from_raw(1), 1, 1)
    }

    fn entrypoint(id: u64, stable_key: &str) -> EntrypointFact {
        EntrypointFact {
            id: EntrypointId(id),
            language: Language::TypeScript,
            framework_id: "express".to_string(),
            kind: EntrypointKind::HttpRoute,
            target_function: FunctionId::from_raw(10),
            target_symbol: Some(SymbolId::from_raw(20)),
            registration_span: span(),
            registration_file: FileId::from_raw(1),
            trigger_metadata: TriggerMetadata::empty(),
            trust_boundary_link: None,
            precision: EntrypointPrecision::ResolvedStatic,
            provenance: EntrypointProvenance::NativeRecognizer,
            confidence: EntrypointConfidence::High,
            status: EntrypointStatus::Resolved,
            provider_id: "polint.entrypoints".to_string(),
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
        }
    }

    fn trust_boundary(id: u64, entrypoint_key: &str, stable_key: &str) -> TrustBoundaryFact {
        TrustBoundaryFact {
            id: TrustBoundaryId(id),
            entrypoint_stable_key: crate::internal_core::stable_key_for_test(entrypoint_key),
            source_kind: TrustBoundarySourceKind::PathParam,
            target_parameter: Some(FunctionId::from_raw(10)),
            target_parameter_index: Some(0),
            access_path: None,
            protocol: None,
            language: Language::TypeScript,
            file: FileId::from_raw(1),
            span: span(),
            precision: EntrypointPrecision::ResolvedStatic,
            provider_id: "polint.entrypoints".to_string(),
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
        }
    }

    fn dispatch_edge(id: u64, from_source: &str, stable_key: &str) -> FrameworkDispatchEdgeFact {
        FrameworkDispatchEdgeFact {
            id: DispatchEdgeId(id),
            from_source: from_source.to_string(),
            to_target: FunctionId::from_raw(10),
            to_symbol: Some(SymbolId::from_raw(20)),
            edge_kind: DispatchEdgeKind::RouteDispatch,
            guard_metadata: None,
            ordering: None,
            language: Language::TypeScript,
            file: FileId::from_raw(1),
            span: span(),
            precision: EntrypointPrecision::ResolvedStatic,
            provider_id: "polint.entrypoints".to_string(),
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
        }
    }

    fn unresolved(
        id: u64,
        reason: UnresolvedFrameworkReason,
        stable_key: &str,
    ) -> UnresolvedFrameworkFact {
        UnresolvedFrameworkFact {
            id: UnresolvedFrameworkId(id),
            language: Language::TypeScript,
            file: FileId::from_raw(2),
            span: span(),
            framework_id: "fastify".to_string(),
            reason,
            evidence: "import detected".to_string(),
            scope_description: "server registration".to_string(),
            precision: EntrypointPrecision::Conservative,
            provider_id: "polint.entrypoints".to_string(),
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
        }
    }

    #[test]
    fn normalized_sorts_entrypoints_by_stable_key_and_reassigns_ids() {
        let interner = crate::internal_core::test_stable_key_interner();
        let output = EntrypointOutput {
            entrypoints: vec![
                entrypoint(5, "ep-z"),
                entrypoint(3, "ep-a"),
                entrypoint(1, "ep-m"),
            ],
            trust_boundaries: Vec::new(),
            dispatch_edges: Vec::new(),
            unresolved: Vec::new(),
        }
        .normalized(&interner);

        assert_eq!(
            output
                .entrypoints
                .iter()
                .map(|ep| interner.resolve(ep.stable_key))
                .collect::<Vec<_>>(),
            vec![
                std::sync::Arc::<str>::from("ep-a"),
                std::sync::Arc::<str>::from("ep-m"),
                std::sync::Arc::<str>::from("ep-z"),
            ]
        );
        // IDs are reassigned sequentially after sorting
        assert_eq!(output.entrypoints[0].id, EntrypointId(0));
        assert_eq!(output.entrypoints[1].id, EntrypointId(1));
        assert_eq!(output.entrypoints[2].id, EntrypointId(2));
    }

    #[test]
    fn normalized_sorts_trust_boundaries_by_entrypoint_key_then_stable_key() {
        let interner = crate::internal_core::test_stable_key_interner();
        let output = EntrypointOutput {
            entrypoints: Vec::new(),
            trust_boundaries: vec![
                trust_boundary(2, "ep-b", "tb-z"),
                trust_boundary(1, "ep-a", "tb-a"),
                trust_boundary(3, "ep-b", "tb-a"),
            ],
            dispatch_edges: Vec::new(),
            unresolved: Vec::new(),
        }
        .normalized(&interner);

        assert_eq!(
            output
                .trust_boundaries
                .iter()
                .map(|tb| {
                    (
                        interner.resolve(tb.entrypoint_stable_key),
                        interner.resolve(tb.stable_key),
                    )
                })
                .collect::<Vec<_>>(),
            vec![
                (
                    std::sync::Arc::<str>::from("ep-a"),
                    std::sync::Arc::<str>::from("tb-a"),
                ),
                (
                    std::sync::Arc::<str>::from("ep-b"),
                    std::sync::Arc::<str>::from("tb-a"),
                ),
                (
                    std::sync::Arc::<str>::from("ep-b"),
                    std::sync::Arc::<str>::from("tb-z"),
                ),
            ]
        );
        assert_eq!(output.trust_boundaries[0].id, TrustBoundaryId(0));
        assert_eq!(output.trust_boundaries[1].id, TrustBoundaryId(1));
        assert_eq!(output.trust_boundaries[2].id, TrustBoundaryId(2));
    }

    #[test]
    fn from_output_stores_normalized_entrypoint_facts() {
        let interner = crate::internal_core::test_stable_key_interner();
        let store = EntrypointStore::from_output(
            EntrypointOutput {
                entrypoints: vec![entrypoint(2, "ep-b"), {
                    let mut ep = entrypoint(1, "ep-a");
                    ep.kind = EntrypointKind::McpTool;
                    ep.registration_file = FileId::from_raw(2);
                    ep.framework_id = "mcp-sdk".to_string();
                    ep
                }],
                trust_boundaries: vec![
                    trust_boundary(1, "ep-a", "tb-a"),
                    trust_boundary(2, "ep-b", "tb-b"),
                ],
                dispatch_edges: vec![dispatch_edge(1, "ep-a", "de-a")],
                unresolved: vec![unresolved(
                    1,
                    UnresolvedFrameworkReason::UnrecognizedPattern,
                    "ur-a",
                )],
            },
            &interner,
        )
        .expect("entrypoint output should be valid");

        assert_eq!(store.entrypoints().len(), 2);
        assert_eq!(
            interner.resolve(store.entrypoints()[0].stable_key).as_ref(),
            "ep-a"
        );
        assert_eq!(store.entrypoints()[0].kind, EntrypointKind::McpTool);
        assert_eq!(
            store.entrypoints()[0].registration_file,
            FileId::from_raw(2)
        );
        assert_eq!(store.entrypoints()[0].framework_id, "mcp-sdk");
        assert_eq!(
            interner.resolve(store.entrypoints()[1].stable_key).as_ref(),
            "ep-b"
        );
        assert_eq!(store.entrypoints()[1].kind, EntrypointKind::HttpRoute);
        assert_eq!(
            store.entrypoints()[1].registration_file,
            FileId::from_raw(1)
        );
        assert_eq!(store.entrypoints()[1].framework_id, "express");

        assert_eq!(store.trust_boundaries().len(), 2);
        assert_eq!(store.dispatch_edges().len(), 1);
        assert_eq!(store.dispatch_edges()[0].from_source, "ep-a");
        assert_eq!(store.unresolved().len(), 1);
        assert_eq!(
            store.unresolved()[0].reason,
            UnresolvedFrameworkReason::UnrecognizedPattern
        );
    }

    #[test]
    fn from_output_rejects_dangling_trust_boundary_reference() {
        let error = EntrypointStore::from_output(
            EntrypointOutput {
                entrypoints: vec![entrypoint(1, "ep-a")],
                trust_boundaries: vec![trust_boundary(1, "ep-nonexistent", "tb-a")],
                dispatch_edges: Vec::new(),
                unresolved: Vec::new(),
            },
            &crate::internal_core::test_stable_key_interner(),
        )
        .unwrap_err();

        assert!(error.to_string().contains("dangling entrypoint stable key"));
        assert!(error.to_string().contains("ep-nonexistent"));
    }

    #[test]
    fn from_output_rejects_dangling_dispatch_edge_reference() {
        let error = EntrypointStore::from_output(
            EntrypointOutput {
                entrypoints: vec![entrypoint(1, "ep-a")],
                trust_boundaries: Vec::new(),
                dispatch_edges: vec![dispatch_edge(1, "ep-nonexistent", "de-a")],
                unresolved: Vec::new(),
            },
            &crate::internal_core::test_stable_key_interner(),
        )
        .unwrap_err();

        assert!(error.to_string().contains("dangling entrypoint stable key"));
        assert!(error.to_string().contains("ep-nonexistent"));
    }

    #[test]
    fn empty_output_builds_empty_store() {
        let store = EntrypointStore::from_output(
            EntrypointOutput::empty(),
            &crate::internal_core::test_stable_key_interner(),
        )
        .expect("empty output is valid");

        assert!(store.entrypoints().is_empty());
        assert!(store.trust_boundaries().is_empty());
        assert!(store.dispatch_edges().is_empty());
        assert!(store.unresolved().is_empty());
    }

    #[test]
    fn output_accessor_returns_normalized_output() {
        let store = EntrypointStore::from_output(
            EntrypointOutput {
                entrypoints: vec![entrypoint(5, "ep-z"), entrypoint(3, "ep-a")],
                trust_boundaries: Vec::new(),
                dispatch_edges: Vec::new(),
                unresolved: Vec::new(),
            },
            &crate::internal_core::test_stable_key_interner(),
        )
        .expect("valid output");

        let output = store.output();
        let interner = crate::internal_core::test_stable_key_interner();
        assert_eq!(
            interner.resolve(output.entrypoints[0].stable_key).as_ref(),
            "ep-a"
        );
        assert_eq!(
            interner.resolve(output.entrypoints[1].stable_key).as_ref(),
            "ep-z"
        );
    }
}
