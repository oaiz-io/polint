use std::collections::BTreeMap;
use std::sync::OnceLock;

use foldhash::{HashMap, HashMapExt, HashSet, HashSetExt};

use super::facts::{
    DataFlowBudgetFact, DataFlowBudgetReason, DataFlowEdgeFact, DataFlowEdgeKind,
    DataFlowModelFact, DataFlowNodeFact, DataFlowNodeKind, DataFlowProvenance, DataFlowStatus,
};
use crate::analysis_neutral::error::AnalysisError;
use crate::analysis_neutral::ids::{
    CallSiteId, DataFlowBudgetId, DataFlowEdgeId, DataFlowModelId, DataFlowNodeId, MirOpId, PlaceId,
};
use crate::internal_core::{FunctionId, StableKeyId, StableKeyInterner};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DataFlowOutput {
    pub nodes: Vec<DataFlowNodeFact>,
    pub edges: Vec<DataFlowEdgeFact>,
    pub models: Vec<DataFlowModelFact>,
    pub budgets: Vec<DataFlowBudgetFact>,
}

enum IdRemap<Id> {
    Dense(Vec<Option<Id>>),
    Sparse(HashMap<u64, Id>),
}

impl<Id: Copy> IdRemap<Id> {
    fn build<T>(items: &[T], raw_id: impl Fn(&T) -> u64, make_id: impl Fn(u64) -> Id) -> Self {
        let max_id = items.iter().map(&raw_id).max().unwrap_or(0);
        let dense_limit = (items.len() as u64).saturating_mul(2).max(64);
        if max_id < dense_limit {
            let mut table = vec![None; max_id as usize + 1];
            for (index, item) in items.iter().enumerate() {
                table[raw_id(item) as usize] = Some(make_id(index as u64));
            }
            Self::Dense(table)
        } else {
            let mut map = HashMap::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                map.insert(raw_id(item), make_id(index as u64));
            }
            Self::Sparse(map)
        }
    }

    fn get(&self, raw: u64) -> Option<Id> {
        match self {
            Self::Dense(table) => table.get(raw as usize).copied().flatten(),
            Self::Sparse(map) => map.get(&raw).copied(),
        }
    }
}

impl DataFlowOutput {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn normalized(mut self, interner: &StableKeyInterner) -> Self {
        interner.sort_by_key_text(
            &mut self.nodes,
            |row| row.stable_key,
            |row| (row.kind, row.id),
        );
        self.models = self
            .models
            .into_iter()
            .map(DataFlowModelFact::normalized)
            .collect();
        {
            let keys = interner.read_view();
            crate::internal_core::sort_by_dyn(&mut self.models, |left, right| {
                keys.text(left.stable_key)
                    .cmp(keys.text(right.stable_key))
                    .then_with(|| (left.kind, left.id).cmp(&(right.kind, right.id)))
            });
            crate::internal_core::sort_by_dyn(&mut self.budgets, |left, right| {
                keys.text(left.stable_key)
                    .cmp(keys.text(right.stable_key))
                    .then_with(|| (left.reason, left.id).cmp(&(right.reason, right.id)))
            });
        }

        let node_remap = IdRemap::build(&self.nodes, |node| node.id.0, DataFlowNodeId);
        let model_remap = IdRemap::build(&self.models, |model| model.id.0, DataFlowModelId);
        let budget_remap = IdRemap::build(&self.budgets, |budget| budget.id.0, DataFlowBudgetId);

        for (index, node) in self.nodes.iter_mut().enumerate() {
            node.id = DataFlowNodeId(index as u64);
            if let Some(model) = node.model.and_then(|id| model_remap.get(id.0)) {
                node.model = Some(model);
            }
        }
        for (index, model) in self.models.iter_mut().enumerate() {
            model.id = DataFlowModelId(index as u64);
        }
        for (index, budget) in self.budgets.iter_mut().enumerate() {
            budget.id = DataFlowBudgetId(index as u64);
        }

