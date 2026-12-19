//! Expressions evaluated while resolving an assignment destination.
use oxc_ast::ast::Expression;
use oxc_ast_visit::Visit;

/// Both callable discovery and MIR need the same walk through member
/// bases, computed keys, destructuring defaults and loop bindings.
/// The enclosing collector handles recursion inside each expression.
pub(super) struct TargetExpressions<F>(pub(super) F);

impl<'a, F: FnMut(&'a Expression<'a>)> Visit<'a> for TargetExpressions<F> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        let expression = self.alloc(expression);
        (self.0)(expression);
    }
}
