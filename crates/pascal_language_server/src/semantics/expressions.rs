//! Types of expressions, and what the names in them stand for.

use smallvec::SmallVec;

use super::{
    Semantics,
    builtins::{Builtin, BuiltinKind, ResultRule},
    lookup::{Filter, Flow, Found, Group, Rules, UnitPath},
    overloads::{ArgumentInfo, ArgumentValue, Literal},
    queries::{Call, Receiver},
    resolution::{Access, Definition},
    resolver::Resolver,
    scope::{Frame, Scope},
    types::{ArrayType, DeclarationRef, Environment, Primitive, PrimitiveClass, Signature, Type},
};
use crate::{
    syntax::{
        Name,
        ast::{
            Argument, BinaryOperator, CompilerMode, DeclarationKind, ExpressionId, ExpressionKind,
            FieldValue, List, ModeSwitches, TypeId, UnaryOperator,
        },
        token::TokenIndex,
    },
    workspace::UnitKey,
};

/// What an expression stands for before it is used as a value.
pub(super) struct Operand {
    pub ty: Type,
    pub kind: OperandKind,
}

pub(super) enum OperandKind {
    Value,
    /// Something that can be assigned to.
    Variable,
    /// The name of a type, which is `ty`.
    Type,
    Unit(UnitPath, SmallVec<[TokenIndex; 2]>),
    /// A routine that has not been called yet.
    Routine(Box<Callable>),
    Builtin(&'static Builtin, TokenIndex),
    /// A property with parameters, in front of its `[`.
    IndexedProperty(DeclarationRef),
}

/// Routines with one name. Which one is meant depends on the arguments.
#[derive(Clone)]
pub(super) struct Callable {
    #[allow(dead_code)]
    pub name: Name,
    /// `None` when the name is not written, as for `inherited`.
    pub token: Option<TokenIndex>,
    /// Nearest first.
    pub groups: SmallVec<[Group; 1]>,
    /// The type or value in front of the dot, for the results of constructors.
    pub receiver: Option<Type>,
    pub type_arguments: SmallVec<[Type; 2]>,
    /// The routines were found with a plain name, so others in farther scopes may be meant.
    #[allow(dead_code)]
    pub is_plain_name: bool,
}

impl Operand {
    pub fn unknown() -> Self {
        Self::value(Type::Unknown)
    }

    pub fn value(ty: Type) -> Self {
        Self {
            ty,
            kind: OperandKind::Value,
        }
    }

    pub fn variable(ty: Type) -> Self {
        Self {
            ty,
            kind: OperandKind::Variable,
        }
    }

    pub fn of_type(ty: Type) -> Self {
        Self {
            ty,
            kind: OperandKind::Type,
        }
    }
}

/// How a name is used where it stands.
#[derive(Clone, Copy)]
struct Usage {
    access: Access,
    /// Arguments follow.
    is_called: bool,
    /// The number of generic arguments.
    arity: usize,
}

/// The type of a variable that is initialized with a value.
pub(super) fn type_of_variable(ty: &Type) -> Type {
    match ty {
        Type::Nil => Type::Primitive(Primitive::Pointer),
        Type::Nothing => Type::Unknown,
        _ => ty.clone(),
    }
}

/// Collects the routines a name can stand for, or the first other thing.
#[derive(Default)]
struct Candidates {
    groups: SmallVec<[Group; 1]>,
    other: Option<Found>,
}

impl Candidates {
    fn add(&mut self, semantics: &Semantics, found: Found, all_overloads: bool) -> Flow {
        let Found::Group(mut group) = found else {
            if self.groups.is_empty() {
                self.other = Some(found);
            }
            return Flow::Break(());
        };
        let is_routine = group
            .items
            .last()
            .is_some_and(|item| semantics.routine(*item).is_some());
        if !is_routine {
            if self.groups.is_empty() {
                self.other = Some(Found::Group(group));
            }
            return Flow::Break(());
        }
        // Methods and routines of units are not overloads of each other.
        if self
            .groups
            .last()
            .is_some_and(|last| last.receiver.is_some() != group.receiver.is_some())
        {
            return Flow::Break(());
        }
        group.items.retain(|item| {
            semantics.routine(*item).is_some_and(|routine| {
                // `procedure IFoo.Bar = Baz;` is not a method.
                routine.resolution_target.is_none()
            })
        });
        if group.items.is_empty() {
            return Flow::Continue(());
        }
        let continues = all_overloads
            || group.items.iter().any(|item| {
                semantics
                    .routine(*item)
                    .is_some_and(|routine| routine.has_directive("overload"))
            });
        self.groups.push(group);
        if continues {
            Flow::Continue(())
        } else {
            Flow::Break(())
        }
    }

    fn is_empty(&self) -> bool {
        self.groups.is_empty() && self.other.is_none()
    }
}

impl<'s, 'w> Resolver<'s, 'w> {
    fn switches(&self) -> ModeSwitches {
        self.tree.switches_at(self.scope.position).switches
    }

    /// The type of an expression used as a value. `expected` is the type of the place it goes to.
    pub fn value(&mut self, id: ExpressionId, expected: Option<&Type>) -> Type {
        self.value_hinted(id, expected, expected)
    }

    /// `hint` is what the value most likely is, for example the type of the other operand.
    fn value_hinted(
        &mut self,
        id: ExpressionId,
        expected: Option<&Type>,
        hint: Option<&Type>,
    ) -> Type {
        if self.probe.is_some()
            && let Some(expression) = self.tree.expressions.get(id)
        {
            self.probe_open_scope(expression.span);
            self.probe_expected(expression.span, hint.cloned());
        }
        let operand = self.expression(id, Access::Read, expected);
        self.finish_operand(id, operand, expected)
    }

    /// Resolves the names in an expression that is not used as a value, such as `read FFoo`.
    pub fn designator(&mut self, id: ExpressionId, access: Access) -> Type {
        let operand = self.expression(id, access, None);
        match operand.kind {
            OperandKind::Routine(callable) => {
                if let Some((routine, environment)) = self.first_candidate(&callable) {
                    self.record_callable(&callable, routine, access);
                    let signature = self.semantics.signature(routine);
                    return signature
                        .result
                        .as_ref()
                        .map_or(Type::Nothing, |result| result.substitute(&environment));
                }
                Type::Unknown
            }
            _ => self.finish_operand(id, operand, None),
        }
    }

    /// Calls a routine whose name stands alone, unless a routine is expected.
    pub fn finish_operand(
        &mut self,
        id: ExpressionId,
        operand: Operand,
        expected: Option<&Type>,
    ) -> Type {
        let is_type = matches!(operand.kind, OperandKind::Type);
        let ty = match operand.kind {
            OperandKind::Value | OperandKind::Variable | OperandKind::Type => operand.ty,
            OperandKind::IndexedProperty(_) => operand.ty,
            OperandKind::Unit(path, tokens) => {
                if let Some(Some(unit)) = path.unit {
                    for token in tokens {
                        self.record(token, Definition::Unit(unit), Access::Name);
                    }
                }
                Type::Unknown
            }
            OperandKind::Routine(callable) => {
                let target = expected.and_then(|expected| self.expected_routine(expected));
                match target {
                    Some(target) if self.can_be_value(&callable, &target) => {
                        self.routine_as_value(&callable, Some(&target))
                    }
                    _ => self.call_routine(&callable, Vec::new(), None),
                }
            }
            OperandKind::Builtin(builtin, token) => self.call_builtin(builtin, token, &[], None),
        };
        self.record_expression(id, &ty, is_type);
        ty
    }

    /// The signature when a routine, and not its result, goes to a place with this type.
    pub fn expected_routine(&self, expected: &Type) -> Option<std::sync::Arc<Signature>> {
        match self.semantics.resolve_alias(expected) {
            Type::Procedure(signature) => Some(signature),
            _ => None,
        }
    }