        self.edges = self
            .edges
            .into_iter()
            .map(DataFlowEdgeFact::normalized)
            .map(|mut edge| {
                if let Some(remapped) = node_remap.get(edge.from.0) {
                    edge.from = remapped;
                }
                if let Some(remapped) = node_remap.get(edge.to.0) {
                    edge.to = remapped;
                }
                if let Some(model) = edge.model.and_then(|id| model_remap.get(id.0)) {
                    edge.model = Some(model);
                }
                if let Some(budget) = edge.budget.and_then(|id| budget_remap.get(id.0)) {
                    edge.budget = Some(budget);
                }
                edge
            })
            .collect();
        interner.sort_by_key_text(
            &mut self.edges,
            |row| row.stable_key,
            |row| (row.from, row.to, row.kind, row.algorithm, row.id),
        );
        for (index, edge) in self.edges.iter_mut().enumerate() {
            edge.id = DataFlowEdgeId(index as u64);
        }
        self
    }
}

#[derive(Debug, Clone, Default)]
struct DataFlowIndexes {
    by_node_kind: BTreeMap<DataFlowNodeKind, Vec<usize>>,
    by_edge_kind: BTreeMap<DataFlowEdgeKind, Vec<usize>>,
    by_status: BTreeMap<DataFlowStatus, Vec<usize>>,
    by_budget_reason: BTreeMap<DataFlowBudgetReason, Vec<usize>>,
    by_provenance: BTreeMap<DataFlowProvenance, Vec<usize>>,
    by_place: BTreeMap<PlaceId, Vec<usize>>,
    by_operation: BTreeMap<MirOpId, Vec<usize>>,
    by_call_site: BTreeMap<CallSiteId, Vec<usize>>,
    by_function: BTreeMap<FunctionId, Vec<usize>>,
    outgoing: BTreeMap<DataFlowNodeId, Vec<usize>>,
    incoming: BTreeMap<DataFlowNodeId, Vec<usize>>,
}

#[derive(Debug, Clone, Default)]
pub struct DataFlowStore {
    output: DataFlowOutput,
    indexes: OnceLock<DataFlowIndexes>,
}

impl DataFlowStore {
    pub fn from_output(
        output: DataFlowOutput,
        interner: &StableKeyInterner,
    ) -> Result<Self, AnalysisError> {
        validate_references(&output, interner)?;
        let output = output.normalized(interner);
        Self::from_normalized_output(output, interner)
    }

    pub(crate) fn from_normalized_output(
        output: DataFlowOutput,
        interner: &StableKeyInterner,
    ) -> Result<Self, AnalysisError> {
        validate_normalized_references(&output, interner)?;
        reject_adjacent_duplicate_keys(
            interner,
            &output.nodes,
            |node| node.stable_key,
            "data-flow node stable key",
        )?;
        reject_adjacent_duplicate_keys(
            interner,
            &output.edges,
            |edge| edge.stable_key,
            "data-flow edge stable key",
        )?;
        reject_adjacent_duplicate_keys(
            interner,
            &output.models,
            |model| model.stable_key,
            "data-flow model stable key",
        )?;
        reject_adjacent_duplicate_keys(
            interner,
            &output.budgets,
            |budget| budget.stable_key,
            "data-flow budget stable key",
        )?;

        Ok(Self {
            output,
            indexes: OnceLock::new(),
        })
    }

