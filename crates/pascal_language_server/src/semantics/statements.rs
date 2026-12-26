//! Walks the statements of routine bodies.

use super::{
    expressions::{OperandKind, type_of_variable},
    lookup::{Filter, Flow, Found, Rules},
    resolution::Access,
    resolver::Resolver,
    scope::Frame,
    types::{DeclarationRef, Primitive, Type},
};
use crate::syntax::{
    Name,
    ast::{
        AssignmentOperator, DeclarationId, DeclarationKind, ExpressionId, ForVariable, StatementId,
        StatementKind, VariableKind,
    },
    token::{TokenIndex, TokenSpan},
};

impl<'s> Resolver<'s, '_> {
    /// The local declarations and the statements of a routine whose scope has been opened.
    pub fn resolve_body(&mut self, reference: DeclarationRef) {
        let semantics = self.semantics;
        let Some(body) = semantics
            .routine(reference)
            .and_then(|routine| routine.body.as_ref())
        else {
            return;
        };
        for declaration in &body.declarations {
            self.resolve_declaration(*declaration);
        }
        self.resolve_statement(body.block);
    }

    pub fn resolve_statement(&mut self, id: StatementId) {
        let tree = self.tree;
        let Some(statement) = tree.statements.get(id) else {
            return;
        };
        if self.depth > 1000 {
            return;
        }
        self.depth += 1;
        let span = statement.span;
        self.scope.position = span.start;
        self.probe_scope(span);
        match &statement.kind {
            StatementKind::Empty | StatementKind::Assembler | StatementKind::Error => {}
            StatementKind::Expression(expression) => {
                self.value(*expression, None);
            }
            StatementKind::Assignment {
                operator,
                target,
                value,
            } => self.resolve_assignment(*operator, *target, *value),
            StatementKind::Compound(statements) => {
                self.nested(|this| {
                    this.scope.frames.push(Frame::Block(Vec::new()));
                    for (index, statement) in statements.iter().enumerate() {
                        if index % 64 == 63 && this.semantics.check_cancelled() {
                            return;
                        }
                        this.resolve_statement(*statement);
                        this.probe_behind(*statement, span);
                    }
                });
            }
            StatementKind::If { .. } => self.resolve_if(id),
            StatementKind::Case {
                selector,
                arms,
                else_branch,
            } => {
                let ty = self.value(*selector, None);
                for arm in arms {
                    for label in &arm.labels {
                        self.value(*label, Some(&ty));
                    }
                    self.resolve_statement(arm.body);
                }
                if let Some(statement) = else_branch {
                    self.resolve_statement(*statement);
                }
            }
            StatementKind::While { condition, body } => {
                self.value(*condition, None);
                self.resolve_statement(*body);
            }
            StatementKind::Repeat { body, condition } => {
                // The variables declared inside are still visible behind `until`.
                self.nested(|this| {
                    this.scope.frames.push(Frame::Block(Vec::new()));
                    if let Some(StatementKind::Compound(statements)) =
                        tree.statements.get(*body).map(|body| &body.kind)
                    {
                        for statement in statements {
                            this.resolve_statement(*statement);
                        }
                    }
                    this.value(*condition, None);
                });
            }
            StatementKind::For {
                variable,
                from,
                to,
                body,
                ..
            } => self.nested(|this| {
                let mut declared = None;
                let ty = match variable {
                    ForVariable::Existing(variable) => this.designator(*variable, Access::Write),
                    ForVariable::Inline(id) => {
                        declared = Some(*id);
                        this.written_type(*id).unwrap_or_default()
                    }
                };
                let from = this.value(*from, Some(&ty));
                this.value(*to, Some(&ty));
                if let Some(id) = declared {
                    let ty = if ty.is_unknown() { from } else { ty };
                    this.declare(id, ty);
                }
                this.probe_body(*body);
                this.resolve_statement(*body);
            }),
            StatementKind::ForIn {
                variable,
                collection,
                body,
            } => self.nested(|this| {
                let element = this.resolve_collection(*collection);
                match variable {
                    ForVariable::Existing(variable) => {
                        this.designator(*variable, Access::Write);
                    }
                    ForVariable::Inline(id) => {
                        let ty = this.written_type(*id).unwrap_or(element);
                        this.declare(*id, ty);
                    }
                }
                this.probe_body(*body);
                this.resolve_statement(*body);
            }),
            StatementKind::With { subjects, body } => self.nested(|this| {
                for subject in subjects {
                    let ty = this.value(*subject, None);
                    this.scope.frames.push(Frame::With(ty));
                }
                this.probe_body(*body);
                this.resolve_statement(*body);
            }),
            StatementKind::TryFinally { body, finally } => {
                self.resolve_statement(*body);
                self.resolve_statement(*finally);
            }
            StatementKind::TryExcept {
                body,
                handlers,
                default_handler,
            } => {
                self.resolve_statement(*body);
                for handler in handlers {
                    self.nested(|this| {
                        this.scope.position = handler.span.start;
                        let ty = this.resolve_type(handler.exception_type);
                        if let Some(variable) = handler.variable {
                            this.declare(variable, ty);
                        }
                        this.probe_body(handler.body);
                        this.resolve_statement(handler.body);
                    });
                }
                if let Some(handler) = default_handler {
                    self.resolve_statement(*handler);
                }
            }
            StatementKind::Raise { exception, at } => {
                if let Some(exception) = exception {
                    self.value(*exception, None);
                }
                for address in at {
                    self.value(*address, None);
                }
            }
            StatementKind::Goto { label } => self.resolve_label(*label),
            StatementKind::Labeled { label, statement } => {
                self.resolve_label(*label);
                self.resolve_statement(*statement);
            }
            StatementKind::InlineDeclaration(declarations) => {
                for declaration in declarations {
                    self.resolve_inline_declaration(*declaration);
                }
            }
        }
        self.depth -= 1;
    }

    /// The variables declared by a statement are visible behind it.
    fn probe_behind(&mut self, statement: StatementId, block: TokenSpan) {
        if let Some(probe) = &self.probe
            && let Some(statement) = self.tree.statements.get(statement)
            && matches!(statement.kind, StatementKind::InlineDeclaration(_))
            && statement.span.end <= probe.token
        {
            self.probe_scope(block);
        }
    }

    /// The body of `with X do` can still be missing.
    fn probe_body(&mut self, body: StatementId) {
        if let Some(body) = self.tree.statements.get(body) {
            self.probe_open_scope(body.span);
        }
    }

    /// `else if` chains nest without limit.
    fn resolve_if(&mut self, id: StatementId) {
        let tree = self.tree;
        let mut current = Some(id);
        while let Some(id) = current {
            let Some(statement) = tree.statements.get(id) else {
                return;
            };
            let StatementKind::If {
                condition,
                then_branch,
                else_branch,
            } = &statement.kind
            else {
                self.resolve_statement(id);
                return;
            };
            self.scope.position = statement.span.start;
            self.value(*condition, None);
            self.resolve_statement(*then_branch);
            current = *else_branch;
        }
    }

    fn resolve_assignment(
        &mut self,
        operator: AssignmentOperator,
        target: ExpressionId,
        value: ExpressionId,
    ) {
        let access = if operator == AssignmentOperator::Assign {
            Access::Write
        } else {
            Access::ReadWrite
        };
        let operand = self.expression(target, access, None);
        let ty = match operand.kind {
            // Assigning to a function without being inside of it is an error, but still names it.
            OperandKind::Routine(_) => self.designator(target, access),
            _ => self.finish_operand(target, operand, None),
        };
        self.value(value, Some(&ty));
    }

    /// `var X: Integer := 1;` as a statement.
    fn resolve_inline_declaration(&mut self, id: DeclarationId) {
        let Some(declaration) = self.tree.declarations.get(id) else {
            return;
        };
        let written = self.written_type(id);
        let value = match &declaration.kind {
            DeclarationKind::Variable(variable) => variable.value,
            DeclarationKind::Constant(constant) => constant.value,
            _ => None,
        };
        let inferred = value.map(|value| self.value(value, written.as_ref()));
        let ty = written
            .or(inferred.map(|ty| type_of_variable(&ty)))
            .unwrap_or_default();
        self.declare(id, ty);
    }

    /// The type an inline variable has been declared with.
    fn written_type(&mut self, id: DeclarationId) -> Option<Type> {
        let ty = match &self.tree.declarations.get(id)?.kind {
            DeclarationKind::Variable(variable)
                if variable.kind != VariableKind::ExceptionVariable =>
            {
                variable.ty?
            }
            DeclarationKind::Constant(constant) => constant.ty?,
            _ => return None,
        };
        Some(self.resolve_type(ty))
    }

    /// Makes a variable declared by a statement visible from here to the end of the block.
    fn declare(&mut self, id: DeclarationId, ty: Type) {
        let Some(declaration) = self.tree.declarations.get(id) else {
            return;
        };
        let reference = self.reference(id);
        for attribute in &declaration.attributes {
            self.resolve_attribute(*attribute);
        }
        self.record_declaration(declaration.name_token, reference, Access::Declaration);
        self.semantics.remember_type(reference, &ty);
        self.local_types.insert(id, ty);
        let entry = (declaration.name, id);
        match self.scope.frames.last_mut() {
            Some(Frame::Block(names)) => names.push(entry),
            _ => self.scope.frames.push(Frame::Block(vec![entry])),
        }
    }

    fn resolve_label(&mut self, token: TokenIndex) {
        let mut name = self.token_name(token);
        if name.is_empty() {
            name = Name::new(self.tree.token_text(token));
        }
        let mut result = None;
        let _ = self.semantics.visit_scope(
            &self.scope,
            name,
            Filter::Any,
            Rules::Strict,
            &mut |found| {
                if let Found::Group(group) = found {
                    result = group.items.iter().copied().find(|item| {
                        self.semantics
                            .declaration(*item)
                            .is_some_and(|found| matches!(found.kind, DeclarationKind::Label))
                    });
                }
                if result.is_some() {
                    Flow::Break(())
                } else {
                    Flow::Continue(())
                }
            },
        );
        match result {
            Some(label) => self.record_declaration(token, label, Access::Name),
            None => self.record_unresolved(token, true),
        }
    }

    /// The type of the elements of what stands behind `for X in`.
    fn resolve_collection(&mut self, collection: ExpressionId) -> Type {
        let operand = self.expression(collection, Access::Read, None);
        let is_type = matches!(operand.kind, OperandKind::Type);
        let ty = self.finish_operand(collection, operand, None);
        self.element_type(&ty, is_type)
    }

    fn element_type(&self, ty: &Type, is_type: bool) -> Type {
        if ty.is_unknown() {
            return Type::Unknown;
        }
        let semantics = self.semantics;
        if is_type {
            return match semantics.base_type(ty) {
                Type::Set(element) => (*element).clone(),
                _ => ty.clone(),
            };
        }
        if let Some(enumerator) = self.enumerator(ty) {
            return self.current_type(&enumerator);
        }
        match semantics.base_type(ty) {
            Type::Set(element) => (*element).clone(),
            Type::Array(array) if array.indexes.len() > 1 => {
                Type::Array(std::sync::Arc::new(super::types::ArrayType {
                    indexes: array.indexes.iter().skip(1).cloned().collect(),
                    element: array.element.clone(),
                }))
            }
            Type::Array(array) => array.element.clone(),
            Type::ArrayOfConst => semantics.system_type(self.scope.unit, "tvarrec"),
            Type::Primitive(primitive) if primitive.is_string() => {
                Type::Primitive(super::expressions::character_of(primitive))
            }
            Type::Primitive(primitive) if primitive.is_variant() => {
                Type::Primitive(Primitive::Variant)
            }
            Type::Pointer(element) => {
                let is_text = matches!(semantics.base_type(&element),
                    Type::Primitive(primitive) if primitive.is_character());
                if is_text {
                    (*element).clone()
                } else {
                    Type::Unknown
                }
            }
            _ => Type::Unknown,
        }
    }

    /// The result of `operator Enumerator(...)` or of the method `GetEnumerator`.
    fn enumerator(&self, ty: &Type) -> Option<Type> {
        self.method_result(ty, "GetEnumerator")
            .map(|(result, _)| result)
            .or_else(|| self.overloaded_operator(&["enumerator"], &[ty]))
    }

    /// The type of `Current`, or of what is marked with `enumerator Current`.
    fn current_type(&self, enumerator: &Type) -> Type {
        let semantics = self.semantics;
        let mut result = None;
        let mut marked = None;
        let _ = semantics.visit_levels(enumerator, Some(&self.scope), &mut |level| {
            let Some(info) = level.structure() else {
                return Flow::Continue(());
            };
            for (name, id) in info.names.iter() {
                let member = DeclarationRef::new(level.owner.unit, id);
                let Some(DeclarationKind::Property(property)) =
                    semantics.declaration(member).map(|member| &member.kind)
                else {
                    continue;
                };
                let is_marked = property
                    .directives
                    .iter()
                    .any(|directive| directive.name == "enumerator");
                if is_marked && marked.is_none() || name == "current" && result.is_none() {
                    let ty = semantics
                        .declared_type(member)
                        .substitute(&level.environment);
                    if is_marked {
                        marked = Some(ty);
                    } else {
                        result = Some(ty);
                    }
                }
            }
            if result.is_some() {
                Flow::Break(())
            } else {
                Flow::Continue(())
            }
        });
        marked.or(result).unwrap_or_default()
    }
}
