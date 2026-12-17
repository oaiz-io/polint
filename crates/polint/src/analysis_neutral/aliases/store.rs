use std::collections::BTreeMap;

use super::facts::{AliasAnswerFact, AliasOperand, AliasPrecision, AliasStatus};
use crate::analysis_neutral::ids::{AccessPathId, AliasAnswerId, PlaceId};
use crate::internal_core::StableKeyInterner;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AliasOutput {
    pub answers: Vec<AliasAnswerFact>,
}

impl AliasOutput {
    pub fn normalized(mut self, interner: &StableKeyInterner) -> Self {
        {
            let keys = interner.read_view();
            crate::internal_core::sort_by_dyn(&mut self.answers, |left, right| {
                keys.text(left.stable_key)
                    .cmp(keys.text(right.stable_key))
                    .then_with(|| left.id.cmp(&right.id))
            });
        }
        for (index, row) in self.answers.iter_mut().enumerate() {
            row.id = AliasAnswerId(index as u64);
        }
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct AliasStore {
    output: AliasOutput,
}

impl AliasStore {
    pub fn from_output(output: AliasOutput, interner: &StableKeyInterner) -> Self {
        Self::from_normalized_output(output.normalized(interner))
    }

    pub fn from_normalized_output(output: AliasOutput) -> Self {
        Self { output }
    }

    pub fn answers(&self) -> &[AliasAnswerFact] {
        &self.output.answers
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_neutral::aliases::facts::{AliasReason, AliasStatus};

    fn answer(id: u64, stable_key: &str) -> AliasAnswerFact {
        AliasAnswerFact {
            id: AliasAnswerId(id),
            left: AliasOperand::Place(PlaceId(1)),
            right: AliasOperand::Place(PlaceId(2)),
            status: AliasStatus::Unknown,
            reason: AliasReason::MissingPointsTo,
            evidence: vec!["missing-points-to".to_string()],
            precision: AliasPrecision::Unknown,
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
        }
    }

    #[test]
    fn alias_output_sorts_by_stable_key_and_reassigns_ids() {
        let interner = crate::internal_core::test_stable_key_interner();
        let output = AliasOutput {
            answers: vec![answer(10, "alias:z"), answer(4, "alias:a")],
        }
        .normalized(&interner);

        assert_eq!(
            interner.resolve(output.answers[0].stable_key).as_ref(),
            "alias:a"
        );
        assert_eq!(output.answers[0].id, AliasAnswerId(0));
        assert_eq!(output.answers[1].id, AliasAnswerId(1));
    }
}