    fn indexes(&self) -> &DataFlowIndexes {
        self.indexes.get_or_init(|| {
            let mut indexes = DataFlowIndexes::default();
            for (index, node) in self.output.nodes.iter().enumerate() {
                indexes
                    .by_node_kind
                    .entry(node.kind)
                    .or_default()
                    .push(index);
                if let Some(place) = node.place {
                    indexes.by_place.entry(place).or_default().push(index);
                }
                if let Some(operation) = node.operation {
                    indexes
                        .by_operation
                        .entry(operation)
                        .or_default()
                        .push(index);
                }
                if let Some(call_site) = node.call_site {
                    indexes
                        .by_call_site
                        .entry(call_site)
                        .or_default()
                        .push(index);
                }
                if let Some(function) = node.function {
                    indexes.by_function.entry(function).or_default().push(index);
                }
            }
            for (index, edge) in self.output.edges.iter().enumerate() {
                indexes
                    .by_edge_kind
                    .entry(edge.kind)
                    .or_default()
                    .push(index);
                indexes
                    .by_status
                    .entry(edge.status)
                    .or_default()
                    .push(index);
                indexes
                    .by_provenance
                    .entry(edge.provenance)
                    .or_default()
                    .push(index);
                indexes.outgoing.entry(edge.from).or_default().push(index);
                indexes.incoming.entry(edge.to).or_default().push(index);
            }
            for (index, budget) in self.output.budgets.iter().enumerate() {
                indexes
                    .by_budget_reason
                    .entry(budget.reason)
                    .or_default()
                    .push(index);
            }
            indexes
        })
    }

    pub fn nodes(&self) -> &[DataFlowNodeFact] {
        &self.output.nodes
    }

    pub fn edges(&self) -> &[DataFlowEdgeFact] {
        &self.output.edges
    }

    pub fn models(&self) -> &[DataFlowModelFact] {
        &self.output.models
    }

    pub fn budgets(&self) -> &[DataFlowBudgetFact] {
        &self.output.budgets
    }

    pub fn outgoing(&self, node: DataFlowNodeId) -> Vec<&DataFlowEdgeFact> {
        self.edge_refs(self.indexes().outgoing.get(&node))
    }

    pub fn by_place(&self, place: PlaceId) -> Vec<&DataFlowNodeFact> {
        self.node_refs(self.indexes().by_place.get(&place))
    }

    pub fn by_operation(&self, operation: MirOpId) -> Vec<&DataFlowNodeFact> {
        self.node_refs(self.indexes().by_operation.get(&operation))
    }

    pub fn by_edge_kind(&self, kind: DataFlowEdgeKind) -> Vec<&DataFlowEdgeFact> {
        self.edge_refs(self.indexes().by_edge_kind.get(&kind))
    }

    pub fn by_status(&self, status: DataFlowStatus) -> Vec<&DataFlowEdgeFact> {
        self.edge_refs(self.indexes().by_status.get(&status))
    }

    pub fn budgets_by_reason(&self, reason: DataFlowBudgetReason) -> Vec<&DataFlowBudgetFact> {
        self.budget_refs(self.indexes().by_budget_reason.get(&reason))
    }

    fn node_refs(&self, indexes: Option<&Vec<usize>>) -> Vec<&DataFlowNodeFact> {
        indexes.map_or_else(Vec::new, |indexes| {
            indexes
                .iter()
                .map(|index| &self.output.nodes[*index])
                .collect()
        })
    }

    fn edge_refs(&self, indexes: Option<&Vec<usize>>) -> Vec<&DataFlowEdgeFact> {
        indexes.map_or_else(Vec::new, |indexes| {
            indexes
                .iter()
                .map(|index| &self.output.edges[*index])
                .collect()
        })
    }

    fn budget_refs(&self, indexes: Option<&Vec<usize>>) -> Vec<&DataFlowBudgetFact> {
        indexes.map_or_else(Vec::new, |indexes| {
            indexes
                .iter()
                .map(|index| &self.output.budgets[*index])
                .collect()
        })
    }
}

