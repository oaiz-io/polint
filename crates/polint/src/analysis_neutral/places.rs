use std::collections::BTreeMap;

use crate::analysis_api::FactFamily;
use crate::analysis_api::write_stable_key_text;
use crate::analysis_neutral::ids::PlaceId;
use crate::analysis_neutral::types::facts::TypeShape;
use crate::internal_core::{FileId, FunctionId, Language, StableKeyInterner};

pub use crate::ir::{PlaceFact, PlaceProjection, PlaceRoot, PlaceStatus, PlaceTypeFact};

#[derive(Debug, Default, Clone)]
pub struct PlaceTableBuilder {
    places: BTreeMap<String, PlaceDraft>,
}

#[derive(Debug, Clone)]
pub struct PlaceInsert {
    pub language: Language,
    pub file: Option<FileId>,
    pub function: Option<FunctionId>,
    pub root: PlaceRoot,
    pub projections: Vec<PlaceProjection>,
    pub status: PlaceStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaceStableContext {
    file_key: String,
    function_key: String,
    body_key: String,
}

impl PlaceStableContext {
    pub fn new(
        file_key: impl Into<String>,
        function_key: impl Into<String>,
        body_key: impl Into<String>,
    ) -> Self {
        Self {
            file_key: file_key.into(),
            function_key: function_key.into(),
            body_key: body_key.into(),
        }
    }

    pub fn file_key(&self) -> &str {
        &self.file_key
    }

    pub fn body_key(&self) -> &str {
        &self.body_key
    }

    #[cfg(test)]
    fn for_test() -> Self {
        Self::new("test-file", "test-function", "test-body")
    }
}

impl PlaceTableBuilder {
    pub fn insert_with_context(
        &mut self,
        context: &PlaceStableContext,
        place: PlaceInsert,
    ) -> String {
        self.insert_typed_with_context(context, place, None)
    }

    pub fn insert_typed_with_context(
        &mut self,
        context: &PlaceStableContext,
        place: PlaceInsert,
        ty: Option<TypeShape>,
    ) -> String {
        let stable_key = stable_key_for(place.language, context, &place.root, &place.projections);
        let draft = self
            .places
            .entry(stable_key.clone())
            .or_insert_with(|| PlaceDraft {
                language: place.language,
                file: place.file,
                function: place.function,
                root: place.root,
                projections: place.projections,
                ty: ty.clone(),
                status: place.status,
            });
        if draft.ty.is_none() {
            draft.ty = ty;
        }
        stable_key
    }