    pub fn expression(
        &mut self,
        id: ExpressionId,
        access: Access,
        expected: Option<&Type>,
    ) -> Operand {
        let usage = Usage {
            access,
            is_called: false,
            arity: 0,
        };
        self.expression_with(id, usage, expected)
    }

    fn expression_with(
        &mut self,
        id: ExpressionId,
        usage: Usage,
        expected: Option<&Type>,
    ) -> Operand {
        let tree = self.tree;
        let Some(expression) = tree.expressions.get(id) else {
            return Operand::unknown();
        };
        if self.depth > 1000 {
            return Operand::unknown();
        }
        self.depth += 1;
        let operand = match &expression.kind {
            ExpressionKind::Name(name) => {
                // `specialize Foo<T>` starts with another word.
                let token = self.name_token(*name, expression.span.start, expression.span.end);
                self.name(*name, token, usage)
            }
            ExpressionKind::Integer => Operand::value(self.integer_type(expression.span.start)),
            ExpressionKind::Float => Operand::value(Type::Primitive(Primitive::Double)),
            ExpressionKind::String => {
                Operand::value(self.string_literal_type(expression.span.start, expected))
            }
            ExpressionKind::Nil => Operand::value(Type::Nil),
            ExpressionKind::Binary { .. } => Operand::value(self.binary(id)),
            ExpressionKind::Unary { operator, operand } => {
                Operand::value(self.unary(*operator, *operand, expected))
            }
            ExpressionKind::Parenthesized(inner) => self.parenthesized(*inner, usage, expected),
            ExpressionKind::Member {
                base,
                name,
                name_token,
            } => self.member(*base, *name, *name_token, usage),
            ExpressionKind::Index { base, arguments } => self.index(*base, arguments),
            ExpressionKind::Call { base, arguments } => self.call(id, *base, arguments),
            ExpressionKind::Dereference(base) => self.dereference(*base),
            ExpressionKind::Specialize { base, arguments } => {
                self.specialize(*base, arguments, usage)
            }
            ExpressionKind::Inherited { name } => {
                self.inherited(*name, expression.span.start, usage)
            }
            ExpressionKind::SetConstructor(elements) => {
                Operand::value(self.set_constructor(elements, expected))
            }
            ExpressionKind::ArrayConstant(elements) => {
                Operand::value(self.array_constant(elements, expected))
            }
            ExpressionKind::RecordConstant(fields) => {
                Operand::value(self.record_constant(fields, expected))
            }
            ExpressionKind::Range { low, high } => {
                let low = self.value(*low, expected);
                let high = self.value(*high, expected);
                Operand::value(low.or_else(|| high))
            }
            ExpressionKind::Conditional {
                condition,
                then_value,
                else_value,
            } => {
                self.value(*condition, None);
                let then_type = self.value(*then_value, expected);
                let else_type = self.value(*else_value, expected);
                Operand::value(match then_type {
                    Type::Nil | Type::Unknown => else_type,
                    other => other,
                })
            }
            ExpressionKind::AnonymousProcedure(declaration) => {
                self.resolve_declaration(*declaration);
                let reference = self.reference(*declaration);
                Operand::value(Type::Procedure(self.semantics.signature(reference)))
            }
            ExpressionKind::Type(ty) => Operand::of_type(self.resolve_type(*ty)),
            ExpressionKind::Error => Operand::unknown(),
        };
        self.depth -= 1;
        if !matches!(
            operand.kind,
            OperandKind::Routine(_) | OperandKind::Unit(..) | OperandKind::Builtin(..)
        ) {
            let is_type = matches!(operand.kind, OperandKind::Type);
            self.record_expression(id, &operand.ty, is_type);
        }
        operand
    }

    fn name_token(&self, name: Name, start: TokenIndex, end: TokenIndex) -> TokenIndex {
        (start.0..end.0)
            .map(TokenIndex)
            .find(|token| self.token_name(*token) == name)
            .unwrap_or(start)
    }

    // -----------------------------------------------------------------------------------------
    // Names
    // -----------------------------------------------------------------------------------------

    fn name(&mut self, name: Name, token: TokenIndex, usage: Usage) -> Operand {
        if name == Name::of_keyword(crate::syntax::token::Keyword::String) {
            return Operand::of_type(Type::Primitive(self.default_string()));
        }
        if name == Name::of_keyword(crate::syntax::token::Keyword::File) {
            return Operand::of_type(Type::File(None));
        }
        self.scope.position = token;
        if !usage.is_called
            && let Some(operand) = self.own_function(name, token, usage.access)
        {
            return operand;
        }
        let semantics = self.semantics;
        let mut candidates = Candidates::default();
        for rules in [Rules::Strict, Rules::Lenient] {
            let mut generic = None;
            let _ = semantics.visit_scope(&self.scope, name, Filter::Any, rules, &mut |found| {
                // `TFoo` and `TFoo<T>` do not hide each other.
                if let Found::Group(group) = &found
                    && candidates.groups.is_empty()
                    && !self.has_arity(group, usage.arity)
                {
                    generic.get_or_insert(found);
                    return Flow::Continue(());
                }
                candidates.add(semantics, found, false)
            });
            if candidates.is_empty() {
                candidates.other = generic;
            }
            if !candidates.is_empty() {
                break;
            }
        }
        self.operand_from(candidates, name, token, None, true, usage)
    }

    /// Whether types in the group have the number of parameters. Other declarations do not matter.
    fn has_arity(&self, group: &Group, arity: usize) -> bool {
        let semantics = self.semantics;
        group.items.iter().any(|item| {
            !matches!(
                semantics.declaration(*item).map(|found| &found.kind),
                Some(DeclarationKind::Type(_))
            ) || semantics.type_parameters(*item).len() == arity
                || arity == 0
                    && self
                        .scope
                        .enclosing_types()
                        .any(|ty| ty.declaration() == Some(semantics.main_declaration(*item)))
        })
    }

    /// Inside of a function its name without arguments is a variable with the result. In Delphi
    /// only when something is assigned to it.
    fn own_function(&mut self, name: Name, token: TokenIndex, access: Access) -> Option<Operand> {
        let mode = self.tree.switches_at(self.scope.position).mode;
        let is_delphi = matches!(mode, CompilerMode::Delphi | CompilerMode::DelphiUnicode);
        if is_delphi && access != Access::Write {
            return None;
        }
        // A `with` statement comes before the names around the function, also after `begin`.
        if self
            .scope
            .frames
            .iter()
            .rev()
            .take_while(|frame| !matches!(frame, Frame::Routine(_)))
            .any(|frame| matches!(frame, Frame::With(_)))
        {
            return None;
        }
        let semantics = self.semantics;
        let routine = self.scope.routines().find(|routine| {
            routine.is_function
                && semantics
                    .declaration(routine.declaration)
                    .is_some_and(|declaration| declaration.name == name)
        })?;
        let declaration = routine.declaration;
        let is_hidden = self
            .scope
            .routines()
            .take_while(|routine| routine.declaration != declaration)
            .chain(
                self.scope
                    .routines()
                    .find(|routine| routine.declaration == declaration),
            )
            .any(|routine| {
                routine.names.iter().any(|(known, id)| {
                    *known == name && semantics.routine(self.reference(*id)).is_none()
                })
            });
        if is_hidden {
            return None;
        }
        self.record_declaration(token, declaration, access);
        let signature = semantics.signature(declaration);
        Some(Operand::variable(
            signature.result.clone().unwrap_or_default(),
        ))
    }