pub(crate) fn validate_references(
    output: &DataFlowOutput,
    interner: &StableKeyInterner,
) -> Result<(), AnalysisError> {
    let nodes = collect_unique_ids(
        output.nodes.iter().map(|node| node.id),
        output.nodes.len(),
        "data-flow node id",
    )?;
    let models = collect_unique_ids(
        output.models.iter().map(|model| model.id),
        output.models.len(),
        "data-flow model id",
    )?;
    let budgets = collect_unique_ids(
        output.budgets.iter().map(|budget| budget.id),
        output.budgets.len(),
        "data-flow budget id",
    )?;

    for node in &output.nodes {
        if let Some(model) = node.model
            && !models.contains(&model)
        {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!(
                    "data-flow node `{}` references missing model",
                    interner.resolve(node.stable_key)
                ),
            });
        }
    }

    for edge in &output.edges {
        if !nodes.contains(&edge.from) || !nodes.contains(&edge.to) {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!(
                    "data-flow edge `{}` references missing endpoint",
                    interner.resolve(edge.stable_key)
                ),
            });
        }
        if let Some(model) = edge.model
            && !models.contains(&model)
        {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!(
                    "data-flow edge `{}` references missing model",
                    interner.resolve(edge.stable_key)
                ),
            });
        }
        if let Some(budget) = edge.budget
            && !budgets.contains(&budget)
        {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!(
                    "data-flow edge `{}` references missing budget",
                    interner.resolve(edge.stable_key)
                ),
            });
        }
        if matches!(
            edge.status,
            DataFlowStatus::BudgetExceeded | DataFlowStatus::Unknown | DataFlowStatus::Unsupported
        ) && edge.kind == DataFlowEdgeKind::BudgetTruncated
            && edge.budget.is_none()
        {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!(
                    "data-flow edge `{}` is budget-linked but has no budget row",
                    interner.resolve(edge.stable_key)
                ),
            });
        }
    }

    Ok(())
}

fn validate_normalized_references(
    output: &DataFlowOutput,
    interner: &StableKeyInterner,
) -> Result<(), AnalysisError> {
    let has_node = |id: DataFlowNodeId| {
        output
            .nodes
            .get(id.0 as usize)
            .is_some_and(|node| node.id == id)
    };
    let has_model = |id: DataFlowModelId| {
        output
            .models
            .get(id.0 as usize)
            .is_some_and(|model| model.id == id)
    };
    let has_budget = |id: DataFlowBudgetId| {
        output
            .budgets
            .get(id.0 as usize)
            .is_some_and(|budget| budget.id == id)
    };

    for node in &output.nodes {
        if let Some(model) = node.model
            && !has_model(model)
        {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!(
                    "data-flow node `{}` references missing model",
                    interner.resolve(node.stable_key)
                ),
            });
        }
    }

    for edge in &output.edges {
        if !has_node(edge.from) || !has_node(edge.to) {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!(
                    "data-flow edge `{}` references missing endpoint",
                    interner.resolve(edge.stable_key)
                ),
            });
        }
        if let Some(model) = edge.model
            && !has_model(model)
        {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!(
                    "data-flow edge `{}` references missing model",
                    interner.resolve(edge.stable_key)
                ),
            });
        }
        if let Some(budget) = edge.budget
            && !has_budget(budget)
        {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!(
                    "data-flow edge `{}` references missing budget",
                    interner.resolve(edge.stable_key)
                ),
            });
        }
        if matches!(
            edge.status,
            DataFlowStatus::BudgetExceeded | DataFlowStatus::Unknown | DataFlowStatus::Unsupported
        ) && edge.kind == DataFlowEdgeKind::BudgetTruncated
            && edge.budget.is_none()
        {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!(
                    "data-flow edge `{}` is budget-linked but has no budget row",
                    interner.resolve(edge.stable_key)
                ),
            });
        }
    }

    Ok(())
}

fn collect_unique_ids<T>(
    ids: impl Iterator<Item = T>,
    len: usize,
    label: &'static str,
) -> Result<HashSet<T>, AnalysisError>
where
    T: Copy + Eq + std::hash::Hash + std::fmt::Debug,
{
    let mut seen = HashSet::with_capacity(len);
    for id in ids {
        if !seen.insert(id) {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!("duplicate {label} `{id:?}`"),
            });
        }
    }
    Ok(seen)
}

fn reject_adjacent_duplicate_keys<T>(
    interner: &StableKeyInterner,
    rows: &[T],
    key: impl Fn(&T) -> StableKeyId,
    label: &'static str,
) -> Result<(), AnalysisError> {
    for pair in rows.windows(2) {
        let left = key(&pair[0]);
        if left == key(&pair[1]) {
            return Err(AnalysisError::InvalidFact {
                provider: "polint.data_flow",
                reason: format!("duplicate {label} `{}`", interner.resolve(left)),
            });
        }
    }
    Ok(())
}

