use serde::{Deserialize, Serialize};

use crate::analysis_neutral::calls::facts::{
    CallAlgorithm, CallEdgeKind, CallPrecision, CallProvenance, CallTargetStatus,
    UnresolvedCallReason,
};
use crate::analysis_neutral::ids::{CallSiteId, CallTargetId, RefinedCallEdgeId};
use crate::analysis_neutral::points_to::tiers::Assumption;
use crate::internal_core::{FunctionId, Language, StableKeyId, SymbolId};

/// Evidence of a row a correction made: the file it is from.
pub(crate) const CORRECTION_FILE: &str = "correction:file:";
/// Evidence of the row that says a site is open because a correction rejected
/// an edge there.
pub(crate) const REJECTION: &str = "correction:rejection";
/// Evidence of a row without a target at a site where a correction rejected
/// the one function that has the name the call is written with.
pub(crate) const REJECTED_NAME: &str = "correction:rejected_name";
/// Evidence that a correction's edge is a callback, not a direct call.
pub(crate) const CORRECTION_CALLBACK: &str = "platform:callback:correction";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefinedCallEdgeFact {
    pub id: RefinedCallEdgeId,
    pub site: CallSiteId,
    pub base_target: Option<CallTargetId>,
    pub caller: FunctionId,
    pub target_function: Option<FunctionId>,
    pub target_symbol: Option<SymbolId>,
    pub synthetic_target: Option<String>,
    pub language: Language,
    pub edge_kind: CallEdgeKind,
    pub algorithm: CallAlgorithm,
    pub tier: RefinedCallTier,
    pub status: CallTargetStatus,
    pub reason: Option<UnresolvedCallReason>,
    pub provenance: CallProvenance,
    pub precision: CallPrecision,
    /// What an exact edge relies on. A points-to edge may claim exact
    /// precision only with at least one; other edges leave it empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumptions: Vec<Assumption>,
    pub validation: RefinedCallValidation,
    pub confidence: RefinedCallConfidence,
    pub evidence: Vec<String>,
    pub input_stable_keys: Vec<String>,
    pub stable_key: StableKeyId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RefinedCallTier {
    DirectOnly,
    DirectPlusFramework,
    /// An edge a language type checker resolved, or a rapid-type candidate it
    /// narrowed, at a site no value-flow tier answered. Declared types do not
    /// say which values flow, so these edges claim at most the conservative
    /// tier and their site stays open.
    TypeDirected,
    TypeValueFunctionToken,
    SummaryAssisted,
    PointsToAssisted,
    ExtensionModel,
    AllAccepted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RefinedCallValidation {
    Native,
    ReferentiallyValidated,
    ExtensionValidated,
    Rejected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RefinedCallConfidence {
    High,
    Medium,
    Low,
}

impl RefinedCallConfidence {
    /// The less certain of two confidences.
    pub(crate) fn weaker(self, other: Self) -> Self {
        self.max(other)
    }
}

impl RefinedCallEdgeFact {
    /// A registration can reach a callback, but does not invoke it with
    /// the registration's arguments, return value or control order.
    pub(crate) fn is_scheduled_callback(&self) -> bool {
        self.language.is_ts_family()
            && self
                .evidence
                .iter()
                .any(|e| e.starts_with("platform:callback:"))
    }

    /// Callbacks and forwarded invocations can use a different argument
    /// list from the one recorded at the enclosing source call.
    pub(crate) fn has_remapped_arguments(&self) -> bool {
        self.is_scheduled_callback()
            || (self.language.is_ts_family()
                && self
                    .evidence
                    .iter()
                    .any(|e| e.starts_with("platform:invocation:")))
    }

    /// The corrections file that added this edge, or that rejected an edge and
    /// left this row to say that the site is open.
    pub(crate) fn correction(&self) -> Option<&str> {
        matches!(
            self.algorithm,
            CallAlgorithm::Recorded | CallAlgorithm::Reviewed
        )
        .then(|| {
            self.evidence
                .iter()
                .find_map(|evidence| evidence.strip_prefix(CORRECTION_FILE))
        })?
    }

    /// Whether the call is written with the name of a function that a
    /// correction rejected here, and no other target has that name.
    pub(crate) fn rejects_written_name(&self) -> bool {
        self.has_evidence(REJECTED_NAME)
    }

    /// Whether the name the call is written with says nothing about what this
    /// row reaches.
    pub(crate) fn hides_written_name(&self) -> bool {
        self.target_function.is_none()
            && (self.rejects_written_name() || self.has_evidence(REJECTION))
    }

    fn has_evidence(&self, wanted: &str) -> bool {
        self.evidence.iter().any(|evidence| evidence == wanted)
    }

    /// Identity needs all paths to use the written argument positions.
    pub(crate) fn may_remap_arguments(&self) -> bool {
        self.has_remapped_arguments()
            || (self.language.is_ts_family()
                && self
                    .evidence
                    .iter()
                    .any(|e| e.starts_with("platform:ambiguous:")))
    }

    pub fn normalized(mut self) -> Self {
        self.evidence.sort();
        self.evidence.dedup();
        self.input_stable_keys.sort();
        self.input_stable_keys.dedup();
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::internal_core::Language;

    #[test]
    fn refined_edge_preserves_base_call_site_and_stable_key() {
        let edge = RefinedCallEdgeFact {
            id: RefinedCallEdgeId(1),
            site: CallSiteId(2),
            base_target: Some(CallTargetId(3)),
            caller: FunctionId::from_raw(4),
            target_function: Some(FunctionId::from_raw(5)),
            target_symbol: None,
            synthetic_target: None,
            language: Language::TypeScript,
            edge_kind: CallEdgeKind::FunctionValue,
            algorithm: CallAlgorithm::PointsTo,
            tier: RefinedCallTier::TypeValueFunctionToken,
            status: CallTargetStatus::Resolved,
            reason: None,
            provenance: CallProvenance::Native,
            precision: CallPrecision::SetupAware,
            validation: RefinedCallValidation::Native,
            confidence: RefinedCallConfidence::High,
            evidence: vec!["value".to_string()],
            input_stable_keys: vec!["call-site".to_string()],
            stable_key: crate::internal_core::stable_key_for_test("refined:edge"),
            assumptions: Vec::new(),
        };

        assert_eq!(edge.site, CallSiteId(2));
        assert_eq!(edge.base_target, Some(CallTargetId(3)));
        assert_eq!(
            edge.stable_key,
            crate::internal_core::stable_key_for_test("refined:edge")
        );
    }

    #[test]
    fn normalized_edge_sorts_evidence_and_inputs() {
        let edge = RefinedCallEdgeFact {
            id: RefinedCallEdgeId(0),
            site: CallSiteId(0),
            base_target: None,
            caller: FunctionId::from_raw(0),
            target_function: None,
            target_symbol: None,
            synthetic_target: Some("synthetic".to_string()),
            language: Language::Unknown,
            edge_kind: CallEdgeKind::Synthetic,
            algorithm: CallAlgorithm::RepoModel,
            tier: RefinedCallTier::ExtensionModel,
            status: CallTargetStatus::Ambiguous,
            reason: Some(UnresolvedCallReason::Unknown),
            provenance: CallProvenance::Extension,
            precision: CallPrecision::Heuristic,
            validation: RefinedCallValidation::ExtensionValidated,
            confidence: RefinedCallConfidence::Medium,
            evidence: vec!["b".to_string(), "a".to_string(), "a".to_string()],
            input_stable_keys: vec!["z".to_string(), "a".to_string()],
            stable_key: crate::internal_core::stable_key_for_test("refined:synthetic"),
            assumptions: Vec::new(),
        }
        .normalized();

        assert_eq!(edge.evidence, vec!["a", "b"]);
        assert_eq!(edge.input_stable_keys, vec!["a", "z"]);
    }
}