    pub fn finish_with_types(
        self,
        interner: &StableKeyInterner,
    ) -> (Vec<PlaceFact>, Vec<PlaceTypeFact>) {
        let mut place_types = Vec::new();
        let places = self
            .places
            .into_iter()
            .enumerate()
            .map(|(index, (stable_key, draft))| {
                let id = PlaceId(index as u64);
                if let Some(ty) = draft.ty {
                    place_types.push(PlaceTypeFact { place: id, ty });
                }
                PlaceFact {
                    id,
                    language: draft.language,
                    file: draft.file,
                    function: draft.function,
                    root: draft.root,
                    projections: draft.projections,
                    stable_key: interner.intern(stable_key),
                    status: draft.status,
                }
            })
            .collect();
        (places, place_types)
    }
}

#[derive(Debug, Clone)]
struct PlaceDraft {
    language: Language,
    file: Option<FileId>,
    function: Option<FunctionId>,
    root: PlaceRoot,
    projections: Vec<PlaceProjection>,
    ty: Option<TypeShape>,
    status: PlaceStatus,
}

fn stable_key_for(
    language: Language,
    context: &PlaceStableContext,
    root: &PlaceRoot,
    projections: &[PlaceProjection],
) -> String {
    let language = format!("{language:?}");
    let count = projections.len().to_string();
    let mut parts = Vec::with_capacity(7 + projections.len());
    parts.extend([
        ("language", language.as_str()),
        ("file", context.file_key.as_str()),
        ("function", context.function_key.as_str()),
        ("projection_count", count.as_str()),
    ]);
    let number;
    match root {
        PlaceRoot::Local { name, .. } => {
            parts.extend([("root_kind", "local"), ("root_name", name.as_str())])
        }
        PlaceRoot::ScopedLocal {
            name,
            declaration_start,
            ..
        } => {
            number = declaration_start.to_string();
            parts.extend([
                ("root_kind", "scoped_local"),
                ("root_name", name.as_str()),
                ("declaration_start", &number),
            ]);
        }
        PlaceRoot::Parameter { index, name, .. } => {
            number = index.to_string();
            parts.extend([
                ("root_kind", "parameter"),
                ("parameter_index", &number),
                ("root_name", name.as_deref().unwrap_or_default()),
            ]);
        }
        PlaceRoot::Global { name, .. } => {
            parts.extend([("root_kind", "global"), ("root_name", name.as_str())])
        }
        PlaceRoot::Temporary { ordinal, .. } => {
            number = ordinal.to_string();
            parts.extend([
                ("root_kind", "temporary"),
                ("root_body", context.body_key.as_str()),
                ("temporary_ordinal", &number),
            ]);
        }
        PlaceRoot::CallReturn { call } => {
            number = call.0.to_string();
            parts.extend([("root_kind", "call_return"), ("call_start_byte", &number)]);
        }
        PlaceRoot::Unknown { evidence } => {
            parts.extend([("root_kind", "unknown"), ("evidence", evidence.as_str())])
        }
    }
    let projected = projections
        .iter()
        .enumerate()
        .map(|(index, part)| (projection_label(index), projection_part(part)))
        .collect::<Vec<_>>();
    parts.extend(projected.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let mut key = String::new();
    write_stable_key_text(&mut key, FactFamily::Place, &mut parts);
    key
}

fn projection_label(index: usize) -> String {
    format!("projection_{index:06}")
}

fn projection_part(projection: &PlaceProjection) -> String {
    match projection {
        PlaceProjection::Field(name) => format!("field:{name}"),
        PlaceProjection::Property(name) => format!("property:{name}"),
        PlaceProjection::IndexKnown(index) => format!("index_known:{index}"),
        PlaceProjection::IndexUnknown { evidence } => format!("index_unknown:{evidence}"),
        PlaceProjection::Deref => "deref".to_string(),
        PlaceProjection::AwaitResult => "await_result".to_string(),
        PlaceProjection::CallReturn(call) => format!("call_return_start_byte:{}", call.0),
        PlaceProjection::Unknown { evidence } => format!("unknown:{evidence}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_neutral::ids::{CallSiteId, MirBodyId, PlaceId};
    use crate::internal_core::{FileId, FunctionId, Language, SymbolId};

    fn single_place_key(root: PlaceRoot, projections: Vec<PlaceProjection>) -> String {
        let mut builder = PlaceTableBuilder::default();
        let interner = crate::internal_core::StableKeyInterner::default();
        builder.insert_with_context(
            &PlaceStableContext::for_test(),
            PlaceInsert {
                language: Language::TypeScript,
                file: Some(FileId::from_raw(1)),
                function: Some(FunctionId::from_raw(10)),
                root,
                projections,
                status: PlaceStatus::Resolved,
            },
        );
        let stable_key = builder.finish_with_types(&interner).0.remove(0).stable_key;
        interner.resolve(stable_key).to_string()
    }

    #[test]
    fn place_stable_keys_distinguish_supported_root_kinds() {
        let roots = [
            PlaceRoot::ScopedLocal {
                function: FunctionId::from_raw(10),
                name: "value".to_string(),
                declaration_start: 10,
            },
            PlaceRoot::ScopedLocal {
                function: FunctionId::from_raw(10),
                name: "value".to_string(),
                declaration_start: 20,
            },
            PlaceRoot::Local {
                function: FunctionId::from_raw(10),
                name: "value".to_string(),
            },
            PlaceRoot::Parameter {
                function: FunctionId::from_raw(10),
                index: 0,
                name: Some("value".to_string()),
            },
            PlaceRoot::Global {
                symbol: Some(SymbolId::from_raw(3)),
                name: "value".to_string(),
            },
            PlaceRoot::Temporary {
                body: MirBodyId(4),
                ordinal: 0,
            },
            PlaceRoot::CallReturn {
                call: CallSiteId(5),
            },
            PlaceRoot::Unknown {
                evidence: "dynamic root".to_string(),
            },
        ];

        let mut keys = roots
            .into_iter()
            .map(|root| single_place_key(root, Vec::new()))
            .collect::<Vec<_>>();
        keys.sort();
        keys.dedup();

        assert_eq!(keys.len(), 8);
    }

    #[test]
    fn place_projection_stable_keys_preserve_projection_order() {
        let ordered = single_place_key(
            PlaceRoot::Local {
                function: FunctionId::from_raw(10),
                name: "value".to_string(),
            },
            vec![
                PlaceProjection::Field("field".to_string()),
                PlaceProjection::Property("prop".to_string()),
                PlaceProjection::IndexKnown("0".to_string()),
                PlaceProjection::IndexUnknown {
                    evidence: "dynamic index".to_string(),
                },
                PlaceProjection::Deref,
                PlaceProjection::AwaitResult,
                PlaceProjection::CallReturn(CallSiteId(8)),
                PlaceProjection::Unknown {
                    evidence: "dynamic projection".to_string(),
                },
            ],
        );
        let reversed = single_place_key(
            PlaceRoot::Local {
                function: FunctionId::from_raw(10),
                name: "value".to_string(),
            },
            vec![
                PlaceProjection::Unknown {
                    evidence: "dynamic projection".to_string(),
                },
                PlaceProjection::CallReturn(CallSiteId(8)),
                PlaceProjection::AwaitResult,
                PlaceProjection::Deref,
                PlaceProjection::IndexUnknown {
                    evidence: "dynamic index".to_string(),
                },
                PlaceProjection::IndexKnown("0".to_string()),
                PlaceProjection::Property("prop".to_string()),
                PlaceProjection::Field("field".to_string()),
            ],
        );

        assert_ne!(ordered, reversed);
        assert!(ordered.contains("projection_000000"));
        assert!(ordered.contains("projection_000007"));
    }

    #[test]
    fn place_table_builder_assigns_dense_ids_by_sorted_stable_key() {
        let interner = crate::internal_core::StableKeyInterner::default();
        let mut builder = PlaceTableBuilder::default();
        builder.insert_with_context(
            &PlaceStableContext::for_test(),
            PlaceInsert {
                language: Language::Go,
                file: Some(FileId::from_raw(1)),
                function: Some(FunctionId::from_raw(10)),
                root: PlaceRoot::Local {
                    function: FunctionId::from_raw(10),
                    name: "zeta".to_string(),
                },
                projections: Vec::new(),
                status: PlaceStatus::Resolved,
            },
        );
        builder.insert_with_context(
            &PlaceStableContext::for_test(),
            PlaceInsert {
                language: Language::Go,
                file: Some(FileId::from_raw(1)),
                function: Some(FunctionId::from_raw(10)),
                root: PlaceRoot::Local {
                    function: FunctionId::from_raw(10),
                    name: "alpha".to_string(),
                },
                projections: Vec::new(),
                status: PlaceStatus::Resolved,
            },
        );

        let places = builder.finish_with_types(&interner).0;

        assert_eq!(
            places.iter().map(|place| place.id).collect::<Vec<_>>(),
            vec![PlaceId(0), PlaceId(1)]
        );
        let first = interner.resolve(places[0].stable_key);
        let second = interner.resolve(places[1].stable_key);
        assert!(first < second);
        assert!(!first.contains("place_id"));
        assert!(!second.contains("PlaceId"));
    }

    #[test]
    fn place_stable_keys_use_stable_context_not_dense_run_ids() {
        let context = PlaceStableContext::new(
            "src/auth.go",
            "function:auth.Authorize:stable",
            "body:auth.Authorize:stable",
        );
        let mut first = PlaceTableBuilder::default();
        let first_key = first.insert_with_context(
            &context,
            PlaceInsert {
                language: Language::Go,
                file: Some(FileId::from_raw(1)),
                function: Some(FunctionId::from_raw(10)),
                root: PlaceRoot::Temporary {
                    body: MirBodyId(4),
                    ordinal: 12,
                },
                projections: vec![PlaceProjection::CallReturn(CallSiteId(8))],
                status: PlaceStatus::Partial,
            },
        );
        let mut second = PlaceTableBuilder::default();
        let second_key = second.insert_with_context(
            &context,
            PlaceInsert {
                language: Language::Go,
                file: Some(FileId::from_raw(99)),
                function: Some(FunctionId::from_raw(77)),
                root: PlaceRoot::Temporary {
                    body: MirBodyId(44),
                    ordinal: 12,
                },
                projections: vec![PlaceProjection::CallReturn(CallSiteId(8))],
                status: PlaceStatus::Partial,
            },
        );

        assert_eq!(first_key, second_key);
        assert!(!first_key.contains("FileId"));
        assert!(!first_key.contains("FunctionId"));
        assert!(!first_key.contains("MirBodyId"));
        assert!(!first_key.contains("root_function"));
        assert!(!first_key.contains("root_symbol"));
    }
}