pub fn next_data_flow_node_id(nodes: &[DataFlowNodeFact]) -> DataFlowNodeId {
    DataFlowNodeId(nodes.len() as u64)
}

pub fn next_data_flow_edge_id(edges: &[DataFlowEdgeFact]) -> DataFlowEdgeId {
    DataFlowEdgeId(edges.len() as u64)
}

pub fn next_data_flow_model_id(models: &[DataFlowModelFact]) -> DataFlowModelId {
    DataFlowModelId(models.len() as u64)
}

pub fn next_data_flow_budget_id(budgets: &[DataFlowBudgetFact]) -> DataFlowBudgetId {
    DataFlowBudgetId(budgets.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_neutral::data_flow::facts::{
        DataFlowAlgorithm, DataFlowConfidence, DataFlowModelKind, DataFlowPrecision,
        DataFlowProvenance, DataFlowValidation,
    };
    use crate::internal_core::Language;

    #[test]
    fn output_sorts_and_reassigns_ids_with_edge_endpoint_remap() {
        let interner = crate::internal_core::test_stable_key_interner();
        let output = DataFlowOutput {
            nodes: vec![node(9, "node:z"), node(3, "node:a")],
            edges: vec![edge(7, 9, 3, "edge:z_to_a")],
            models: Vec::new(),
            budgets: Vec::new(),
        }
        .normalized(&interner);

        assert_eq!(
            interner.resolve(output.nodes[0].stable_key).as_ref(),
            "node:a"
        );
        assert_eq!(output.nodes[0].id, DataFlowNodeId(0));
        assert_eq!(output.edges[0].from, DataFlowNodeId(1));
        assert_eq!(output.edges[0].to, DataFlowNodeId(0));
        assert_eq!(output.edges[0].id, DataFlowEdgeId(0));
    }

    #[test]
    fn store_rejects_dangling_edge_endpoints() {
        let result = DataFlowStore::from_output(
            DataFlowOutput {
                nodes: vec![node(0, "node:a")],
                edges: vec![edge(0, 0, 4, "edge:dangling")],
                models: Vec::new(),
                budgets: Vec::new(),
            },
            &crate::internal_core::test_stable_key_interner(),
        );

        assert!(result.is_err());
    }

    #[test]
    fn store_rejects_dangling_edge_endpoint_that_collides_after_normalization() {
        let result = DataFlowStore::from_output(
            DataFlowOutput {
                nodes: vec![node(10, "node:a"), node(20, "node:b")],
                edges: vec![edge(0, 10, 0, "edge:dangling-colliding")],
                models: Vec::new(),
                budgets: Vec::new(),
            },
            &crate::internal_core::test_stable_key_interner(),
        );

        assert!(result.is_err());
    }

    #[test]
    fn store_rejects_dangling_model_reference_that_collides_after_normalization() {
        let mut source = node(10, "node:source");
        source.model = Some(DataFlowModelId(0));

        let result = DataFlowStore::from_output(
            DataFlowOutput {
                nodes: vec![source],
                edges: Vec::new(),
                models: vec![model(10, "model:source")],
                budgets: Vec::new(),
            },
            &crate::internal_core::test_stable_key_interner(),
        );

        assert!(result.is_err());
    }

    #[test]
    fn store_rejects_duplicate_node_ids_before_endpoint_remap() {
        let result = DataFlowStore::from_output(
            DataFlowOutput {
                nodes: vec![node(10, "node:a"), node(10, "node:b")],
                edges: vec![edge(0, 10, 10, "edge:ambiguous")],
                models: Vec::new(),
                budgets: Vec::new(),
            },
            &crate::internal_core::test_stable_key_interner(),
        );

        assert!(result.is_err());
    }

    #[test]
    fn store_rejects_duplicate_model_ids_before_model_remap() {
        let mut source = node(10, "node:source");
        source.model = Some(DataFlowModelId(20));

        let result = DataFlowStore::from_output(
            DataFlowOutput {
                nodes: vec![source],
                edges: Vec::new(),
                models: vec![model(20, "model:a"), model(20, "model:b")],
                budgets: Vec::new(),
            },
            &crate::internal_core::test_stable_key_interner(),
        );

        assert!(result.is_err());
    }

    #[test]
    fn store_indexes_budget_rows_and_unknown_edges() {
        let mut budget_edge = edge(0, 0, 1, "edge:budget");
        budget_edge.kind = DataFlowEdgeKind::BudgetTruncated;
        budget_edge.status = DataFlowStatus::BudgetExceeded;
        budget_edge.budget = Some(DataFlowBudgetId(5));

        let store = DataFlowStore::from_output(
            DataFlowOutput {
                nodes: vec![node(0, "node:a"), node(1, "node:b")],
                edges: vec![budget_edge],
                models: Vec::new(),
                budgets: vec![budget(5, "budget:path-depth")],
            },
            &crate::internal_core::test_stable_key_interner(),
        )
        .expect("budget-linked store is valid");

        assert_eq!(store.by_status(DataFlowStatus::BudgetExceeded).len(), 1);
        assert_eq!(
            store
                .budgets_by_reason(DataFlowBudgetReason::PathDepth)
                .len(),
            1
        );
    }

    #[test]
    fn store_rejects_budget_truncated_edge_without_budget_row() {
        let mut budget_edge = edge(0, 0, 1, "edge:budget-missing");
        budget_edge.kind = DataFlowEdgeKind::BudgetTruncated;
        budget_edge.status = DataFlowStatus::BudgetExceeded;

        let result = DataFlowStore::from_output(
            DataFlowOutput {
                nodes: vec![node(0, "node:a"), node(1, "node:b")],
                edges: vec![budget_edge],
                models: Vec::new(),
                budgets: Vec::new(),
            },
            &crate::internal_core::test_stable_key_interner(),
        );

        assert!(result.is_err());
    }

    fn node(id: u64, stable_key: &str) -> DataFlowNodeFact {
        DataFlowNodeFact {
            id: DataFlowNodeId(id),
            kind: DataFlowNodeKind::Place,
            language: Language::TypeScript,
            file: None,
            function: None,
            body: None,
            operation: None,
            cfg_node: None,
            place: Some(PlaceId(id)),
            symbol: None,
            reference: None,
            call_site: None,
            model: None,
            span: None,
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
        }
    }

    fn model(id: u64, stable_key: &str) -> DataFlowModelFact {
        DataFlowModelFact {
            id: DataFlowModelId(id),
            kind: DataFlowModelKind::Source,
            language: Language::TypeScript,
            provider_id: "test".to_string(),
            model_id: None,
            source_stable_key: None,
            status: DataFlowStatus::Present,
            precision: DataFlowPrecision::SetupAware,
            validation: DataFlowValidation::ReferentiallyValidated,
            confidence: DataFlowConfidence::High,
            provenance: DataFlowProvenance::Native,
            evidence: Vec::new(),
            payload_labels: Vec::new(),
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
        }
    }

    fn edge(id: u64, from: u64, to: u64, stable_key: &str) -> DataFlowEdgeFact {
        DataFlowEdgeFact {
            id: DataFlowEdgeId(id),
            from: DataFlowNodeId(from),
            to: DataFlowNodeId(to),
            kind: DataFlowEdgeKind::LocalAssignment,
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

    fn budget(id: u64, stable_key: &str) -> DataFlowBudgetFact {
        DataFlowBudgetFact {
            id: DataFlowBudgetId(id),
            reason: DataFlowBudgetReason::PathDepth,
            limit: 1,
            observed: 2,
            status: DataFlowStatus::BudgetExceeded,
            stable_key: crate::internal_core::stable_key_for_test(stable_key),
        }
    }
}