    fn operand_from(
        &mut self,
        candidates: Candidates,
        name: Name,
        token: TokenIndex,
        receiver: Option<&Type>,
        is_plain_name: bool,
        usage: Usage,
    ) -> Operand {
        if !candidates.groups.is_empty() {
            let receiver = receiver.cloned().or_else(|| {
                candidates
                    .groups
                    .first()
                    .and_then(|group| group.receiver.clone())
            });
            return Operand {
                ty: Type::Unknown,
                kind: OperandKind::Routine(Box::new(Callable {
                    name,
                    token: Some(token),
                    groups: candidates.groups,
                    receiver,
                    type_arguments: SmallVec::new(),
                    is_plain_name,
                })),
            };
        }
        match candidates.other {
            Some(Found::Group(group)) => {
                let declaration = self.pick(&group, usage.arity);
                let Some(declaration) = declaration else {
                    return Operand::unknown();
                };
                self.declared_operand(declaration, &group.environment, token, usage.access)
            }
            Some(Found::Result(routine)) => {
                let main = self.semantics.main_declaration(routine);
                self.record(token, Definition::Result(main), usage.access);
                let signature = self.semantics.signature(routine);
                Operand::variable(signature.result.clone().unwrap_or_default())
            }
            Some(Found::SelfInstance(ty)) => {
                let class = match &ty {
                    Type::ClassReference(class) => class.declaration(),
                    ty => ty.declaration(),
                };
                if let Some(class) = class {
                    self.record(token, Definition::SelfInstance(class), usage.access);
                }
                Operand::variable(ty)
            }
            Some(Found::Unit(path)) => Operand {
                ty: Type::Unknown,
                kind: OperandKind::Unit(path, SmallVec::from_iter([token])),
            },
            Some(Found::Builtin(builtin)) => self.builtin_operand(builtin, token),
            None => {
                if self.token_name(token) == "system" {
                    // Every unit uses it, but its source may not be installed.
                    self.record_missing_unit(token);
                } else {
                    self.record_unresolved(token, true);
                }
                Operand::unknown()
            }
        }
    }

    fn builtin_operand(&mut self, builtin: &'static Builtin, token: TokenIndex) -> Operand {
        match &builtin.kind {
            BuiltinKind::Routine { .. } => Operand {
                ty: Type::Unknown,
                kind: OperandKind::Builtin(builtin, token),
            },
            BuiltinKind::Constant { .. } => {
                self.record(token, Definition::Builtin(builtin), Access::Read);
                Operand::value(builtin.ty())
            }
            _ => {
                self.record(token, Definition::Builtin(builtin), Access::Name);
                Operand::of_type(self.builtin_type(builtin))
            }
        }
    }

    /// The last declaration counts, and of types the one with the right number of parameters.
    fn pick(&self, group: &Group, arity: usize) -> Option<DeclarationRef> {
        let semantics = self.semantics;
        group
            .items
            .iter()
            .rev()
            .find(|item| semantics.type_parameters(**item).len() == arity)
            .or(group.items.last())
            .map(|item| semantics.main_declaration(*item))
    }

    fn declared_operand(
        &mut self,
        declaration: DeclarationRef,
        environment: &Environment,
        token: TokenIndex,
        access: Access,
    ) -> Operand {
        let semantics = self.semantics;
        let Some(found) = semantics.declaration(declaration) else {
            return Operand::unknown();
        };
        match &found.kind {
            DeclarationKind::Type(_) => {
                self.record_declaration(token, declaration, Access::Name);
                Operand::of_type(semantics.instantiate(declaration, &[], environment))
            }
            DeclarationKind::TypeParameter(parameter) => {
                self.record_declaration(token, declaration, Access::Name);
                if let Some(ty) = parameter.constant_type {
                    let _: TypeId = ty;
                    return Operand::value(Type::Primitive(Primitive::Integer));
                }
                Operand::of_type(semantics.declared_type(declaration).substitute(environment))
            }
            DeclarationKind::Constant(_) | DeclarationKind::EnumerationValue { .. } => {
                self.record_declaration(token, declaration, access);
                Operand::value(self.type_of_name(declaration).substitute(environment))
            }
            DeclarationKind::Property(_) => {
                self.record_declaration(token, declaration, access);
                let ty = semantics.declared_type(declaration).substitute(environment);
                let (full, _) = semantics.full_property(declaration);
                let has_parameters = matches!(
                    semantics.declaration(full).map(|found| &found.kind),
                    Some(DeclarationKind::Property(property)) if !property.parameters.is_empty()
                );
                Operand {
                    ty,
                    kind: if has_parameters {
                        OperandKind::IndexedProperty(full)
                    } else {
                        OperandKind::Variable
                    },
                }
            }
            DeclarationKind::Variable(_) | DeclarationKind::Parameter(_) => {
                self.record_declaration(token, declaration, access);
                Operand::variable(self.type_of_name(declaration).substitute(environment))
            }
            DeclarationKind::Label => {
                self.record_declaration(token, declaration, access);
                Operand::unknown()
            }
            DeclarationKind::Procedure(_) => Operand::unknown(),
        }
    }

    pub fn type_of_name(&self, declaration: DeclarationRef) -> Type {
        if declaration.unit == self.scope.unit
            && let Some(ty) = self.local_types.get(&declaration.id)
        {
            return ty.clone();
        }
        self.semantics.declared_type(declaration)
    }

    // -----------------------------------------------------------------------------------------
    // Operators behind an operand
    // -----------------------------------------------------------------------------------------

    fn parenthesized(
        &mut self,
        inner: ExpressionId,
        usage: Usage,
        expected: Option<&Type>,
    ) -> Operand {
        // `(1)` as the value of an array with one element.
        if let Some(element) = expected.and_then(|expected| self.constant_element(expected)) {
            let is_constant = matches!(
                self.tree.expressions.get(inner).map(|inner| &inner.kind),
                Some(
                    ExpressionKind::Integer
                        | ExpressionKind::RecordConstant(_)
                        | ExpressionKind::ArrayConstant(_)
                )
            );
            if is_constant {
                self.value(inner, Some(&element));
                return Operand::value(expected.cloned().unwrap_or_default());
            }
        }
        let operand = self.expression_with(
            inner,
            Usage {
                is_called: false,
                ..usage
            },
            expected,
        );
        match operand.kind {
            OperandKind::Variable => operand,
            OperandKind::Type => operand,
            OperandKind::Routine(_)
                if expected.is_some_and(|expected| self.expected_routine(expected).is_some()) =>
            {
                operand
            }
            _ => Operand::value(self.finish_operand(inner, operand, None)),
        }
    }

    fn member(
        &mut self,
        base: ExpressionId,
        name: Name,
        token: TokenIndex,
        usage: Usage,
    ) -> Operand {
        let base_operand = self.expression(base, Access::Read, None);
        if let OperandKind::Unit(path, tokens) = base_operand.kind {
            return self.unit_member(path, tokens, name, token, usage);
        }
        let receiver = self.finish_operand(base, base_operand, None);
        self.scope.position = token;
        let is_type = self.probe.is_some()
            && self
                .output
                .as_ref()
                .and_then(|output| output.expressions.get(&base))
                .is_some_and(|info| info.is_type);
        self.probe_receiver(token, || {
            if is_type {
                Receiver::Type(receiver.clone())
            } else {
                Receiver::Value(receiver.clone())
            }
        });
        if name.is_empty() {
            return Operand::unknown();
        }
        self.member_of(&receiver, name, token, usage)
    }

