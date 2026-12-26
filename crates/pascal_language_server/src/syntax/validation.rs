//! Checks what consumers of a syntax tree rely on, for tests and the `fuzz` development tool.

use super::{
    ast::{
        ArenaId, Argument, Body, Declaration, DeclarationId, DeclarationKind, Expression,
        ExpressionId, ExpressionKind, ForVariable, NameSegment, ParsedUnit, ProcedureDirective,
        QualifiedName, Section, Statement, StatementId, StatementKind, StructureType, TypeId,
        TypeKind, TypeNode, UsesClause,
    },
    name::{Name, names},
    token::{TokenIndex, TokenKind, TokenSpan},
};

/// The outcome of [`validate`].
#[derive(Debug, Default)]
pub struct Validation {
    /// Violations of the promises made in [`super::ast`]. There are none for any input.
    pub problems: Vec<String>,
    /// Nodes which can not be reached from the sections of the unit. Their content is invisible to
    /// everything that walks the tree, so correct code has none.
    pub unreachable_declarations: Vec<DeclarationId>,
    pub unreachable_types: Vec<TypeId>,
    pub unreachable_expressions: Vec<ExpressionId>,
    pub unreachable_statements: Vec<StatementId>,
    /// Identifiers which no node of the tree refers to. In correct code these are the words with a
    /// special meaning, such as `read` and `generic`.
    pub unmentioned_identifiers: Vec<TokenIndex>,
}

pub fn validate(unit: &ParsedUnit) -> Validation {
    let mut validator = Validator {
        unit,
        problems: Vec::new(),
        declarations: vec![false; unit.declarations.len()],
        types: vec![false; unit.types.len()],
        expressions: vec![false; unit.expressions.len()],
        statements: vec![false; unit.statements.len()],
        mentioned: vec![false; unit.tokens.len()],
        parent: None,
    };
    validator.unit();
    Validation {
        problems: validator.problems,
        unreachable_declarations: missing(&validator.declarations),
        unreachable_types: missing(&validator.types),
        unreachable_expressions: missing(&validator.expressions),
        unreachable_statements: missing(&validator.statements),
        unmentioned_identifiers: unit
            .tokens
            .iter()
            .zip(&validator.mentioned)
            .enumerate()
            .filter(|(_, (token, is_mentioned))| {
                token.kind == TokenKind::Identifier && !**is_mentioned
            })
            .map(|(index, _)| TokenIndex(index as u32))
            .collect(),
    }
}

fn missing<Id: ArenaId>(visited: &[bool]) -> Vec<Id> {
    visited
        .iter()
        .enumerate()
        .filter(|(_, is_visited)| !**is_visited)
        .map(|(index, _)| Id::from_index(index))
        .collect()
}

const MAX_PROBLEMS: usize = 20;

struct Validator<'a> {
    unit: &'a ParsedUnit,
    problems: Vec<String>,
    declarations: Vec<bool>,
    types: Vec<bool>,
    expressions: Vec<bool>,
    statements: Vec<bool>,
    /// Tokens that a node refers to by name.
    mentioned: Vec<bool>,
    /// The declaration around the current node.
    parent: Option<DeclarationId>,
}

