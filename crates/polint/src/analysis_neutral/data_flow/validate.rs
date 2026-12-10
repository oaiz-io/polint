use foldhash::{HashSet, HashSetExt};

use super::facts::{DataFlowEdgeKind, DataFlowStatus, DataFlowValidation};
use super::store::DataFlowOutput;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataFlowValidationIssue {
    pub stable_key_text: String,
    pub reason: String,
}

pub fn validate_output(
    output: &DataFlowOutput,
    interner: &crate::internal_core::StableKeyInterner,
) -> Vec<DataFlowValidationIssue> {
    let mut issues = Vec::new();
    let nodes_dense = output
        .nodes
        .iter()
        .enumerate()
        .all(|(index, node)| node.id.0 == index as u64);
    let sparse_nodes = (!nodes_dense).then(|| {
        let mut set = HashSet::with_capacity(output.nodes.len());
        set.extend(output.nodes.iter().map(|node| node.id));
        set
    });
    let has_node = |id: crate::analysis_neutral::ids::DataFlowNodeId| match &sparse_nodes {
        None => (id.0 as usize) < output.nodes.len(),
        Some(set) => set.contains(&id),
    };
    let models_dense = output
        .models
        .iter()
        .enumerate()
        .all(|(index, model)| model.id.0 == index as u64);
    let sparse_models = (!models_dense).then(|| {
        let mut set = HashSet::with_capacity(output.models.len());
        set.extend(output.models.iter().map(|model| model.id));
        set
    });
    let has_model = |id: crate::analysis_neutral::ids::DataFlowModelId| match &sparse_models {
        None => (id.0 as usize) < output.models.len(),
        Some(set) => set.contains(&id),
    };
    let budgets_dense = output
        .budgets
        .iter()
        .enumerate()
        .all(|(index, budget)| budget.id.0 == index as u64);
    let sparse_budgets = (!budgets_dense).then(|| {
        let mut set = HashSet::with_capacity(output.budgets.len());
        set.extend(output.budgets.iter().map(|budget| budget.id));
        set
    });
    let has_budget = |id: crate::analysis_neutral::ids::DataFlowBudgetId| match &sparse_budgets {
        None => (id.0 as usize) < output.budgets.len(),
        Some(set) => set.contains(&id),
    };

    let keys = interner.read_view();
    let mut node_keys = HashSet::with_capacity(output.nodes.len());
    for node in &output.nodes {
        if !node_keys.insert(node.stable_key) {
            issues.push(DataFlowValidationIssue {
                stable_key_text: keys.text(node.stable_key).to_string(),
                reason: "duplicate node stable key".to_string(),
            });
        }
    }
    let mut edge_keys = HashSet::with_capacity(output.edges.len());
    for edge in &output.edges {
        if !edge_keys.insert(edge.stable_key) {
            issues.push(DataFlowValidationIssue {
                stable_key_text: keys.text(edge.stable_key).to_string(),
                reason: "duplicate edge stable key".to_string(),
            });
        }
        if !has_node(edge.from) || !has_node(edge.to) {
            issues.push(DataFlowValidationIssue {
                stable_key_text: keys.text(edge.stable_key).to_string(),
                reason: "dangling edge endpoint".to_string(),
            });
        }
        if edge.provenance == super::facts::DataFlowProvenance::Summary
            && edge
                .input_stable_keys
                .iter()
                .all(|key| key.trim().is_empty())
        {
            issues.push(DataFlowValidationIssue {
                stable_key_text: keys.text(edge.stable_key).to_string(),
                reason: "summary-projected edge missing summary stable-key evidence".to_string(),
            });
        }
        if edge.status == DataFlowStatus::BudgetExceeded && edge.budget.is_none() {
            issues.push(DataFlowValidationIssue {
                stable_key_text: keys.text(edge.stable_key).to_string(),
                reason: "budget-exceeded edge missing budget row".to_string(),
            });
        }
        if let Some(budget) = edge.budget
            && !has_budget(budget)
        {
            issues.push(DataFlowValidationIssue {
                stable_key_text: keys.text(edge.stable_key).to_string(),
                reason: "edge references missing budget row".to_string(),
            });
        }
        if matches!(
            edge.kind,
            DataFlowEdgeKind::UnknownFlow | DataFlowEdgeKind::HavocFlow
        ) && edge.evidence.is_empty()
        {
            issues.push(DataFlowValidationIssue {
                stable_key_text: keys.text(edge.stable_key).to_string(),
                reason: "uncertainty edge missing evidence".to_string(),
            });
        }
    }
    for model in &output.models {
        if model.status == DataFlowStatus::Present
            && model.validation == DataFlowValidation::Rejected
        {
            issues.push(DataFlowValidationIssue {
                stable_key_text: keys.text(model.stable_key).to_string(),
                reason: "present model cannot be rejected".to_string(),
            });
        }
    }
    for node in &output.nodes {
        if let Some(model) = node.model
            && !has_model(model)
        {
            issues.push(DataFlowValidationIssue {
                stable_key_text: keys.text(node.stable_key).to_string(),
                reason: "node references missing model".to_string(),
            });
        }
    }
    issues
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_neutral::data_flow::facts::{
        DataFlowAlgorithm, DataFlowConfidence, DataFlowEdgeFact, DataFlowNodeFact,
        DataFlowNodeKind, DataFlowPrecision, DataFlowProvenance, DataFlowValidation,
    };
    use crate::analysis_neutral::ids::{DataFlowEdgeId, DataFlowNodeId};
    use crate::internal_core::Language;

    #[test]
    fn validation_rejects_budget_exceeded_edge_without_budget_reference() {
        let mut edge = edge(0, 0, 1, "edge:budget");
        edge.status = DataFlowStatus::BudgetExceeded;
        edge.kind = DataFlowEdgeKind::BudgetTruncated;

        let issues = validate_output(
            &DataFlowOutput {
                nodes: vec![node(0), node(1)],
                edges: vec![edge],
                models: Vec::new(),
                budgets: Vec::new(),
            },
            &crate::internal_core::test_stable_key_interner(),
        );

        assert!(
            issues
                .iter()
                .any(|issue| issue.reason.contains("missing budget row"))
        );
    }

    fn node(id: u64) -> DataFlowNodeFact {
        DataFlowNodeFact {
            id: DataFlowNodeId(id),
            kind: DataFlowNodeKind::Synthetic,
            language: Language::Unknown,
            file: None,
            function: None,
            body: None,
            operation: None,
            cfg_node: None,
            place: None,
            symbol: None,
            reference: None,
            call_site: None,
            model: None,
            span: None,
            stable_key: crate::internal_core::stable_key_for_test(&format!("node:{id}")),
        }
    }

    fn edge(id: u64, from: u64, to: u64, stable_key: &str) -> DataFlowEdgeFact {
        DataFlowEdgeFact {
            id: DataFlowEdgeId(id),
            from: DataFlowNodeId(from),
            to: DataFlowNodeId(to),
            kind: DataFlowEdgeKind::LocalUse,
            algorithm: DataFlowAlgorithm::LocalMir,
            status: DataFlowStatus::Present,
            precision: DataFlowPrecision::Syntax,
            validation: DataFlowValidation::Native,
            confidence: DataFlowConfidence::High,
            provenance: DataFlowProvenance::Native,
            call_site: None,
            call_target: None,
            refined_call: None,
            model: None,
            budget: None,
            evidence: Vec::new(),
            input_stable_keys: Vec::new(),
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
        }
    }
}