    fn member_of(
        &mut self,
        receiver: &Type,
        name: Name,
        token: TokenIndex,
        usage: Usage,
    ) -> Operand {
        let semantics = self.semantics;
        if receiver.is_unknown() {
            self.record_unresolved(token, false);
            return Operand::unknown();
        }
        let mut candidates = Candidates::default();
        for rules in [Rules::Strict, Rules::Lenient] {
            let mut generic = None;
            let _ = semantics.visit_members(
                receiver,
                name,
                Filter::Any,
                rules,
                &self.scope,
                &mut |group| {
                    if candidates.groups.is_empty() && !self.has_arity(&group, usage.arity) {
                        generic.get_or_insert(Found::Group(group));
                        return Flow::Continue(());
                    }
                    candidates.add(semantics, Found::Group(group), false)
                },
            );
            if candidates.is_empty() {
                candidates.other = generic;
            }
            if !candidates.is_empty() {
                break;
            }
        }
        if candidates.is_empty() {
            let base = semantics.resolve_alias(receiver);
            match &base {
                // Late binding.
                Type::Primitive(primitive) if primitive.is_variant() => {
                    return Operand::variable(Type::Primitive(Primitive::Variant));
                }
                // `Callback.Invoke(...)`
                Type::Procedure(_) if name == "invoke" => {
                    return Operand::value(receiver.clone());
                }
                Type::Procedure(signature) if signature.result.is_some() => {
                    let result = signature.result.clone().unwrap_or_default();
                    return self.member_of(&result, name, token, usage);
                }
                Type::Array(array) if array.indexes.is_empty() && name == "create" => {
                    return Operand::of_type(receiver.clone());
                }
                _ => {}
            }
            let is_late_bound = semantics
                .structure_kind(&base)
                .is_some_and(|kind| kind == crate::syntax::ast::StructureKind::DispInterface);
            let is_certain = !is_late_bound && self.has_known_members(&base);
            self.record_unresolved(token, is_certain);
            return Operand::unknown();
        }
        self.operand_from(candidates, name, token, Some(receiver), false, usage)
    }

    fn unit_member(
        &mut self,
        path: UnitPath,
        mut tokens: SmallVec<[TokenIndex; 2]>,
        name: Name,
        token: TokenIndex,
        usage: Usage,
    ) -> Operand {
        self.scope.position = token;
        self.probe_receiver(token, || path.receiver());
        let mut parts = path.parts.clone();
        parts.push(name);
        if let Some(longer) = self.semantics.unit_path(&self.scope, &parts) {
            tokens.push(token);
            return Operand {
                ty: Type::Unknown,
                kind: OperandKind::Unit(longer, tokens),
            };
        }
        let Some(Some(unit)) = path.unit else {
            for token in tokens {
                self.record_missing_unit(token);
            }
            self.record_unresolved(token, false);
            return Operand::unknown();
        };
        for token in tokens {
            self.record(token, Definition::Unit(unit), Access::Name);
        }
        if name.is_empty() {
            return Operand::unknown();
        }
        let candidates = self.candidates_in_unit(unit, name, usage.arity);
        if candidates.is_empty() {
            // `System.Length`: what only the compiler knows belongs to the unit `System`.
            if self.semantics.is_system_unit(unit)
                && let Some(builtin) = super::builtin(name)
            {
                return self.builtin_operand(builtin, token);
            }
            self.record_unresolved(token, true);
            return Operand::unknown();
        }
        self.operand_from(candidates, name, token, None, false, usage)
    }

    fn candidates_in_unit(&self, unit: UnitKey, name: Name, arity: usize) -> Candidates {
        let semantics = self.semantics;
        let mut candidates = Candidates::default();
        let mut generic = None;
        let _ = self.visit_unit(unit, name, Filter::Any, &mut |found| {
            if let Found::Group(group) = &found
                && candidates.groups.is_empty()
                && !self.has_arity(group, arity)
            {
                generic.get_or_insert(found);
                return Flow::Continue(());
            }
            candidates.add(semantics, found, true)
        });
        if candidates.is_empty() {
            candidates.other = generic;
        }
        candidates
    }

    fn specialize(
        &mut self,
        base: ExpressionId,
        arguments: &List<TypeId>,
        usage: Usage,
    ) -> Operand {
        let position = self.scope.position;
        let types: SmallVec<[Type; 2]> = arguments
            .iter()
            .map(|argument| self.resolve_type_argument(*argument))
            .collect();
        self.scope.position = position;
        let operand = self.expression_with(
            base,
            Usage {
                access: usage.access,
                is_called: true,
                arity: arguments.len(),
            },
            None,
        );
        match operand.kind {
            OperandKind::Type => {
                let ty = match &operand.ty {
                    Type::Declared(declaration, environment) => {
                        self.semantics
                            .instantiate(*declaration, &types, environment)
                    }
                    other => other.clone(),
                };
                self.record_expression(base, &ty, true);
                Operand::of_type(ty)
            }
            OperandKind::Routine(mut callable) => {
                callable.type_arguments = types;
                Operand {
                    ty: Type::Unknown,
                    kind: OperandKind::Routine(callable),
                }
            }
            _ => operand,
        }
    }

    fn dereference(&mut self, base: ExpressionId) -> Operand {
        let ty = self.value(base, None);
        Operand::variable(match self.semantics.resolve_alias(&ty) {
            Type::Pointer(target) => (*target).clone(),
            Type::Primitive(Primitive::Pointer) => Type::Untyped,
            Type::File(Some(element)) => (*element).clone(),
            Type::Primitive(Primitive::Text) => Type::Primitive(Primitive::CharAsAnsi),
            // `^` behind procedural variables calls them in old dialects.
            other @ (Type::Procedure(_) | Type::Unknown) => other,
            _ => Type::Unknown,
        })
    }

    fn index(&mut self, base: ExpressionId, arguments: &[ExpressionId]) -> Operand {
        let operand = self.expression(base, Access::Read, None);
        let bracket = self
            .tree
            .expressions
            .get(base)
            .map(|base| base.span.end)
            .filter(|token| {
                self.tree
                    .token(*token)
                    .is_some_and(|token| token.kind == crate::syntax::token::TokenKind::LeftBracket)
            });
        let mut remaining = arguments.len();
        let property = match operand.kind {
            OperandKind::IndexedProperty(property) => Some(property),
            _ => None,
        };
        let ty = self.finish_operand(base, operand, None);
        let mut argument_types = SmallVec::<[Type; 2]>::new();
        let mut expected = property.map(|property| self.property_parameters(property));
        for (position, argument) in arguments.iter().enumerate() {
            let expected = expected
                .as_mut()
                .and_then(|parameters| parameters.get(position));
            argument_types.push(self.value(*argument, expected));
        }
        if let Some(property) = property {
            remaining = remaining.saturating_sub(self.property_parameters(property).len());
        }
        let skipped = arguments.len() - remaining;
        let types = argument_types.get(skipped..).unwrap_or_default();
        Operand::variable(self.indexed_type(&ty, types, bracket))
    }

