fn stable_id_hash(parts: &[&str]) -> String {
    let mut hash = 0xcbf29ce484222325_u64;
    for part in parts {
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xfe;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

use crate::analysis_api::{SymbolKind, SymbolNamespace};
use crate::internal_core::{DefinitionId, Language, ReferenceId, Span, SymbolId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StableSymbolKey {
    language: Language,
    module_key: Option<String>,
    package_key: Option<String>,
    file_key: Option<String>,
    owner_chain: Vec<String>,
    namespace: SymbolNamespace,
    kind: SymbolKind,
    name: String,
    primary_span: Option<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StableDefinitionKey {
    symbol: StableSymbolKey,
    file_key: String,
    span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StableReferenceKey {
    target: Option<StableSymbolKey>,
    language: Language,
    file_key: String,
    name: String,
    span: Span,
}

impl StableSymbolKey {
    #[expect(
        clippy::too_many_arguments,
        reason = "stable symbol keys are constructed from the normalized identity tuple"
    )]
    pub fn new(
        language: Language,
        module_key: Option<String>,
        package_key: Option<String>,
        file_key: Option<String>,
        owner_chain: Vec<String>,
        namespace: SymbolNamespace,
        kind: SymbolKind,
        name: String,
        primary_span: Option<Span>,
    ) -> Self {
        Self {
            language,
            module_key,
            package_key,
            file_key,
            owner_chain,
            namespace,
            kind,
            name,
            primary_span,
        }
    }

    #[cfg(test)]
    pub fn set_namespace(&mut self, namespace: SymbolNamespace) {
        self.namespace = namespace;
    }

    #[cfg(test)]
    pub fn set_kind(&mut self, kind: SymbolKind) {
        self.kind = kind;
    }

    pub fn stable_key(&self) -> String {
        encode_tagged_parts(
            "symbol",
            [
                ("language", language_key(self.language)),
                ("module", optional_part(self.module_key.as_deref())),
                ("package", optional_part(self.package_key.as_deref())),
                ("file", optional_part(self.file_key.as_deref())),
                ("owner", &encode_repeated_parts(&self.owner_chain)),
                ("namespace", namespace_key(self.namespace)),
                ("kind", kind_key(self.kind)),
                ("name", &self.name),
                ("span", &optional_span_part(self.primary_span.as_ref())),
            ],
        )
    }
}

impl StableDefinitionKey {
    pub fn new(symbol: StableSymbolKey, file_key: impl Into<String>, span: Span) -> Self {
        Self {
            symbol,
            file_key: file_key.into(),
            span,
        }
    }

    pub fn stable_key(&self) -> String {
        encode_tagged_parts(
            "definition",
            [
                ("symbol", &self.symbol.stable_key()),
                ("file", &self.file_key),
                ("span", &span_part(&self.span)),
            ],
        )
    }
}

impl StableReferenceKey {
    pub fn resolved(target: StableSymbolKey, file_key: impl Into<String>, span: Span) -> Self {
        let language = target.language;
        let name = target.name.clone();
        Self {
            target: Some(target),
            language,
            file_key: file_key.into(),
            name,
            span,
        }
    }

    pub fn unresolved(
        language: Language,
        file_key: impl Into<String>,
        name: impl Into<String>,
        span: Span,
    ) -> Self {
        Self {
            target: None,
            language,
            file_key: file_key.into(),
            name: name.into(),
            span,
        }
    }

    pub fn stable_key(&self) -> String {
        let target = self.target.as_ref().map(StableSymbolKey::stable_key);
        Self::encode(
            target.as_deref(),
            self.language,
            &self.file_key,
            &self.name,
            &self.span,
        )
    }

    /// Write a reference from an already encoded symbol. A file can
    /// contain many references to the same declaration.
    pub(crate) fn encode(
        target: Option<&str>,
        language: Language,
        file: &str,
        name: &str,
        span: &Span,
    ) -> String {
        encode_tagged_parts(
            "reference",
            [
                ("target", optional_part(target)),
                ("language", language_key(language)),
                ("file", file),
                ("name", name),
                ("span", &span_part(span)),
            ],
        )
    }
}

pub type StableKeyHash = fn(&str) -> String;

pub fn default_stable_key_hash(stable_key: &str) -> String {
    stable_id_hash(&[stable_key])
}

#[cfg(test)]
pub fn symbol_id_from_key(key: &StableSymbolKey) -> SymbolId {
    SymbolId::from_raw(id_from_stable_key_with_hash(
        &key.stable_key(),
        default_stable_key_hash,
    ))
}

#[cfg(test)]
pub fn definition_id_from_key(key: &StableDefinitionKey) -> DefinitionId {
    DefinitionId::from_raw(id_from_stable_key_with_hash(
        &key.stable_key(),
        default_stable_key_hash,
    ))
}

#[cfg(test)]
pub fn reference_id_from_key(key: &StableReferenceKey) -> ReferenceId {
    ReferenceId::from_raw(id_from_stable_key_with_hash(
        &key.stable_key(),
        default_stable_key_hash,
    ))
}

pub(super) fn id_from_stable_key_with_hash(stable_key: &str, hash: StableKeyHash) -> u64 {
    digest_to_u64(&hash(stable_key))
}

fn digest_to_u64(digest: &str) -> u64 {
    let prefix = digest.get(..16).unwrap_or(digest);
    match u64::from_str_radix(prefix, 16) {
        Ok(value) => value,
        Err(_) => {
            let fallback = stable_id_hash(&[digest]);
            let fallback_prefix = fallback.get(..16).unwrap_or(fallback.as_str());
            u64::from_str_radix(fallback_prefix, 16)
                .unwrap_or_else(|_| deterministic_bytes_to_u64(fallback.as_bytes()))
        }
    }
}

fn deterministic_bytes_to_u64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn encode_tagged_parts<const N: usize>(kind: &str, parts: [(&str, &str); N]) -> String {
    let capacity = kind.len()
        + 4
        + parts
            .iter()
            .map(|(k, v)| k.len() + v.len() + 6)
            .sum::<usize>();
    let mut encoded = String::with_capacity(capacity);
    push_part(&mut encoded, kind);
    for (label, value) in parts {
        encoded.push('|');
        encoded.push_str(label);
        encoded.push('=');
        push_part(&mut encoded, value);
    }
    encoded
}

/// Lengths describe normalized UTF-8 bytes. Most parts are already
/// normalized and can be copied straight into the enclosing key.
fn push_part(encoded: &mut String, part: &str) {
    use std::fmt::Write as _;
    let normalized;
    let value = if part.contains('\\') || part.contains('\n') {
        normalized = part.replace('\\', "/").replace('\n', "\\n");
        normalized.as_str()
    } else {
        part
    };
    write!(encoded, "{}:", value.len()).expect("write to string");
    encoded.push_str(value);
}

fn encode_repeated_parts(parts: &[String]) -> String {
    let mut encoded = String::new();
    for part in parts {
        if !encoded.is_empty() {
            encoded.push('/');
        }
        push_part(&mut encoded, part);
    }
    encoded
}

fn optional_part(part: Option<&str>) -> &str {
    part.unwrap_or("<none>")
}

fn optional_span_part(span: Option<&Span>) -> String {
    span.map_or_else(|| "<none>".to_string(), span_part)
}

fn span_part(span: &Span) -> String {
    format!(
        "{}-{}:{}:{}-{}:{}",
        span.start_byte,
        span.end_byte,
        span.start_line,
        span.start_col,
        span.end_line,
        span.end_col
    )
}

fn language_key(language: Language) -> &'static str {
    match language {
        Language::Go => "go",
        Language::TypeScript => "typescript",
        Language::Tsx => "tsx",
        Language::JavaScript => "javascript",
        Language::Jsx => "jsx",
        Language::Unknown => "unknown",
        _ => "unknown",
    }
}

fn namespace_key(namespace: SymbolNamespace) -> &'static str {
    match namespace {
        SymbolNamespace::Value => "value",
        SymbolNamespace::Type => "type",
        SymbolNamespace::Namespace => "namespace",
        SymbolNamespace::Package => "package",
        SymbolNamespace::Module => "module",
        SymbolNamespace::Unknown => "unknown",
        _ => "unknown",
    }
}

fn kind_key(kind: SymbolKind) -> &'static str {
    match kind {
        SymbolKind::Package => "package",
        SymbolKind::Module => "module",
        SymbolKind::File => "file",
        SymbolKind::Function => "function",
        SymbolKind::Method => "method",
        SymbolKind::Class => "class",
        SymbolKind::Interface => "interface",
        SymbolKind::TypeAlias => "type_alias",
        SymbolKind::Enum => "enum",
        SymbolKind::EnumMember => "enum_member",
        SymbolKind::Variable => "variable",
        SymbolKind::Constant => "constant",
        SymbolKind::Parameter => "parameter",
        SymbolKind::Field => "field",
        SymbolKind::Property => "property",
        SymbolKind::Namespace => "namespace",
        SymbolKind::Import => "import",
        SymbolKind::Export => "export",
        SymbolKind::Unknown => "unknown",
        _ => "unknown",
    }
}