impl<'a> Validator<'a> {
    fn problem(&mut self, message: impl FnOnce() -> String) {
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(message());
        }
    }

    /// Describes a place in the source for a message.
    fn place(&self, span: TokenSpan) -> String {
        let start = self.unit.token(span.start);
        let file = start.and_then(|token| self.unit.files.get(token.file.0 as usize));
        let (Some(token), Some(file)) = (start, file) else {
            return format!("{span:?}");
        };
        let line = file
            .text
            .as_bytes()
            .iter()
            .take(token.start as usize)
            .filter(|byte| **byte == b'\n')
            .count()
            + 1;
        format!(
            "{}..{} ({}:{line})",
            span.start.0,
            span.end.0,
            file.path.display()
        )
    }

    fn unit(&mut self) {
        let unit = self.unit;
        self.token_stream();
        let whole = TokenSpan::new(
            TokenIndex(0),
            TokenIndex(unit.tokens.len().saturating_sub(1) as u32),
        );
        if let Some(name) = &unit.name {
            self.qualified_name(name, whole);
        }
        self.directives(&unit.hints, whole);
        for section in unit.interface.iter().chain(&unit.implementation) {
            self.section(section, whole);
        }
        if let (Some(interface), Some(implementation)) = (&unit.interface, &unit.implementation)
            && interface.span.end > implementation.span.start
        {
            self.problem(|| "the sections overlap".into());
        }
        for statement in unit.initialization.iter().chain(&unit.finalization) {
            self.statement(*statement, whole);
        }
    }

    fn token_stream(&mut self) {
        let unit = self.unit;
        if unit.tokens.last().map(|token| token.kind) != Some(TokenKind::EndOfFile) {
            self.problem(|| "the token stream has no end".into());
        }
        let is_in_file = |range: super::token::FileRange| {
            range.start <= range.end
                && unit.files.get(range.file.0 as usize).is_some_and(|file| {
                    file.text
                        .get(range.start as usize..range.end as usize)
                        .is_some()
                })
        };
        for (index, token) in unit.tokens.iter().enumerate() {
            if !is_in_file(token.range()) {
                self.problem(|| format!("token {index} has the range {:?}", token.range()));
            }
        }
        // Tokens of the same file have ascending positions, also around an include file.
        let mut positions = vec![0; unit.files.len()];
        for (index, token) in unit.tokens.iter().enumerate() {
            if let Some(position) = positions.get_mut(token.file.0 as usize) {
                if token.start < *position && !token.from_macro {
                    self.problem(|| format!("token {index} overlaps the one in front of it"));
                }
                *position = if token.from_macro {
                    token.start
                } else {
                    token.end
                };
            }
        }
        for comment in &unit.comments {
            if !is_in_file(comment.range) || comment.next_token.0 as usize >= unit.tokens.len() {
                self.problem(|| format!("invalid comment {comment:?}"));
            }
        }
        if !unit
            .comments
            .is_sorted_by_key(|comment| comment.next_token.0)
        {
            self.problem(|| "the comments are not in source order".into());
        }
        for directive in &unit.directives {
            if !is_in_file(directive.range) || !is_in_file(directive.argument) {
                self.problem(|| format!("invalid directive {directive:?}"));
            }
        }
        for range in &unit.inactive_ranges {
            if !is_in_file(*range) {
                self.problem(|| format!("invalid inactive range {range:?}"));
            }
        }
        for error in &unit.errors {
            if !is_in_file(error.range) {
                self.problem(|| format!("invalid error {error:?}"));
            }
        }
        if !unit
            .switch_changes
            .is_sorted_by_key(|change| change.token.0)
            || unit
                .switch_changes
                .first()
                .is_none_or(|change| change.token.0 != 0)
        {
            self.problem(|| "the switch changes do not cover the unit in source order".into());
        }
    }

    fn inside(&mut self, node: &str, span: TokenSpan, outer: TokenSpan) {
        if span.start > span.end || span.start < outer.start || span.end > outer.end {
            let (span, outer) = (self.place(span), self.place(outer));
            self.problem(|| format!("{node} {span} is not inside of {outer}"));
        }
    }

    fn mention(&mut self, token: TokenIndex) {
        match self.mentioned.get_mut(token.0 as usize) {
            Some(is_mentioned) => *is_mentioned = true,
            None => self.problem(|| format!("{token:?} does not exist")),
        }
    }

    /// The name of a node, which is empty when it is missing in the source.
    fn name(&mut self, name: Name, token: TokenIndex, span: TokenSpan) {
        if name.is_empty() {
            if token.0 as usize >= self.unit.tokens.len() {
                self.problem(|| format!("{token:?} does not exist"));
            }
            return;
        }
        self.mention(token);
        if !span.contains(token) {
            let place = self.place(span);
            self.problem(|| format!("the name {name} is outside of its node {place}"));
        }
        let spelling = self
            .unit
            .token(token)
            .map_or(Name::EMPTY, |token| token.name);
        // `return` of Mac Pascal is an `exit`.
        if !spelling.is_empty() && spelling != name && name != names::EXIT {
            let place = self.place(span);
            self.problem(|| format!("the name {name} differs from the token at {place}"));
        }
    }

    fn qualified_name(&mut self, name: &QualifiedName, outer: TokenSpan) {
        if name.parts.is_empty() {
            self.problem(|| "a qualified name is empty".into());
        }
        for part in &name.parts {
            self.mention(*part);
            if !outer.contains(*part) {
                self.problem(|| "a part of a qualified name is outside of its node".into());
            }
        }
    }

    fn section(&mut self, section: &'a Section, outer: TokenSpan) {
        let span = section.span;
        self.inside("section", span, outer);
        for clause in &section.uses {
            self.uses_clause(clause, span);
        }
        self.parent = None;
        self.declaration_list(&section.declarations, span);
        for expression in section.exports.iter().chain(&section.export_arguments) {
            self.expression(*expression, span);
        }
    }

    fn uses_clause(&mut self, clause: &'a UsesClause, outer: TokenSpan) {
        self.inside("uses clause", clause.span, outer);
        for unit in &clause.units {
            self.inside("used unit", unit.span, clause.span);
            self.qualified_name(&unit.name, unit.span);
            if let Some(token) = unit.in_file
                && self.unit.token(token).map(|token| token.kind) != Some(TokenKind::String)
            {
                self.problem(|| "the file name of a used unit is no string".into());
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Declarations
    // -----------------------------------------------------------------------------------------

    fn declaration_list(&mut self, declarations: &[DeclarationId], outer: TokenSpan) {
        if !declarations.is_sorted() {
            self.problem(|| "declarations are not in source order".into());
        }
        let mut group = None;
        for id in declarations {
            let Some(declaration) = self.unit.declarations.get(*id) else {
                self.problem(|| format!("{id:?} does not exist"));
                continue;
            };
            // `a, b: Integer` declares two variables with the same type.
            let shares_type = group.is_some_and(|span: TokenSpan| {
                span.end == declaration.span.end && !span.is_empty()
            }) && matches!(
                declaration.kind,
                DeclarationKind::Variable(_)
                    | DeclarationKind::Parameter(_)
                    | DeclarationKind::TypeParameter(_)
            );
            if let Some(previous) = group
                && !shares_type
                && previous.end > declaration.span.start
            {
                let place = self.place(declaration.span);
                self.problem(|| format!("the declaration {place} overlaps the previous one"));
            }
            self.declaration(*id, declaration, outer, shares_type);
            group = Some(declaration.span);
        }
    }

    fn declaration(
        &mut self,
        id: DeclarationId,
        declaration: &'a Declaration,
        outer: TokenSpan,
        shares_type: bool,
    ) {
        if visit(&mut self.declarations, id) {
            self.problem(|| format!("{id:?} is used twice"));
            return;
        }
        let span = declaration.span;
        self.inside("declaration", span, outer);
        if declaration.name.is_empty() {
            self.mention(declaration.name_token);
        } else if matches!(&declaration.kind, DeclarationKind::Procedure(_)) {
            // The name of an operator is no identifier.
            self.name(declaration.name, declaration.name_token, span);
        } else if matches!(declaration.kind, DeclarationKind::Label) {
            self.mention(declaration.name_token);
        } else {
            self.name(declaration.name, declaration.name_token, span);
        }
        if declaration.parent != self.parent {
            let place = self.place(span);
            let (found, expected) = (declaration.parent, self.parent);
            self.problem(|| {
                format!("the declaration {place} has the parent {found:?} instead of {expected:?}")
            });
        }
        if shares_type {
            return;
        }

        self.directives(&declaration.hints, span);
        for attribute in &declaration.attributes {
            self.expression(*attribute, span);
        }
        let outer_parent = self.parent.replace(id);
        match &declaration.kind {
            DeclarationKind::Type(ty) => {
                self.declaration_list(&ty.type_parameters, span);
                self.optional_type(ty.definition, span);
            }
            DeclarationKind::TypeParameter(parameter) => {
                self.type_list(&parameter.constraints, span);
                self.optional_type(parameter.constant_type, span);
            }
            DeclarationKind::Constant(constant) => {
                self.optional_type(constant.ty, span);
                self.optional_expression(constant.value, span);
            }
            DeclarationKind::Variable(variable) => {
                self.optional_type(variable.ty, span);
                self.optional_expression(variable.value, span);
                self.optional_expression(variable.absolute, span);
                self.directives(&variable.directives, span);
            }
            DeclarationKind::Parameter(parameter) => {
                self.optional_type(parameter.ty, span);
                self.optional_expression(parameter.default, span);
            }
            DeclarationKind::EnumerationValue { value } => {
                self.optional_expression(*value, span);
            }
            DeclarationKind::Procedure(procedure) => {
                let header = TokenSpan::new(span.start, procedure.header_end);
                self.inside("procedure header", header, span);
                self.segments(&procedure.qualifier, header);
                self.declaration_list(&procedure.type_parameters, header);
                self.declaration_list(&procedure.parameters, header);
                match procedure.result_name {
                    Some(result) => self.declaration_list(&[result], header),
                    None => self.optional_type(procedure.result, header),
                }
                self.directives(&procedure.directives, header);
                if let Some(target) = procedure.resolution_target {
                    self.mention(target);
                }
                if let Some(body) = &procedure.body {
                    self.body(body, TokenSpan::new(procedure.header_end, span.end));
                }
            }
            DeclarationKind::Property(property) => {
                self.declaration_list(&property.parameters, span);
                self.optional_type(property.ty, span);
                for expression in [
                    property.index,
                    property.read,
                    property.write,
                    property.stored,
                    property.default,
                ] {
                    self.optional_expression(expression, span);
                }
                self.type_list(&property.implements, span);
                self.directives(&property.directives, span);
            }
            DeclarationKind::Label => {}
        }
        self.parent = outer_parent;
    }

    fn body(&mut self, body: &'a Body, outer: TokenSpan) {
        self.declaration_list(&body.declarations, outer);
        self.statement(body.block, outer);
        let last = body
            .declarations
            .last()
            .and_then(|id| self.unit.declarations.get(*id));
        if let (Some(last), Some(block)) = (last, self.unit.statements.get(body.block))
            && last.span.end > block.span.start
        {
            let place = self.place(block.span);
            self.problem(|| format!("the block {place} overlaps the local declarations"));
        }
    }

    fn directives(&mut self, directives: &'a [ProcedureDirective], outer: TokenSpan) {
        for directive in directives {
            self.inside("directive", directive.span, outer);
            self.mention(directive.span.start);
            for argument in &directive.arguments {
                self.expression(*argument, directive.span);
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Types
    // -----------------------------------------------------------------------------------------

    fn segments(&mut self, segments: &'a [NameSegment], outer: TokenSpan) {
        for segment in segments {
            self.name(segment.name, segment.token, outer);
            self.type_list(&segment.arguments, outer);
        }
    }

    fn optional_type(&mut self, id: Option<TypeId>, outer: TokenSpan) {
        if let Some(id) = id {
            self.type_node(id, outer);
        }
    }

    fn type_list(&mut self, types: &[TypeId], outer: TokenSpan) {
        for id in types {
            self.type_node(*id, outer);
        }
    }

    fn type_node(&mut self, id: TypeId, outer: TokenSpan) {
        let Some(TypeNode { span, kind }) = self.unit.types.get(id) else {
            self.problem(|| format!("{id:?} does not exist"));
            return;
        };
        if visit(&mut self.types, id) {
            self.problem(|| format!("{id:?} is used twice"));
            return;
        }
        let span = *span;
        self.inside("type", span, outer);
        match kind {
            TypeKind::Named(segments) => {
                if segments.is_empty() {
                    self.problem(|| format!("{id:?} has no name"));
                }
                // An unfinished `Foo.` refers to the token behind the type.
                self.segments(segments, span);
            }
            TypeKind::String { length } => self.optional_expression(*length, span),
            TypeKind::Subrange { low, high } => {
                self.expression(*low, span);
                self.expression(*high, span);
            }
            TypeKind::Enumeration { values, .. } => self.declaration_list(values, span),
            TypeKind::Set { element, .. } => self.type_node(*element, span),
            TypeKind::Array {
                indexes, element, ..
            } => {
                self.type_list(indexes, span);
                self.type_node(*element, span);
            }
            TypeKind::File { element } => self.optional_type(*element, span),
            TypeKind::Pointer { target } | TypeKind::ClassReference { target } => {
                self.type_node(*target, span);
            }
            TypeKind::Procedure(procedure) => {
                self.declaration_list(&procedure.parameters, span);
                self.optional_type(procedure.result, span);
                self.directives(&procedure.directives, span);
            }
            TypeKind::Structure(structure) => self.structure(structure, span),
            TypeKind::ConstantArgument(value) => self.expression(*value, span),
            TypeKind::ArrayOfConst | TypeKind::Error => {}
        }
    }

    fn structure(&mut self, structure: &'a StructureType, span: TokenSpan) {
        self.type_list(&structure.ancestors, span);
        self.optional_type(structure.helper_for, span);
        self.optional_expression(structure.guid, span);
        self.declaration_list(&structure.members, span);
        for selector in &structure.variant_selectors {
            // The type of a named selector belongs to its field.
            if !self.types.get(selector.index()).is_some_and(|seen| *seen) {
                self.type_node(*selector, span);
            }
        }
        for label in &structure.variant_labels {
            self.expression(*label, span);
        }
        self.directives(&structure.directives, span);
        if let Some(end) = structure.end_token
            && !span.contains(end)
        {
            self.problem(|| "the end of a structure is outside of it".into());
        }

        let mut position = span.start;
        for section in &structure.sections {
            self.inside("visibility section", section.span, span);
            if section.span.start < position {
                self.problem(|| "visibility sections overlap".into());
            }
            position = section.span.end;
        }
        for member in &structure.members {
            let Some(declaration) = self.unit.declarations.get(*member) else {
                continue;
            };
            let section = structure
                .sections
                .iter()
                .find(|section| section.span.contains(declaration.span.start));
            match section {
                Some(section) if section.visibility == declaration.visibility => {}
                _ => {
                    let place = self.place(declaration.span);
                    self.problem(|| format!("the member {place} is in no matching section"));
                }
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Statements
    // -----------------------------------------------------------------------------------------

    fn statement(&mut self, id: StatementId, outer: TokenSpan) {
        let mut id = id;
        let mut outer = outer;
        loop {
            let Some(Statement { span, kind }) = self.unit.statements.get(id) else {
                self.problem(|| format!("{id:?} does not exist"));
                return;
            };
            if visit(&mut self.statements, id) {
                self.problem(|| format!("{id:?} is used twice"));
                return;
            }
            let span = *span;
            self.inside("statement", span, outer);
            // Long chains of `else if` nest deeper than the stack allows.
            if let StatementKind::If {
                condition,
                then_branch,
                else_branch,
            } = kind
            {
                self.expression(*condition, span);
                self.statement(*then_branch, span);
                if let Some(else_branch) = else_branch {
                    id = *else_branch;
                    outer = span;
                    continue;
                }
                return;
            }
            self.statement_kind(kind, span);
            return;
        }
    }

    fn statement_kind(&mut self, kind: &'a StatementKind, span: TokenSpan) {
        match kind {
            StatementKind::Empty
            | StatementKind::If { .. }
            | StatementKind::Assembler
            | StatementKind::Error => {}
            StatementKind::Expression(expression) => self.expression(*expression, span),
            StatementKind::Assignment { target, value, .. } => {
                self.expression(*target, span);
                self.expression(*value, span);
            }
            StatementKind::Compound(statements) => {
                let mut position = span.start;
                for statement in statements {
                    if let Some(node) = self.unit.statements.get(*statement) {
                        if node.span.start < position {
                            let place = self.place(node.span);
                            self.problem(|| format!("the statement {place} is out of order"));
                        }
                        position = node.span.end;
                    }
                    self.statement(*statement, span);
                }
            }
            StatementKind::Case {
                selector,
                arms,
                else_branch,
            } => {
                self.expression(*selector, span);
                for arm in arms {
                    self.inside("case arm", arm.span, span);
                    for label in &arm.labels {
                        self.expression(*label, arm.span);
                    }
                    self.statement(arm.body, arm.span);
                }
                self.optional_statement(*else_branch, span);
            }
            StatementKind::While { condition, body }
            | StatementKind::Repeat { body, condition } => {
                self.expression(*condition, span);
                self.statement(*body, span);
            }
            StatementKind::For {
                variable,
                from,
                to,
                body,
                ..
            } => {
                self.for_variable(variable, span);
                self.expression(*from, span);
                self.expression(*to, span);
                self.statement(*body, span);
            }
            StatementKind::ForIn {
                variable,
                collection,
                body,
            } => {
                self.for_variable(variable, span);
                self.expression(*collection, span);
                self.statement(*body, span);
            }
            StatementKind::With { subjects, body } => {
                for subject in subjects {
                    self.expression(*subject, span);
                }
                self.statement(*body, span);
            }
            StatementKind::TryFinally { body, finally } => {
                self.statement(*body, span);
                self.statement(*finally, span);
            }
            StatementKind::TryExcept {
                body,
                handlers,
                default_handler,
            } => {
                self.statement(*body, span);
                for handler in handlers {
                    self.inside("exception handler", handler.span, span);
                    match handler.variable {
                        Some(variable) => self.declaration_list(&[variable], handler.span),
                        None => self.type_node(handler.exception_type, handler.span),
                    }
                    self.statement(handler.body, handler.span);
                }
                self.optional_statement(*default_handler, span);
            }
            StatementKind::Raise { exception, at } => {
                self.optional_expression(*exception, span);
                for expression in at {
                    self.expression(*expression, span);
                }
            }
            StatementKind::Goto { label } => self.mention(*label),
            StatementKind::Labeled { label, statement } => {
                self.mention(*label);
                self.statement(*statement, span);
            }
            StatementKind::InlineDeclaration(declarations) => {
                self.declaration_list(declarations, span);
            }
        }
    }

    fn optional_statement(&mut self, id: Option<StatementId>, outer: TokenSpan) {
        if let Some(id) = id {
            self.statement(id, outer);
        }
    }

    fn for_variable(&mut self, variable: &ForVariable, outer: TokenSpan) {
        match variable {
            ForVariable::Existing(expression) => self.expression(*expression, outer),
            ForVariable::Inline(declaration) => self.declaration_list(&[*declaration], outer),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Expressions
    // -----------------------------------------------------------------------------------------

    fn optional_expression(&mut self, id: Option<ExpressionId>, outer: TokenSpan) {
        if let Some(id) = id {
            self.expression(id, outer);
        }
    }

    fn expression(&mut self, id: ExpressionId, outer: TokenSpan) {
        let mut id = id;
        let mut outer = outer;
        loop {
            let Some(Expression { span, kind }) = self.unit.expressions.get(id) else {
                self.problem(|| format!("{id:?} does not exist"));
                return;
            };
            if visit(&mut self.expressions, id) {
                self.problem(|| format!("{id:?} is used twice"));
                return;
            }
            let span = *span;
            self.inside("expression", span, outer);
            // Long sums nest deeper than the stack allows.
            if let ExpressionKind::Binary { left, right, .. } = kind {
                self.expression(*right, span);
                id = *left;
                outer = span;
                continue;
            }
            self.expression_kind(kind, span);
            return;
        }
    }

    fn expression_kind(&mut self, kind: &'a ExpressionKind, span: TokenSpan) {
        match kind {
            ExpressionKind::Name(name) => {
                // `specialize Foo`
                let last = TokenIndex(span.end.0.saturating_sub(1));
                self.name(*name, last, span);
            }
            ExpressionKind::Binary { .. }
            | ExpressionKind::Integer
            | ExpressionKind::Float
            | ExpressionKind::String
            | ExpressionKind::Nil
            | ExpressionKind::Error => {}
            ExpressionKind::Unary { operand, .. } => self.expression(*operand, span),
            ExpressionKind::Parenthesized(expression) | ExpressionKind::Dereference(expression) => {
                self.expression(*expression, span);
            }
            ExpressionKind::Member {
                base,
                name,
                name_token,
            } => {
                self.expression(*base, span);
                self.name(*name, *name_token, span);
            }
            ExpressionKind::Index { base, arguments } => {
                self.expression(*base, span);
                self.expression_list(arguments, span);
            }
            ExpressionKind::Call { base, arguments } => {
                self.expression(*base, span);
                for Argument {
                    name,
                    value,
                    format,
                } in arguments
                {
                    if let Some(name) = name {
                        self.mention(*name);
                    }
                    self.expression(*value, span);
                    self.expression_list(format, span);
                }
            }
            ExpressionKind::Specialize { base, arguments } => {
                self.expression(*base, span);
                self.type_list(arguments, span);
            }
            ExpressionKind::Inherited { name } => {
                if let Some((name, token)) = name {
                    self.name(*name, *token, span);
                }
            }
            ExpressionKind::SetConstructor(elements) | ExpressionKind::ArrayConstant(elements) => {
                self.expression_list(elements, span);
            }
            ExpressionKind::RecordConstant(fields) => {
                for field in fields {
                    self.name(field.name, field.name_token, span);
                    self.expression(field.value, span);
                }
            }
            ExpressionKind::Range { low, high } => {
                self.expression(*low, span);
                self.expression(*high, span);
            }
            ExpressionKind::Conditional {
                condition,
                then_value,
                else_value,
            } => {
                for expression in [condition, then_value, else_value] {
                    self.expression(*expression, span);
                }
            }
            ExpressionKind::AnonymousProcedure(declaration) => {
                self.declaration_list(&[*declaration], span);
            }
            ExpressionKind::Type(ty) => self.type_node(*ty, span),
        }
    }

    fn expression_list(&mut self, expressions: &[ExpressionId], outer: TokenSpan) {
        for (index, id) in expressions.iter().enumerate() {
            let previous = index
                .checked_sub(1)
                .and_then(|index| expressions.get(index))
                .and_then(|id| self.unit.expressions.get(*id));
            if let (Some(previous), Some(expression)) = (previous, self.unit.expressions.get(*id))
                && previous.span.end > expression.span.start
            {
                let place = self.place(expression.span);
                self.problem(|| format!("the expression {place} is out of order"));
            }
            self.expression(*id, outer);
        }
    }
}

/// Marks a node and returns whether it had been seen before.
fn visit<Id: ArenaId>(visited: &mut [bool], id: Id) -> bool {
    visited
        .get_mut(id.index())
        .is_some_and(|is_visited| std::mem::replace(is_visited, true))
}