    fn property_parameters(&self, property: DeclarationRef) -> Vec<Type> {
        match self
            .semantics
            .declaration(property)
            .map(|found| &found.kind)
        {
            Some(DeclarationKind::Property(found)) => found
                .parameters
                .iter()
                .map(|id| {
                    self.semantics
                        .declared_type(DeclarationRef::new(property.unit, *id))
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The type behind `[...]`. `bracket` is recorded as a reference to the default property.
    fn indexed_type(&mut self, ty: &Type, arguments: &[Type], bracket: Option<TokenIndex>) -> Type {
        let semantics = self.semantics;
        let mut current = ty.clone();
        let mut remaining = arguments;
        for _ in 0..32 {
            if remaining.is_empty() {
                return current;
            }
            let count = match semantics.base_type(&current) {
                Type::Array(array) => {
                    let dimensions = array.indexes.len().max(1);
                    if remaining.len() < dimensions {
                        let rest = array.indexes.iter().skip(remaining.len()).cloned();
                        return Type::Array(
                            ArrayType {
                                indexes: rest.collect(),
                                element: array.element.clone(),
                            }
                            .into(),
                        );
                    }
                    current = array.element.clone();
                    dimensions
                }
                Type::ArrayOfConst => {
                    current = semantics.system_type(self.scope.unit, "tvarrec");
                    1
                }
                Type::Pointer(target) => {
                    current = (*target).clone();
                    let is_array = matches!(semantics.base_type(&current), Type::Array(_));
                    if is_array && self.switches().contains(ModeSwitches::AUTO_DEREFERENCE) {
                        0
                    } else {
                        1
                    }
                }
                Type::Primitive(primitive) => match primitive.class() {
                    PrimitiveClass::String => {
                        current = Type::Primitive(character_of(primitive));
                        1
                    }
                    PrimitiveClass::Variant => return Type::Primitive(Primitive::Variant),
                    PrimitiveClass::Pointer => return Type::Untyped,
                    _ => return Type::Unknown,
                },
                _ => {
                    let Some((property, environment)) = self.default_property(&current, remaining)
                    else {
                        return Type::Unknown;
                    };
                    if let Some(bracket) = bracket {
                        self.record_declaration(bracket, property, Access::Read);
                    }
                    let (full, _) = semantics.full_property(property);
                    let count = self.property_parameters(full).len().max(1);
                    current = semantics.declared_type(property).substitute(&environment);
                    count
                }
            };
            remaining = remaining.get(count..).unwrap_or_default();
        }
        Type::Unknown
    }

    /// Delphi allows several default properties with different types of the index.
    fn default_property(
        &self,
        ty: &Type,
        arguments: &[Type],
    ) -> Option<(DeclarationRef, Environment)> {
        let semantics = self.semantics;
        let mut result: Option<(DeclarationRef, Environment)> = None;
        let _ = semantics.visit_levels(ty, Some(&self.scope), &mut |level| {
            let Some(info) = level.structure() else {
                return Flow::Continue(());
            };
            let properties = info
                .default_properties
                .iter()
                .rev()
                .map(|id| DeclarationRef::new(level.owner.unit, *id));
            let mut is_exact = false;
            for property in properties {
                let parameters = self.property_parameters(property);
                is_exact = arguments.first().zip(parameters.first()).is_none_or(
                    |(argument, parameter)| {
                        semantics
                            .conversion_level(argument, &parameter.substitute(&level.environment))
                            .is_some()
                    },
                );
                if result.is_none() || is_exact {
                    result = Some((property, level.environment.clone()));
                }
                if is_exact {
                    break;
                }
            }
            if is_exact {
                Flow::Break(())
            } else {
                Flow::Continue(())
            }
        });
        result
    }

    fn inherited(
        &mut self,
        name: Option<(Name, TokenIndex)>,
        keyword: TokenIndex,
        usage: Usage,
    ) -> Operand {
        let semantics = self.semantics;
        let Some(class) = self.scope.enclosing_types().next().cloned() else {
            if let Some((_, token)) = name {
                self.record_unresolved(token, false);
            }
            return Operand::unknown();
        };
        let method = self
            .scope
            .routines()
            .find(|routine| routine.instance.is_some())
            .map(|routine| semantics.main_declaration(routine.declaration));
        let (searched, token) = match name {
            Some(name) => name,
            None => {
                let method_name = method
                    .and_then(|method| semantics.declaration(method))
                    .map_or(Name::EMPTY, |method| method.name);
                (method_name, keyword)
            }
        };
        self.scope.position = token;
        let mut candidates = Candidates::default();
        for rules in [Rules::Strict, Rules::Lenient] {
            self.visit_inherited(&class, searched, rules, name.is_none(), &mut candidates);
            if !candidates.is_empty() {
                break;
            }
        }
        if name.is_none() {
            // `inherited;` calls the method with the parameters of this one, if there is one.
            let same = method.and_then(|method| {
                candidates.groups.iter().find_map(|group| {
                    group
                        .items
                        .iter()
                        .copied()
                        .find(|item| semantics.has_same_parameters(*item, method))
                        .map(|item| (item, group.environment.clone()))
                })
            });
            let first = same.or_else(|| {
                let group = candidates.groups.first()?;
                Some((*group.items.first()?, group.environment.clone()))
            });
            let Some((routine, environment)) = first else {
                return Operand::value(Type::Nothing);
            };
            self.record_declaration(token, routine, Access::Call);
            let signature = semantics.signature(routine);
            let ty = if signature.is_constructor {
                class
            } else {
                signature
                    .result
                    .as_ref()
                    .map_or(Type::Nothing, |result| result.substitute(&environment))
            };
            return Operand::value(ty);
        }
        if candidates.is_empty() {
            self.record_unresolved(token, true);
            return Operand::unknown();
        }
        self.operand_from(candidates, searched, token, Some(&class), false, usage)
    }

    fn visit_inherited(
        &self,
        class: &Type,
        name: Name,
        rules: Rules,
        all_overloads: bool,
        candidates: &mut Candidates,
    ) {
        let semantics = self.semantics;
        let helper = semantics
            .structure_info_of(class)
            .filter(|info| info.is_helper());
        let Some(helper) = helper else {
            let _ = semantics.visit_levels(class, Some(&self.scope), &mut |level| {
                if level.distance == 0 {
                    return Flow::Continue(());
                }
                semantics.visit_level(
                    &level,
                    class,
                    name,
                    Filter::Any,
                    rules,
                    &self.scope,
                    &mut |group| candidates.add(semantics, Found::Group(group), all_overloads),
                )
            });
            return;
        };
        // In a helper this means the extended type, and only then the ancestor of the helper.
        for ty in helper.helper_for.iter().chain(&helper.ancestors) {
            let _ = semantics.visit_levels(ty, None, &mut |level| {
                semantics.visit_level(
                    &level,
                    class,
                    name,
                    Filter::Any,
                    rules,
                    &self.scope,
                    &mut |group| candidates.add(semantics, Found::Group(group), all_overloads),
                )
            });
            if !candidates.is_empty() {
                return;
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Calls
    // -----------------------------------------------------------------------------------------

    /// The argument with the probed position, if that is between the parentheses.
    fn probed_argument(&self, arguments: &[Argument], end: TokenIndex) -> Option<usize> {
        let token = self.probe.as_ref()?.token;
        if token >= end {
            return None;
        }
        let spans = arguments
            .iter()
            .filter_map(|argument| self.tree.expressions.get(argument.value))
            .map(|value| value.span);
        let mut result = 0;
        let mut first = None;
        for (index, span) in spans.enumerate() {
            first.get_or_insert(span.start);
            if span.start <= token {
                result = index;
            }
        }
        (first.is_none_or(|first| first <= token)).then_some(result)
    }

    /// The parameters which the probed argument could be for.
    fn probe_overloads(&mut self, callable: &Callable, arguments: &[Argument], end: TokenIndex) {
        let Some(position) = self.probed_argument(arguments, end) else {
            return;
        };
        let candidates = self.signatures(callable);
        let types: Vec<Type> = candidates
            .iter()
            .filter_map(|candidate| candidate.parameters.get(position))
            .map(|parameter| parameter.ty.clone())
            .collect();
        self.probe_call(Call {
            name: callable.token,
            candidates,
            chosen: 0,
            builtin: None,
            argument: position,
        });
        if let Some(argument) = arguments
            .get(position)
            .and_then(|argument| self.tree.expressions.get(argument.value))
        {
            self.probe_open_scope(argument.span);
            self.probe_expected(argument.span, types);
        }
    }

    fn call(&mut self, id: ExpressionId, base: ExpressionId, arguments: &'s [Argument]) -> Operand {
        let end = self
            .tree
            .expressions
            .get(id)
            .map_or(TokenIndex(0), |call| call.span.end);
        let usage = Usage {
            access: Access::Read,
            is_called: true,
            arity: 0,
        };
        let operand = self.expression_with(base, usage, None);
        match operand.kind {
            OperandKind::Type => {
                let mut is_variable = false;
                for argument in arguments {
                    let info = self.argument(argument);
                    is_variable = info.value.is_variable;
                    self.finish_argument(info, Some(&operand.ty), Access::Read);
                }
                Operand {
                    ty: operand.ty,
                    kind: if is_variable {
                        OperandKind::Variable
                    } else {
                        OperandKind::Value
                    },
                }
            }
            OperandKind::Builtin(builtin, token) => {
                if let Some(argument) = self.probed_argument(arguments, end) {
                    self.probe_call(Call {
                        name: Some(token),
                        candidates: Vec::new(),
                        chosen: 0,
                        builtin: Some(builtin),
                        argument,
                    });
                }
                let ty = self.call_builtin(builtin, token, arguments, Some(base));
                Operand::value(ty)
            }
            OperandKind::Routine(callable) => {
                self.probe_overloads(&callable, arguments, end);
                let infos: Vec<ArgumentInfo<'s>> = arguments
                    .iter()
                    .map(|argument| self.argument(argument))
                    .collect();
                Operand::value(self.call_routine(&callable, infos, Some(base)))
            }
            _ => {
                let ty = self.finish_operand(base, operand, None);
                let signature = self.expected_routine(&ty);
                if let Some(signature) = &signature
                    && let Some(argument) = self.probed_argument(arguments, end)
                {
                    let ty = signature
                        .parameters
                        .get(argument)
                        .map(|found| found.ty.clone());
                    self.probe_call(Call {
                        name: None,
                        candidates: vec![signature.clone()],
                        chosen: 0,
                        builtin: None,
                        argument,
                    });
                    if let Some(value) = arguments
                        .get(argument)
                        .and_then(|argument| self.tree.expressions.get(argument.value))
                    {
                        self.probe_expected(value.span, ty);
                    }
                }
                let infos: Vec<ArgumentInfo<'s>> = arguments
                    .iter()
                    .map(|argument| self.argument(argument))
                    .collect();
                match signature {
                    Some(signature) => {
                        self.finish_arguments(infos, &signature, &Environment::EMPTY);
                        Operand::value(signature.result.clone().unwrap_or(Type::Nothing))
                    }
                    None => {
                        for info in infos {
                            self.finish_argument(info, None, Access::Read);
                        }
                        match self.semantics.resolve_alias(&ty) {
                            Type::Primitive(primitive) if primitive.is_variant() => {
                                Operand::value(ty)
                            }
                            _ if arguments.is_empty() => Operand::value(ty),
                            _ => Operand::unknown(),
                        }
                    }
                }
            }
        }
    }

    /// Evaluates an argument without calling a routine whose name stands alone.
    pub fn argument(&mut self, argument: &'s Argument) -> ArgumentInfo<'s> {
        let operand = self.expression(argument.value, Access::Read, None);
        for format in &argument.format {
            self.value(*format, None);
        }
        let is_variable = matches!(operand.kind, OperandKind::Variable);
        let is_type = matches!(operand.kind, OperandKind::Type);
        let (ty, callable) = match operand.kind {
            OperandKind::Routine(callable) => {
                let ty = self.result_without_arguments(&callable);
                (ty, Some(callable))
            }
            _ => (self.finish_operand(argument.value, operand, None), None),
        };
        let literal = match self
            .tree
            .expressions
            .get(argument.value)
            .map(|value| &value.kind)
        {
            Some(ExpressionKind::SetConstructor(elements)) => {
                Literal::Set(elements.iter().map(|id| self.known_type(*id)).collect())
            }
            _ => self.literal(argument.value),
        };
        ArgumentInfo {
            argument,
            value: ArgumentValue {
                ty,
                is_type,
                is_variable,
                literal,
            },
            callable,
        }
    }

    /// The type of an expression that has been evaluated before.
    fn known_type(&self, id: ExpressionId) -> Type {
        self.output
            .as_ref()
            .and_then(|output| output.expressions.get(&id))
            .map(|info| info.ty.clone())
            .unwrap_or_default()
    }

    /// Resolves the overloaded routines in an argument, now that the type of the parameter is known.
    pub fn finish_argument(
        &mut self,
        info: ArgumentInfo<'s>,
        parameter: Option<&Type>,
        access: Access,
    ) {
        let id = info.argument.value;
        if let Some(callable) = info.callable {
            let operand = Operand {
                ty: Type::Unknown,
                kind: OperandKind::Routine(callable),
            };
            self.finish_operand(id, operand, parameter);
        } else if let Some(parameter) = parameter {
            let is_constructor = matches!(
                self.tree.expressions.get(id).map(|value| &value.kind),
                Some(ExpressionKind::SetConstructor(_))
            );
            if is_constructor && !parameter.depends_on_parameters() {
                self.record_expression(id, parameter, false);
            }
        }
        if access != Access::Read {
            self.change_access(id, access);
        }
    }

    pub fn finish_arguments(
        &mut self,
        infos: Vec<ArgumentInfo<'s>>,
        signature: &Signature,
        environment: &Environment,
    ) {
        for (position, info) in infos.into_iter().enumerate() {
            let by_name = info.argument.name.and_then(|token| {
                let name = self.token_name(token);
                let parameter = signature.parameters.iter().find(|parameter| {
                    self.semantics
                        .declaration(parameter.declaration)
                        .is_some_and(|declaration| declaration.name == name)
                })?;
                self.record_declaration(token, parameter.declaration, Access::Name);
                Some(parameter)
            });
            let parameter = by_name.or_else(|| signature.parameters.get(position));
            match parameter {
                Some(parameter) => {
                    use crate::syntax::ast::ParameterModifier;
                    let access = match parameter.modifier {
                        ParameterModifier::Var => Access::ReadWrite,
                        ParameterModifier::Out => Access::Write,
                        _ => Access::Read,
                    };
                    let ty = parameter.ty.substitute(environment);
                    self.finish_argument(info, Some(&ty), access);
                }
                None => self.finish_argument(info, None, Access::Read),
            }
        }
    }

    /// Changes how the variable an expression ends with has been recorded.
    pub fn change_access(&mut self, id: ExpressionId, access: Access) {
        let token = match self.tree.expressions.get(id) {
            Some(expression) => match &expression.kind {
                ExpressionKind::Name(_) => expression.span.start,
                ExpressionKind::Member { name_token, .. } => *name_token,
                ExpressionKind::Parenthesized(inner) => {
                    return self.change_access(*inner, access);
                }
                _ => return,
            },
            None => return,
        };
        if let Some(output) = &mut self.output
            && let Some((_, reference)) = output
                .references
                .iter_mut()
                .rev()
                .find(|(known, _)| *known <= token)
            && matches!(reference.access, Access::Read | Access::ReadWrite)
        {
            reference.access = access;
        }
    }

    fn call_builtin(
        &mut self,
        builtin: &'static Builtin,
        token: TokenIndex,
        arguments: &'s [Argument],
        base: Option<ExpressionId>,
    ) -> Type {
        self.record(token, Definition::Builtin(builtin), Access::Call);
        let name = Name::new(builtin.name);
        let mut first: Option<(Type, bool)> = None;
        let mut sum: Option<Type> = None;
        let expected = match name.as_str() {
            "exit" => self.result_type(),
            _ => None,
        };
        for (position, argument) in arguments.iter().enumerate() {
            let is_allocation = matches!(name.as_str(), "new" | "dispose") && position == 1;
            if is_allocation && let Some((pointer, _)) = &first {
                // `New(P, Init(1))`: the constructor belongs to the object `P` points to.
                let target = match self.semantics.resolve_alias(pointer) {
                    Type::Pointer(target) => (*target).clone(),
                    _ => Type::Unknown,
                };
                self.nested(|this| {
                    this.scope.frames.push(Frame::With(target));
                    this.value(argument.value, None);
                });
                continue;
            }
            // `Assigned(OnClick)` asks for the variable, not for what it returns.
            if matches!(name.as_str(), "assigned" | "addr") {
                let operand = self.expression(argument.value, Access::Read, None);
                if let OperandKind::Routine(callable) = &operand.kind {
                    self.routine_as_value(callable, None);
                } else {
                    self.finish_operand(argument.value, operand, None);
                }
                continue;
            }
            let operand = self.expression(argument.value, Access::Read, expected.as_ref());
            let is_type = matches!(operand.kind, OperandKind::Type);
            let ty = self.finish_operand(argument.value, operand, expected.as_ref());
            for format in &argument.format {
                self.value(*format, None);
            }
            let access = builtin_access(name.as_str(), position, arguments.len());
            if access != Access::Read {
                self.change_access(argument.value, access);
            }
            sum = Some(match sum {
                Some(left) => self.semantics.sum_type(&left, &ty, self.default_string()),
                None => ty.clone(),
            });
            if first.is_none() {
                first = Some((ty, is_type));
            }
        }
        let BuiltinKind::Routine { result, .. } = &builtin.kind else {
            return Type::Unknown;
        };
        let first = first.map(|(ty, _)| ty).unwrap_or_default();
        let semantics = self.semantics;
        let ty = match result {
            ResultRule::Nothing => Type::Nothing,
            ResultRule::Fixed(Primitive::CharAsAnsi)
                if self.switches().contains(ModeSwitches::UNICODE_STRINGS) =>
            {
                Type::Primitive(Primitive::CharAsWide)
            }
            ResultRule::Fixed(primitive) => Type::Primitive(*primitive),
            ResultRule::FirstArgument => first,
            ResultRule::Sum => sum.unwrap_or_default(),
            ResultRule::Slice => match semantics.base_type(&first) {
                Type::Array(array) => Type::array_of(array.element.clone()),
                _ => Type::Unknown,
            },
            ResultRule::Section => match semantics.base_type(&first) {
                Type::Pointer(_) => Type::Primitive(self.default_string()),
                Type::Primitive(primitive) if primitive.is_character() => {
                    Type::Primitive(self.default_string())
                }
                _ => first,
            },
            ResultRule::Bound => match semantics.base_type(&first) {
                Type::Array(array) => match array.indexes.first() {
                    Some(index) => index.clone(),
                    None => Type::Primitive(Primitive::Int64),
                },
                Type::ArrayOfConst => Type::Primitive(Primitive::Int64),
                Type::Set(element) => (*element).clone(),
                Type::Primitive(primitive) if primitive.is_string() => {
                    Type::Primitive(Primitive::Int64)
                }
                _ => first,
            },
        };
        if let Some(base) = base {
            self.record_expression(base, &ty, false);
        }
        ty
    }

    /// The result type of the function around the position.
    pub fn result_type(&self) -> Option<Type> {
        let routine = self.scope.routines().next()?;
        self.semantics.signature(routine.declaration).result.clone()
    }

    // -----------------------------------------------------------------------------------------
    // Literals and constructors
    // -----------------------------------------------------------------------------------------

    fn integer_type(&self, token: TokenIndex) -> Type {
        Type::Primitive(match integer_value(self.tree.token_text(token)) {
            Some(value) if value <= i32::MAX as i128 => Primitive::Integer,
            Some(value) if value <= i64::MAX as i128 => Primitive::Int64,
            Some(_) => Primitive::UInt64,
            None => Primitive::Integer,
        })
    }

    fn string_literal_type(&self, token: TokenIndex, expected: Option<&Type>) -> Type {
        let text = self.tree.token_text(token);
        let is_character = literal_length(text) == 1
            && !expected.is_some_and(|expected| {
                matches!(self.semantics.base_type(expected),
                    Type::Primitive(primitive) if primitive.is_string())
            });
        if is_character {
            let is_wide = self.switches().contains(ModeSwitches::UNICODE_STRINGS);
            Type::Primitive(if is_wide {
                Primitive::CharAsWide
            } else {
                Primitive::CharAsAnsi
            })
        } else {
            Type::Primitive(self.default_string())
        }
    }

    fn set_constructor(&mut self, elements: &[ExpressionId], expected: Option<&Type>) -> Type {
        let target = expected.map(|expected| self.semantics.base_type(expected));
        let element = match &target {
            Some(Type::Set(element)) => Some((**element).clone()),
            Some(Type::Array(array)) => Some(array.element.clone()),
            _ => None,
        };
        let mut first = Type::Unknown;
        for id in elements {
            let ty = self.value(*id, element.as_ref());
            if first.is_unknown() {
                first = ty;
            }
        }
        match (element, expected) {
            (Some(_), Some(expected)) => expected.clone(),
            _ if matches!(target, Some(Type::ArrayOfConst)) => Type::ArrayOfConst,
            _ => Type::set_of(first),
        }
    }

    /// The type of the elements in a constant with this type.
    fn constant_element(&self, ty: &Type) -> Option<Type> {
        match self.semantics.base_type(ty) {
            Type::Array(array) => {
                if array.indexes.len() > 1 {
                    return Some(Type::Array(
                        ArrayType {
                            indexes: array.indexes.iter().skip(1).cloned().collect(),
                            element: array.element.clone(),
                        }
                        .into(),
                    ));
                }
                Some(array.element.clone())
            }
            _ => None,
        }
    }

    fn array_constant(&mut self, elements: &[ExpressionId], expected: Option<&Type>) -> Type {
        let element = expected.and_then(|expected| self.constant_element(expected));
        for id in elements {
            self.value(*id, element.as_ref());
        }
        expected.cloned().unwrap_or_default()
    }

    /// The names in `(X: 1; Y: 2)` are fields of the expected type.
    fn record_constant(&mut self, fields: &'s [FieldValue], expected: Option<&Type>) -> Type {
        let ty = expected.cloned().unwrap_or_default();
        // An array with one record is written without another pair of parentheses.
        let ty = self.constant_element(&ty).unwrap_or(ty);
        for field in fields {
            self.scope.position = field.name_token;
            let usage = Usage {
                access: Access::Write,
                is_called: false,
                arity: 0,
            };
            let operand = self.member_of(&ty, field.name, field.name_token, usage);
            let field_type = match operand.kind {
                OperandKind::Variable => operand.ty,
                _ => Type::Unknown,
            };
            self.value(field.value, Some(&field_type));
        }
        ty
    }

    // -----------------------------------------------------------------------------------------
    // Operators
    // -----------------------------------------------------------------------------------------

    fn unary(
        &mut self,
        operator: UnaryOperator,
        operand: ExpressionId,
        expected: Option<&Type>,
    ) -> Type {
        match operator {
            UnaryOperator::AddressOf | UnaryOperator::DoubleAddressOf => {
                let target = self.expression(operand, Access::Read, None);
                match target.kind {
                    OperandKind::Routine(callable) => {
                        let signature =
                            expected.and_then(|expected| self.expected_routine(expected));
                        self.routine_as_value(&callable, signature.as_deref())
                    }
                    _ => {
                        let ty = self.finish_operand(operand, target, None);
                        if ty.is_unknown() {
                            return Type::Primitive(Primitive::Pointer);
                        }
                        // `@Variable` of a procedural variable is the address of the routine.
                        if operator == UnaryOperator::AddressOf
                            && self.expected_routine(&ty).is_some()
                        {
                            return Type::Primitive(Primitive::Pointer);
                        }
                        Type::pointer_to(ty)
                    }
                }
            }
            UnaryOperator::Not | UnaryOperator::Plus | UnaryOperator::Minus => {
                let ty = self.value(operand, None);
                let names: &[&str] = match operator {
                    UnaryOperator::Not => &["not", "logicalnot"],
                    UnaryOperator::Plus => &["+", "positive"],
                    _ => &["-", "negative"],
                };
                if self.may_overload_operators(&ty)
                    && let Some(result) = self.overloaded_operator(names, &[&ty])
                {
                    return result;
                }
                ty
            }
        }
    }

    /// `a + b + c + ...` nests to the left without limit.
    fn binary(&mut self, id: ExpressionId) -> Type {
        let tree = self.tree;
        let mut operations = Vec::new();
        let mut current = id;
        while let Some(ExpressionKind::Binary {
            operator,
            left,
            right,
        }) = tree.expressions.get(current).map(|current| &current.kind)
        {
            operations.push((current, *operator, *left, *right));
            current = *left;
        }
        let mut ty = self.value(current, None);
        while let Some((id, operator, left, right)) = operations.pop() {
            let right_type = match operator {
                // `X is TFoo`, `X as TFoo`: a type, but it can also be a class reference.
                BinaryOperator::As | BinaryOperator::Is | BinaryOperator::IsNot => {
                    self.value(right, None)
                }
                BinaryOperator::In | BinaryOperator::NotIn => {
                    let expected = Type::set_of(ty.clone());
                    let is_constructor = matches!(
                        tree.expressions.get(right).map(|right| &right.kind),
                        Some(ExpressionKind::SetConstructor(_))
                    );
                    self.value(right, is_constructor.then_some(&expected))
                }
                BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Xor
                    if !matches!(self.semantics.base_type(&ty), Type::Primitive(_)) =>
                {
                    self.value(right, None)
                }
                _ => self.value_hinted(right, None, Some(&ty)),
            };
            ty = self.binary_type(operator, &ty, &right_type, left, right);
            if self.is_recording() && id != current {
                self.record_expression(id, &ty, false);
            }
        }
        ty
    }

    fn binary_type(
        &self,
        operator: BinaryOperator,
        left: &Type,
        right: &Type,
        left_expression: ExpressionId,
        right_expression: ExpressionId,
    ) -> Type {
        let boolean = Type::Primitive(Primitive::Boolean);
        match operator {
            BinaryOperator::As => {
                return match right {
                    Type::ClassReference(target) => (**target).clone(),
                    other => other.clone(),
                };
            }
            BinaryOperator::Is
            | BinaryOperator::IsNot
            | BinaryOperator::In
            | BinaryOperator::NotIn => return boolean,
            _ => {}
        }
        if (self.may_overload_operators(left) || self.may_overload_operators(right))
            && let Some(result) = self.overloaded_operator(operator_names(operator), &[left, right])
        {
            return result;
        }
        match operator {
            BinaryOperator::Equal
            | BinaryOperator::NotEqual
            | BinaryOperator::Less
            | BinaryOperator::LessEqual
            | BinaryOperator::Greater
            | BinaryOperator::GreaterEqual => boolean,
            BinaryOperator::Divide => {
                let is_known = |ty: &Type| match self.semantics.base_type(ty) {
                    Type::Primitive(primitive) if primitive.is_integer() => None,
                    Type::Primitive(_) => Some(ty.clone()),
                    _ => None,
                };
                is_known(left)
                    .or_else(|| is_known(right))
                    .unwrap_or(Type::Primitive(Primitive::Double))
            }
            BinaryOperator::ShiftLeft | BinaryOperator::ShiftRight => left.clone(),
            _ => {
                let is_literal = |id: ExpressionId| {
                    matches!(
                        self.tree.expressions.get(id).map(|value| &value.kind),
                        Some(ExpressionKind::Integer | ExpressionKind::Float)
                    )
                };
                self.semantics.arithmetic_type(
                    left,
                    right,
                    is_literal(left_expression),
                    is_literal(right_expression),
                    self.default_string(),
                )
            }
        }
    }

    /// Primitive types have the operators of the language, unless one is unknown.
    fn may_overload_operators(&self, ty: &Type) -> bool {
        matches!(
            self.semantics.base_type(ty),
            Type::Declared(..) | Type::Anonymous(..) | Type::Array(_)
        )
    }

    /// `operator +(a, b: T): T` or `class operator Add(a, b: T): T`.
    pub fn overloaded_operator(&self, operators: &[&str], operands: &[&Type]) -> Option<Type> {
        let semantics = self.semantics;
        let scope = &self.scope;
        let mut groups: SmallVec<[Group; 2]> = SmallVec::new();
        for operator in operators {
            let name = Name::new(operator);
            for operand in operands {
                if matches!(semantics.base_type(operand), Type::Declared(..)) {
                    let _ = semantics.visit_members(
                        operand,
                        name,
                        Filter::Any,
                        Rules::Lenient,
                        scope,
                        &mut |group| {
                            groups.push(group);
                            Flow::Break(())
                        },
                    );
                }
            }
            let mut unit_scope: Scope = scope.clone();
            unit_scope.frames.clear();
            let _ = semantics.visit_scope(
                &unit_scope,
                name,
                Filter::Any,
                Rules::Strict,
                &mut |found| {
                    if let Found::Group(group) = found {
                        groups.push(group);
                    }
                    Flow::Continue(())
                },
            );
        }
        semantics.choose_operator(&groups, operands)
    }
}

fn operator_names(operator: BinaryOperator) -> &'static [&'static str] {
    match operator {
        BinaryOperator::Add => &["+", "add"],
        BinaryOperator::Subtract => &["-", "subtract"],
        BinaryOperator::Multiply => &["*", "multiply"],
        BinaryOperator::Divide => &["/", "divide"],
        BinaryOperator::IntegerDivide => &["div", "intdivide"],
        BinaryOperator::Modulo => &["mod", "modulus"],
        BinaryOperator::Power => &["**"],
        BinaryOperator::And => &["and", "logicaland", "bitwiseand"],
        BinaryOperator::Or => &["or", "logicalor", "bitwiseor"],
        BinaryOperator::Xor => &["xor", "logicalxor", "bitwisexor"],
        BinaryOperator::ShiftLeft => &["shl", "leftshift", "<<"],
        BinaryOperator::ShiftRight => &["shr", "rightshift", ">>"],
        BinaryOperator::Equal => &["=", "equal"],
        BinaryOperator::NotEqual => &["<>", "notequal"],
        BinaryOperator::Less => &["<", "lessthan"],
        BinaryOperator::LessEqual => &["<=", "lessthanorequal"],
        BinaryOperator::Greater => &[">", "greaterthan"],
        BinaryOperator::GreaterEqual => &[">=", "greaterthanorequal"],
        BinaryOperator::SymmetricDifference => &["><"],
        BinaryOperator::In | BinaryOperator::NotIn => &["in"],
        BinaryOperator::Is | BinaryOperator::IsNot => &["is"],
        BinaryOperator::As => &["as"],
    }
}

fn builtin_access(name: &str, position: usize, count: usize) -> Access {
    match (name, position) {
        ("inc" | "dec" | "include" | "exclude" | "setlength" | "new" | "delete", 0)
        | ("initialize" | "finalize", 0)
        | ("atomicincrement" | "atomicdecrement" | "atomicexchange" | "atomiccmpexchange", 0)
        | ("insert", 1) => Access::ReadWrite,
        ("setstring" | "writestr", 0) | ("val", 1..) => Access::Write,
        ("read" | "readln", _) | ("readstr", 1..) => Access::Write,
        ("str", _) if position + 1 == count && position > 0 => Access::Write,
        _ => Access::Read,
    }
}

pub(super) fn character_of(string: Primitive) -> Primitive {
    match string {
        Primitive::StringAsUnicode => Primitive::CharAsWide,
        Primitive::StringAsAnsi | Primitive::StringAsShort => Primitive::CharAsAnsi,
        other if other.is_wide() => Primitive::WideChar,
        _ => Primitive::AnsiChar,
    }
}

/// The value of `123`, `$FF`, `&17` or `%101`.
pub(super) fn integer_value(text: &str) -> Option<i128> {
    let digits: String = text.chars().filter(|character| *character != '_').collect();
    let (digits, radix) = match digits.as_bytes().first()? {
        b'$' => (digits.get(1..)?, 16),
        b'&' => (digits.get(1..)?, 8),
        b'%' => (digits.get(1..)?, 2),
        b'0' if digits.starts_with("0x") || digits.starts_with("0X") => (digits.get(2..)?, 16),
        _ => (digits.as_str(), 10),
    };
    i128::from_str_radix(digits, radix).ok()
}

/// The number of characters in a string constant, counting no further than 2.
pub(super) fn literal_length(text: &str) -> usize {
    let mut length = 0;
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if length > 1 {
            break;
        }
        match character {
            '\'' => {
                while let Some(character) = characters.next() {
                    if character == '\'' && characters.next_if_eq(&'\'').is_none() {
                        break;
                    }
                    length += 1;
                    if length > 1 {
                        return length;
                    }
                }
            }
            '#' => {
                length += 1;
                while characters
                    .next_if(|character| {
                        character.is_ascii_alphanumeric() || matches!(character, '$' | '%' | '&')
                    })
                    .is_some()
                {}
            }
            '^' => {
                length += 1;
                characters.next();
            }
            _ => {}
        }
    }
    length
}
