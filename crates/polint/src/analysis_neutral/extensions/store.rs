#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExtensionRejectionReason {
    UndeclaredOutput,
    MissingBinding,
    InvalidSpan,
    MissingPrecision,
    MissingProvenance,
    SyntheticIdMissingEvidence,
    DuplicateStableKey,
    NativeConflict,
    FrameworkPrecisionCeiling,
    TypeValueAliasPrecisionCeiling,
    MalformedPayload,
}

use super::manifest::ExtensionActivationStatus;
use super::sinks::{
    ExtensionFactCandidate, ExtensionFactConfidence, ExtensionFactPrecision, ExtensionFactStatus,
};
use crate::internal_core::{StableKeyId, StableKeyInterner};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionOutput {
    pub activations: Vec<ExtensionActivationRow>,
    pub accepted: Vec<AcceptedExtensionFact>,
    pub rejected: Vec<RejectedExtensionFact>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionActivationRow {
    pub extension_id: String,
    pub provider_id: Option<String>,
    pub status: ExtensionActivationStatus,
    pub diagnostic_count: usize,
    pub output_digest_inputs: Vec<String>,
    pub diagnostic_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptedExtensionFact {
    pub extension_id: String,
    pub provider_id: String,
    pub fact_family: String,
    pub stable_key: StableKeyId,
    pub binding_refs: Vec<String>,
    pub precision: ExtensionFactPrecision,
    pub confidence: ExtensionFactConfidence,
    pub status: ExtensionFactStatus,
    pub evidence: Vec<String>,
    pub payload_labels: Vec<String>,
    pub payload_digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedExtensionFact {
    pub extension_id: String,
    pub provider_id: String,
    pub fact_family: String,
    pub stable_key: StableKeyId,
    pub reason: ExtensionRejectionReason,
    pub evidence: Vec<String>,
}

impl ExtensionOutput {
    pub fn normalized(mut self, interner: &StableKeyInterner) -> Self {
        for activation in &mut self.activations {
            activation.output_digest_inputs.sort();
            activation.output_digest_inputs.dedup();
        }
        crate::internal_core::sort_by_dyn(&mut self.activations, |left, right| {
            (
                left.extension_id.as_str(),
                left.provider_id.as_deref().unwrap_or(""),
                left.status,
            )
                .cmp(&(
                    right.extension_id.as_str(),
                    right.provider_id.as_deref().unwrap_or(""),
                    right.status,
                ))
        });
        {
            let keys = interner.read_view();
            crate::internal_core::sort_by_dyn(&mut self.accepted, |left, right| {
                (
                    left.extension_id.as_str(),
                    left.provider_id.as_str(),
                    left.fact_family.as_str(),
                    keys.text(left.stable_key),
                )
                    .cmp(&(
                        right.extension_id.as_str(),
                        right.provider_id.as_str(),
                        right.fact_family.as_str(),
                        keys.text(right.stable_key),
                    ))
            });
            crate::internal_core::sort_by_dyn(&mut self.rejected, |left, right| {
                (
                    left.extension_id.as_str(),
                    left.provider_id.as_str(),
                    left.fact_family.as_str(),
                    keys.text(left.stable_key),
                    left.reason,
                )
                    .cmp(&(
                        right.extension_id.as_str(),
                        right.provider_id.as_str(),
                        right.fact_family.as_str(),
                        keys.text(right.stable_key),
                        right.reason,
                    ))
            });
        }
        self
    }
}

impl AcceptedExtensionFact {
    pub fn from_candidate(candidate: ExtensionFactCandidate, interner: &StableKeyInterner) -> Self {
        let candidate = candidate.normalized();
        let payload_digest = extension_payload_digest(&candidate, interner);
        Self {
            extension_id: candidate.extension_id,
            provider_id: candidate.provider_id,
            fact_family: candidate.fact_family,
            stable_key: candidate.stable_key,
            binding_refs: candidate.binding_refs,
            precision: candidate.precision.expect("accepted fact has precision"),
            confidence: candidate.confidence,
            status: ExtensionFactStatus::Accepted,
            evidence: candidate.evidence,
            payload_labels: candidate.payload_labels,
            payload_digest,
        }
    }
}

impl RejectedExtensionFact {
    pub fn from_candidate(
        candidate: &ExtensionFactCandidate,
        reason: ExtensionRejectionReason,
        _interner: &StableKeyInterner,
    ) -> Self {
        let candidate = candidate.clone().normalized();
        Self {
            extension_id: candidate.extension_id,
            provider_id: candidate.provider_id,
            fact_family: candidate.fact_family,
            stable_key: candidate.stable_key,
            reason,
            evidence: candidate.evidence,
        }
    }
}

fn extension_payload_digest(
    candidate: &ExtensionFactCandidate,
    interner: &StableKeyInterner,
) -> String {
    let mut parts = vec![
        format!("extension_id={}", candidate.extension_id),
        format!("provider_id={}", candidate.provider_id),
        format!("family={}", candidate.fact_family),
        format!("stable_key={}", interner.resolve(candidate.stable_key)),
        format!("precision={:?}", candidate.precision),
        format!("confidence={:?}", candidate.confidence),
    ];
    parts.extend(
        candidate
            .binding_refs
            .iter()
            .map(|binding| format!("binding={binding}")),
    );
    parts.extend(
        candidate
            .evidence
            .iter()
            .map(|evidence| format!("evidence={evidence}")),
    );
    parts.extend(
        candidate
            .payload_labels
            .iter()
            .map(|payload| format!("payload={payload}")),
    );
    let refs = parts.iter().map(String::as_str).collect::<Vec<_>>();
    crate::analysis_neutral::hash::stable_hash(&refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_sorts_accepted_and_rejected_rows_deterministically() {
        let interner = crate::internal_core::test_stable_key_interner();
        let output = ExtensionOutput {
            activations: Vec::new(),
            accepted: vec![
                accepted("demo", "z", "family", "b"),
                accepted("demo", "a", "family", "a"),
            ],
            rejected: vec![
                rejected(
                    "demo",
                    "z",
                    "family",
                    "b",
                    ExtensionRejectionReason::MissingPrecision,
                ),
                rejected(
                    "demo",
                    "a",
                    "family",
                    "a",
                    ExtensionRejectionReason::UndeclaredOutput,
                ),
            ],
        }
        .normalized(&interner);

        assert_eq!(output.accepted[0].provider_id, "a");
        assert_eq!(
            output.rejected[0].reason,
            ExtensionRejectionReason::UndeclaredOutput
        );
    }

    #[test]
    fn output_normalization_preserves_stable_order_for_equal_sort_keys() {
        let interner = crate::internal_core::test_stable_key_interner();
        let mut first_accepted = accepted("demo", "p", "family", "same");
        first_accepted.payload_digest = "first".to_string();
        let mut second_accepted = accepted("demo", "p", "family", "same");
        second_accepted.payload_digest = "second".to_string();

        let mut first_activation = ExtensionActivationRow {
            extension_id: "demo".to_string(),
            provider_id: Some("p".to_string()),
            status: ExtensionActivationStatus::Active,
            diagnostic_count: 1,
            output_digest_inputs: vec!["b".to_string(), "a".to_string(), "a".to_string()],
            diagnostic_digest: "d1".to_string(),
        };
        let second_activation = ExtensionActivationRow {
            diagnostic_count: 2,
            diagnostic_digest: "d2".to_string(),
            ..first_activation.clone()
        };
        first_activation.output_digest_inputs = vec!["z".to_string(), "a".to_string()];

        let output = ExtensionOutput {
            activations: vec![first_activation, second_activation],
            accepted: vec![first_accepted, second_accepted],
            rejected: vec![
                rejected(
                    "demo",
                    "p",
                    "family",
                    "same",
                    ExtensionRejectionReason::MissingPrecision,
                ),
                rejected(
                    "demo",
                    "p",
                    "family",
                    "same",
                    ExtensionRejectionReason::MissingPrecision,
                ),
            ],
        }
        .normalized(&interner);

        assert_eq!(output.activations[0].diagnostic_digest, "d1");
        assert_eq!(output.activations[1].diagnostic_digest, "d2");
        assert_eq!(
            output.activations[1].output_digest_inputs,
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(output.accepted[0].payload_digest, "first");
        assert_eq!(output.accepted[1].payload_digest, "second");
        assert_eq!(output.rejected.len(), 2);
    }

    fn accepted(
        extension_id: &str,
        provider_id: &str,
        fact_family: &str,
        stable_key: &str,
    ) -> AcceptedExtensionFact {
        AcceptedExtensionFact {
            extension_id: extension_id.to_string(),
            provider_id: provider_id.to_string(),
            fact_family: fact_family.to_string(),
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
            binding_refs: Vec::new(),
            precision: ExtensionFactPrecision::Heuristic,
            confidence: ExtensionFactConfidence::Medium,
            status: ExtensionFactStatus::Accepted,
            evidence: Vec::new(),
            payload_labels: Vec::new(),
            payload_digest: stable_key.to_string(),
        }
    }

    fn rejected(
        extension_id: &str,
        provider_id: &str,
        fact_family: &str,
        stable_key: &str,
        reason: ExtensionRejectionReason,
    ) -> RejectedExtensionFact {
        RejectedExtensionFact {
            extension_id: extension_id.to_string(),
            provider_id: provider_id.to_string(),
            fact_family: fact_family.to_string(),
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
            reason,
            evidence: Vec::new(),
        }
    }
}