#[cfg(test)]
mod symbol_graph_stable_ids {
    use super::{
        StableDefinitionKey, StableReferenceKey, StableSymbolKey, definition_id_from_key,
        reference_id_from_key, symbol_id_from_key,
    };
    use crate::analysis_api::{SymbolKind, SymbolNamespace};
    use crate::internal_core::{DefinitionId, Language, ReferenceId, Span, SymbolId};

    fn span(start_byte: u32, end_byte: u32) -> Span {
        Span::new(
            crate::internal_core::FileId::from_raw(7),
            start_byte,
            end_byte,
            3,
            5,
            3,
            9,
        )
    }

    fn button_key() -> StableSymbolKey {
        StableSymbolKey::new(
            Language::TypeScript,
            Some("module:ui".to_string()),
            Some("package:web".to_string()),
            Some("src/button.ts".to_string()),
            vec!["Button".to_string()],
            SymbolNamespace::Value,
            SymbolKind::Function,
            "render".to_string(),
            Some(span(10, 16)),
        )
    }

    #[test]
    fn nested_keys_preserve_normalized_byte_lengths() {
        let parts = [("name", "é\\a\nb"), ("file", "")];
        assert_eq!(
            super::encode_tagged_parts("key", parts),
            "3:key|name=7:é/a\\nb|file=0:"
        );
        let owner = super::encode_repeated_parts(&["x\ny".into(), "α".into()]);
        assert_eq!(
            super::encode_tagged_parts("key", [("owner", &owner)]),
            "3:key|owner=11:4:x/ny/2:α"
        );
    }

