//! The types a file writes for parameters, results and variables, as far as they name
//! an object of a library.

use oxc_ast::AstKind;
use oxc_ast::ast::{TSSignature, TSType, TSTypeAnnotation, TSTypeName};

use super::{FlowVar, Lowerer};
use crate::ts::constraints::platform;

/// The names of its own a file can put between a value and the type of a library.
const DEPTH: u8 = 6;

impl Lowerer<'_> {
    /// Notes the type written for a value: a library's own, or a type of the file with
    /// such a property.
    pub(super) fn typed(&mut self, value: FlowVar, written: Option<&TSTypeAnnotation<'_>>) {
        let mut found = Vec::new();
        if let Some(written) = written {
            self.library_types(&written.type_annotation, None, DEPTH, &mut found);
        }
        let found = found.into_iter();
        let typed = found.map(|(property, name)| (value, property, name));
        self.flows.typed.extend(typed);
    }

    fn library_types(
        &self,
        ty: &TSType<'_>,
        property: Option<&str>,
        depth: u8,
        found: &mut Vec<(Option<Box<str>>, Box<str>)>,
    ) {
        let Some(depth) = depth.checked_sub(1) else {
            return;
        };
        match ty {
            TSType::TSParenthesizedType(it) => {
                self.library_types(&it.type_annotation, property, depth, found);
            }
            // A value of one of several types can be another object.
            TSType::TSUnionType(it) => {
                let mut some = it.types.iter().filter(|ty| {
                    !matches!(ty, TSType::TSNullKeyword(_) | TSType::TSUndefinedKeyword(_))
                });
                if let (Some(only), None) = (some.next(), some.next()) {
                    self.library_types(only, property, depth, found);
                }
            }
            TSType::TSIntersectionType(it) => {
                for ty in &it.types {
                    self.library_types(ty, property, depth, found);
                }
            }
            TSType::TSTypeLiteral(it) if property.is_none() => {
                self.property_types(&it.members, depth, found);
            }
            TSType::TSTypeReference(it) => {
                let TSTypeName::IdentifierReference(name) = &it.type_name else {
                    return;
                };
                let Some(symbol) = crate::ts::reference_symbol(self.scoping, self.nodes, name)
                else {
                    return;
                };
                let declaration = self.scoping.symbol_declaration(symbol);
                match self.nodes.kind(declaration) {
                    AstKind::ImportSpecifier(it) => {
                        let AstKind::ImportDeclaration(import) =
                            self.nodes.parent_kind(declaration)
                        else {
                            return;
                        };
                        let name = format!("{}#{}", import.source.value, it.imported.name());
                        if platform::object_of_type(&name).is_some() {
                            found.push((property.map(Into::into), name.into()));
                        }
                    }
                    AstKind::TSTypeAliasDeclaration(it) => {
                        self.library_types(&it.type_annotation, property, depth, found);
                    }
                    AstKind::TSInterfaceDeclaration(it) if property.is_none() => {
                        self.property_types(&it.body.body, depth, found);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn property_types(
        &self,
        members: &[TSSignature<'_>],
        depth: u8,
        found: &mut Vec<(Option<Box<str>>, Box<str>)>,
    ) {
        for member in members {
            if let TSSignature::TSPropertySignature(it) = member
                && !it.computed
                && let Some(name) = it.key.static_name()
                && let Some(written) = &it.type_annotation
            {
                self.library_types(&written.type_annotation, Some(&name), depth, found);
            }
        }
    }
}