    #[test]
    fn identical_symbol_keys_produce_identical_ids() {
        let left = button_key();
        let right = button_key();

        assert_eq!(symbol_id_from_key(&left), symbol_id_from_key(&right));
    }

    #[test]
    fn symbol_id_changes_when_semantic_namespace_changes() {
        let mut changed = button_key();
        changed.set_namespace(SymbolNamespace::Type);

        assert_ne!(
            symbol_id_from_key(&button_key()),
            symbol_id_from_key(&changed)
        );
    }

    #[test]
    fn symbol_id_changes_when_kind_changes() {
        let mut changed = button_key();
        changed.set_kind(SymbolKind::Class);

        assert_ne!(
            symbol_id_from_key(&button_key()),
            symbol_id_from_key(&changed)
        );
    }

    #[test]
    fn definition_id_changes_when_definition_span_changes() {
        let symbol = button_key();
        let first = StableDefinitionKey::new(symbol.clone(), "src/button.ts", span(10, 16));
        let second = StableDefinitionKey::new(symbol, "src/button.ts", span(20, 26));

        assert_ne!(
            definition_id_from_key(&first),
            definition_id_from_key(&second)
        );
    }

    #[test]
    fn reference_id_changes_when_reference_span_changes() {
        let target = button_key();
        let first = StableReferenceKey::resolved(target.clone(), "src/app.ts", span(30, 36));
        let second = StableReferenceKey::resolved(target, "src/app.ts", span(40, 46));

        assert_ne!(
            reference_id_from_key(&first),
            reference_id_from_key(&second)
        );
    }

    #[test]
    fn stable_ids_do_not_include_transient_file_ids() {
        let first = Span::new(
            crate::internal_core::FileId::from_raw(1),
            10,
            16,
            3,
            5,
            3,
            9,
        );
        let second = Span::new(
            crate::internal_core::FileId::from_raw(99),
            10,
            16,
            3,
            5,
            3,
            9,
        );
        let left = StableSymbolKey::new(
            Language::TypeScript,
            Some("module:ui".to_string()),
            None,
            Some("src/button.ts".to_string()),
            Vec::new(),
            SymbolNamespace::Value,
            SymbolKind::Function,
            "render".to_string(),
            Some(first),
        );
        let right = StableSymbolKey::new(
            Language::TypeScript,
            Some("module:ui".to_string()),
            None,
            Some("src/button.ts".to_string()),
            Vec::new(),
            SymbolNamespace::Value,
            SymbolKind::Function,
            "render".to_string(),
            Some(second),
        );

        assert_eq!(symbol_id_from_key(&left), symbol_id_from_key(&right));
    }

    #[test]
    fn stable_keys_are_debug_safe_and_length_prefixed() {
        let key = button_key();
        let encoded = key.stable_key();

        assert!(encoded.contains("13:src/button.ts"));
        assert!(!encoded.contains("function Button()"));
    }

    #[test]
    fn stable_ids_change_when_part_boundaries_change() {
        let left = StableSymbolKey::new(
            Language::TypeScript,
            Some("ab".to_string()),
            Some("c".to_string()),
            Some("src/button.ts".to_string()),
            Vec::new(),
            SymbolNamespace::Value,
            SymbolKind::Function,
            "render".to_string(),
            Some(span(10, 16)),
        );
        let right = StableSymbolKey::new(
            Language::TypeScript,
            Some("a".to_string()),
            Some("bc".to_string()),
            Some("src/button.ts".to_string()),
            Vec::new(),
            SymbolNamespace::Value,
            SymbolKind::Function,
            "render".to_string(),
            Some(span(10, 16)),
        );

        assert_ne!(symbol_id_from_key(&left), symbol_id_from_key(&right));
    }

    #[test]
    fn stable_ids_use_core_newtypes() {
        let symbol = symbol_id_from_key(&button_key());
        let definition = definition_id_from_key(&StableDefinitionKey::new(
            button_key(),
            "src/button.ts",
            span(10, 16),
        ));
        let reference = reference_id_from_key(&StableReferenceKey::unresolved(
            Language::TypeScript,
            "src/app.ts",
            "missing",
            span(30, 36),
        ));

        let _: SymbolId = symbol;
        let _: DefinitionId = definition;
        let _: ReferenceId = reference;
    }
}
