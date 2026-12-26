//! Which of several routines with one name a call means, and which types convert to which.
//!
//! The levels of conversions and their order are those of Free Pascal (`defcmp.pas`,
//! `htypechk.pas`). Delphi has no documented order, but chooses the same routine in all common cases.

use std::{cmp::Ordering, sync::Arc};

use smallvec::SmallVec;

use super::{
    Semantics,
    expressions::{Callable, integer_value, literal_length},
    lookup::{Filter, Flow, Group, Rules},
    resolution::Access,
    resolver::Resolver,
    types::{DeclarationRef, Environment, Parameter, Primitive, PrimitiveClass, Signature, Type},
};
use crate::syntax::{
    Name,
    ast::{
        Argument, BinaryOperator, ExpressionId, ExpressionKind, ParameterModifier, ProcedureKind,
        StructureKind, TypeKind, UnaryOperator,
    },
};

/// An argument that has been evaluated once, before the routine is known.
pub(super) struct ArgumentInfo<'s> {
    pub argument: &'s Argument,
    pub value: ArgumentValue,
    /// Set when the argument is the name of a routine, which is either called or passed itself.
    pub callable: Option<Box<Callable>>,
}

/// What choosing a routine needs to know about an argument.
#[derive(Clone, Debug, Default)]
pub(super) struct ArgumentValue {
    pub ty: Type,
    pub is_type: bool,
    pub is_variable: bool,
    pub literal: Literal,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) enum Literal {
    #[default]
    None,
    Integer(i128),
    Character,
    String,
    Real,
    /// `[...]`, with the types of the elements.
    Set(SmallVec<[Type; 4]>),
    /// Nothing has been written yet.
    Missing,
}

/// Of two conversions the smaller one is better.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Level {
    Exact,
    Equal,
    L1,
    L2,
    L3,
    L4,
    L5,
    L6,
    /// A `class operator Implicit`.
    Operator,
    Variant,
    Incompatible,
}

const LEVELS: usize = Level::Incompatible as usize + 1;

/// The level, and how much of the range of a number is lost or wasted.
type Conversion = (Level, f64);

const fn at(level: Level) -> Option<Conversion> {
    Some((level, 0.0))
}

/// How well a routine fits. Smaller is better.
#[derive(Clone, Debug)]
struct Score {
    wrong_count: bool,
    levels: [u16; LEVELS],
    distance: f64,
    is_generic: bool,
}

impl Score {
    fn compare(&self, other: &Self) -> Ordering {
        let by_level = |level: usize| {
            let count = |score: &Self| score.levels.get(level).copied().unwrap_or(0);
            count(self).cmp(&count(other))
        };
        self.wrong_count
            .cmp(&other.wrong_count)
            .then_with(|| {
                (Level::L1 as usize..LEVELS)
                    .rev()
                    .map(by_level)
                    .find(|order| order.is_ne())
                    .unwrap_or(Ordering::Equal)
            })
            .then_with(|| by_level(Level::Exact as usize).reverse())
            .then_with(|| by_level(Level::Equal as usize))
            .then_with(|| self.is_generic.cmp(&other.is_generic))
            .then_with(|| self.distance.total_cmp(&other.distance))
    }
}

/// A routine with everything its generic parameters stand for in a call.
pub(super) struct Chosen {
    pub routine: DeclarationRef,
    pub environment: Environment,
    pub receiver: Option<Type>,
}

// ---------------------------------------------------------------------------------------------
// Calls
// ---------------------------------------------------------------------------------------------

impl<'s> Resolver<'s, '_> {
    fn candidates<'c>(
        &self,
        callable: &'c Callable,
    ) -> impl Iterator<Item = (DeclarationRef, &'c Group)> {
        callable
            .groups
            .iter()
            .flat_map(|group| group.items.iter().map(move |item| (*item, group)))
    }

    /// The environment in which the types of a routine are to be read.
    fn environment_of(
        &self,
        callable: &Callable,
        routine: DeclarationRef,
        group: &Group,
    ) -> Environment {
        if callable.type_arguments.is_empty() {
            return group.environment.clone();
        }
        let bindings = self
            .semantics
            .type_parameters(routine)
            .iter()
            .zip(&callable.type_arguments)
            .map(|(id, ty)| (DeclarationRef::new(routine.unit, *id), ty.clone()))
            .collect();
        Environment::new(bindings).extended(&group.environment)
    }

    /// The headers of all routines that can be meant.
    pub fn signatures(&self, callable: &Callable) -> Vec<Arc<Signature>> {
        self.candidates(callable)
            .map(|(routine, group)| {
                let environment = self.environment_of(callable, routine, group);
                self.semantics.signature(routine).substitute(&environment)
            })
            .collect()
    }

    /// The routine that is meant when nothing tells how it is called.
    pub fn first_candidate(&self, callable: &Callable) -> Option<(DeclarationRef, Environment)> {
        let mut candidates = self.candidates(callable);
        let first = candidates.next()?;
        let (routine, group) = std::iter::once(first)
            .chain(candidates)
            .find(|(routine, _)| self.semantics.signature(*routine).required_parameters() == 0)
            .unwrap_or(first);
        Some((routine, self.environment_of(callable, routine, group)))
    }

    /// The type of the routine called without arguments, without recording anything.
    pub fn result_without_arguments(&self, callable: &Callable) -> Type {
        match self.first_candidate(callable) {
            Some((routine, environment)) => {
                let signature = self.semantics.signature(routine);
                self.result_of(callable, &signature, &environment, None)
            }
            None => Type::Unknown,
        }
    }

    pub fn record_callable(
        &mut self,
        callable: &Callable,
        routine: DeclarationRef,
        access: Access,
    ) {
        if let Some(token) = callable.token {
            self.record_declaration(token, routine, access);
        }
    }

    /// The type of a call.
    fn result_of(
        &self,
        callable: &Callable,
        signature: &Signature,
        environment: &Environment,
        group_receiver: Option<&Type>,
    ) -> Type {
        if signature.is_constructor {
            let receiver = callable.receiver.as_ref().or(group_receiver);
            if let Some(receiver) = receiver {
                return match self.semantics.resolve_alias(receiver) {
                    Type::ClassReference(target) => (*target).clone(),
                    Type::Unknown => signature.result.clone().unwrap_or_default(),
                    _ => receiver.clone(),
                };
            }
        }
        match &signature.result {
            Some(result) => result.substitute(environment),
            None => Type::Nothing,
        }
    }

    /// `@Foo`, `OnClick := Foo`: the routine itself. Returns its procedural type.
    pub fn routine_as_value(&mut self, callable: &Callable, target: Option<&Signature>) -> Type {
        let best = target.and_then(|target| {
            self.candidates(callable)
                .find(|(routine, _)| {
                    let signature = self.semantics.signature(*routine);
                    self.semantics.is_compatible_signature(&signature, target)
                })
                .or_else(|| {
                    self.candidates(callable).find(|(routine, _)| {
                        self.semantics.signature(*routine).parameters.len()
                            == target.parameters.len()
                    })
                })
        });
        let Some((routine, group)) = best.or_else(|| self.candidates(callable).next()) else {
            return Type::Unknown;
        };
        let environment = self.environment_of(callable, routine, group);
        self.record_callable(callable, routine, Access::Address);
        Type::Procedure(self.semantics.signature(routine).substitute(&environment))
    }

    /// Whether one of the routines can be assigned to the procedural type.
    pub fn can_be_value(&self, callable: &Callable, target: &Signature) -> bool {
        self.candidates(callable).any(|(routine, _)| {
            let signature = self.semantics.signature(routine);
            self.semantics.is_compatible_signature(&signature, target)
        })
    }

    /// Chooses the routine, records it and resolves the arguments. Returns the type of the result.
    pub fn call_routine(
        &mut self,
        callable: &Callable,
        arguments: Vec<ArgumentInfo<'s>>,
        base: Option<ExpressionId>,
    ) -> Type {
        let Some(chosen) = self.choose(callable, &arguments) else {
            for argument in arguments {
                self.finish_argument(argument, None, Access::Read);
            }
            return Type::Unknown;
        };
        self.record_callable(callable, chosen.routine, Access::Call);
        if let Some(call) = self.probe.as_mut().and_then(|probe| probe.call.as_mut())
            && call.name.is_some()
            && call.name == callable.token
            && let Some(position) = call
                .candidates
                .iter()
                .position(|candidate| candidate.routine == Some(chosen.routine))
        {
            call.chosen = position;
        }
        let signature = self.semantics.signature(chosen.routine);
        if let Some(base) = base {
            let ty = Type::Procedure(signature.substitute(&chosen.environment));
            self.record_expression(base, &ty, false);
        }
        let result = self.result_of(
            callable,
            &signature,
            &chosen.environment,
            chosen.receiver.as_ref(),
        );
        // `Foo(1)` where `Foo` is a function without parameters that returns a routine.
        if signature.parameters.is_empty()
            && !arguments.is_empty()
            && let Some(returned) = self.expected_routine(&result)
        {
            self.finish_arguments(arguments, &returned, &Environment::EMPTY);
            return returned.result.clone().unwrap_or(Type::Nothing);
        }
        self.finish_arguments(arguments, &signature, &chosen.environment);
        result
    }

    pub fn choose(&self, callable: &Callable, arguments: &[ArgumentInfo]) -> Option<Chosen> {
        let candidates: SmallVec<[(DeclarationRef, &Group); 8]> =
            self.candidates(callable).collect();
        let result = |(routine, group): (DeclarationRef, &Group)| {
            let environment = self.environment_of(callable, routine, group);
            Chosen {
                environment: self.infer(callable, routine, arguments, environment),
                routine,
                receiver: group.receiver.clone(),
            }
        };
        if candidates.len() < 2 {
            return candidates.first().map(|first| result(*first));
        }
        if arguments.is_empty() {
            let without_arguments = candidates
                .iter()
                .find(|(routine, _)| self.semantics.signature(*routine).required_parameters() == 0);
            return without_arguments
                .or(candidates.first())
                .map(|best| result(*best));
        }
        let values: SmallVec<[ArgumentValue; 8]> = arguments
            .iter()
            .map(|argument| self.value_for_scoring(argument))
            .collect();
        let mut best: Option<(Chosen, Score)> = None;
        for candidate in candidates {
            let chosen = result(candidate);
            let score = self.score(callable, &chosen, arguments, &values);
            let is_better = best
                .as_ref()
                .is_none_or(|(_, best)| score.compare(best).is_lt());
            if is_better {
                best = Some((chosen, score));
            }
        }
        best.map(|(chosen, _)| chosen)
    }

    fn score(
        &self,
        callable: &Callable,
        chosen: &Chosen,
        arguments: &[ArgumentInfo],
        values: &[ArgumentValue],
    ) -> Score {
        let semantics = self.semantics;
        let signature = semantics.signature(chosen.routine);
        let is_generic = !semantics.type_parameters(chosen.routine).is_empty();
        let is_specialized = !callable.type_arguments.is_empty();
        let is_complete = !matches!(
            values.last().map(|value| &value.literal),
            Some(Literal::Missing)
        );
        let mut score = Score {
            wrong_count: if is_complete {
                !signature.accepts_count(values.len())
            } else {
                values.len() > signature.parameters.len() && !signature.has_variable_arguments
            } || is_specialized && !is_generic,
            levels: [0; LEVELS],
            distance: 0.0,
            is_generic: is_generic && !is_specialized,
        };
        for (position, value) in values.iter().enumerate() {
            let Some(parameter) = signature.parameters.get(position) else {
                continue;
            };
            let ty = parameter.ty.substitute(&chosen.environment);
            let callable = arguments
                .get(position)
                .and_then(|argument| argument.callable.as_deref());
            let (level, distance) = self
                .argument_conversion(value, callable, parameter, &ty)
                .unwrap_or((Level::Incompatible, 0.0));
            if let Some(count) = score.levels.get_mut(level as usize) {
                *count += 1;
            }
            score.distance += distance;
        }
        score
    }

    fn argument_conversion(
        &self,
        value: &ArgumentValue,
        callable: Option<&Callable>,
        parameter: &Parameter,
        ty: &Type,
    ) -> Option<Conversion> {
        let semantics = self.semantics;
        if value.literal == Literal::Missing {
            return at(Level::L3);
        }
        if let Some(callable) = callable
            && let Type::Procedure(target) = semantics.resolve_alias(ty)
            && self.can_be_value(callable, &target)
        {
            return at(Level::Equal);
        }
        if matches!(
            parameter.modifier,
            ParameterModifier::Var | ParameterModifier::Out
        ) {
            if matches!(ty, Type::Untyped) {
                return at(Level::L6);
            }
            let conversion = semantics.conversion(value, ty)?;
            // Only `var` parameters with open arrays accept something else than the same type.
            let is_array = matches!(semantics.resolve_alias(ty), Type::Array(_));
            return match conversion.0 {
                Level::Exact | Level::Equal => Some(conversion),
                Level::L3 if value.ty.is_unknown() => Some(conversion),
                _ if is_array => Some(conversion),
                // Objects can be passed as their ancestors, and code with other type checks is
                // still best understood this way.
                _ => None,
            };
        }
        semantics.conversion(value, ty)
    }

    /// Integers are calculated with 64 bits, and constants have the smallest type.
    fn value_for_scoring(&self, argument: &ArgumentInfo) -> ArgumentValue {
        let mut value = argument.value.clone();
        if value.literal == Literal::None
            && let Type::Primitive(primitive) = self.semantics.base_type(&value.ty)
            && primitive.is_integer()
            && self.is_calculated(argument.argument.value)
        {
            let is_unsigned = primitive.canonical() == Primitive::UInt64;
            value.ty = Type::Primitive(if is_unsigned {
                Primitive::UInt64
            } else {
                Primitive::Int64
            });
        }
        value
    }

    fn is_calculated(&self, id: ExpressionId) -> bool {
        let mut current = id;
        for _ in 0..32 {
            match self.tree.expressions.get(current).map(|found| &found.kind) {
                Some(ExpressionKind::Parenthesized(inner)) => current = *inner,
                Some(ExpressionKind::Binary { operator, .. }) => {
                    return matches!(
                        operator,
                        BinaryOperator::Add
                            | BinaryOperator::Subtract
                            | BinaryOperator::Multiply
                            | BinaryOperator::IntegerDivide
                            | BinaryOperator::Modulo
                    );
                }
                _ => return false,
            }
        }
        false
    }

    pub fn literal(&self, id: ExpressionId) -> Literal {
        let Some(expression) = self.tree.expressions.get(id) else {
            return Literal::None;
        };
        let text = || self.tree.token_text(expression.span.start);
        match &expression.kind {
            ExpressionKind::Integer => {
                integer_value(text()).map_or(Literal::None, Literal::Integer)
            }
            ExpressionKind::Float => Literal::Real,
            ExpressionKind::String if literal_length(text()) == 1 => Literal::Character,
            ExpressionKind::String => Literal::String,
            ExpressionKind::Unary {
                operator: UnaryOperator::Minus,
                operand,
            } => match self.literal(*operand) {
                Literal::Integer(value) => Literal::Integer(-value),
                Literal::Real => Literal::Real,
                _ => Literal::None,
            },
            ExpressionKind::Parenthesized(inner) => self.literal(*inner),
            ExpressionKind::Error => Literal::Missing,
            _ => Literal::None,
        }
    }

    /// What the parameters of a generic routine stand for, seen from the arguments.
    fn infer(
        &self,
        callable: &Callable,
        routine: DeclarationRef,
        arguments: &[ArgumentInfo],
        environment: Environment,
    ) -> Environment {
        let semantics = self.semantics;
        let parameters = semantics.type_parameters(routine);
        if parameters.is_empty() || !callable.type_arguments.is_empty() {
            return environment;
        }
        let mut bindings: Vec<(DeclarationRef, Type)> = Vec::new();
        let signature = semantics.signature(routine);
        for (parameter, argument) in signature.parameters.iter().zip(arguments) {
            let ty = match &argument.callable {
                Some(callable) => match semantics.resolve_alias(&parameter.ty) {
                    Type::Procedure(_) => match self.first_candidate(callable) {
                        Some((routine, _)) => Type::Procedure(semantics.signature(routine)),
                        None => Type::Unknown,
                    },
                    _ => argument.value.ty.clone(),
                },
                None => argument.value.ty.clone(),
            };
            semantics.unify(&parameter.ty, &ty, &mut bindings, 0);
        }
        bindings.retain(|(parameter, _)| {
            parameter.unit == routine.unit && parameters.contains(&parameter.id)
        });
        Environment::new(bindings).extended(&environment)
    }
}

// ---------------------------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------------------------

impl Semantics<'_> {
    /// How well a value of one type fits a place with another.
    pub(super) fn conversion_level(&self, from: &Type, to: &Type) -> Option<Level> {
        let value = ArgumentValue {
            ty: from.clone(),
            ..ArgumentValue::default()
        };
        self.conversion(&value, to).map(|(level, _)| level)
    }

    /// Whether a value of one type can be assigned to a variable of the other. Unknown types can.
    pub fn is_assignable(&self, from: &Type, to: &Type) -> bool {
        self.conversion_level(from, to).is_some()
    }

    fn conversion(&self, value: &ArgumentValue, to: &Type) -> Option<Conversion> {
        let from = &value.ty;
        if to.is_unknown() || from.is_unknown() || matches!(from, Type::Untyped) {
            return at(Level::L3);
        }
        if matches!(to, Type::Untyped) {
            return at(Level::L6);
        }
        if matches!(from, Type::Nothing) {
            return None;
        }
        if value.is_type {
            return self.type_conversion(from, to);
        }
        if value.literal == Literal::None && from == to {
            return at(Level::Exact);
        }
        let source = self.resolve_alias(from);
        let target = self.resolve_alias(to);
        if let Type::Subrange(_, base) = &target {
            let (level, distance) = self.conversion(value, base)?;
            return Some((level.max(Level::Equal), distance));
        }
        if let Type::Subrange(_, base) = &source {
            let inner = ArgumentValue {
                ty: (**base).clone(),
                ..value.clone()
            };
            let (level, distance) = self.conversion(&inner, &target)?;
            return Some((level.max(Level::Equal), distance));
        }
        match (&source, &target) {
            (_, Type::Parameter(_)) => at(Level::Equal),
            (Type::Parameter(_), _) => at(Level::L3),
            (Type::Primitive(from), Type::Primitive(to)) => {
                primitive_conversion(*from, *to, &value.literal)
            }
            (Type::Nil, _) => match &target {
                Type::Primitive(Primitive::Pointer) => at(Level::Equal),
                Type::Pointer(_) => at(Level::L1),
                Type::ClassReference(_) | Type::Procedure(_) => at(Level::L2),
                Type::Array(array) if array.indexes.is_empty() => at(Level::L3),
                _ if self.is_class_like(&target) => at(Level::L2),
                _ => None,
            },
            (_, Type::Primitive(Primitive::Variant | Primitive::OleVariant)) => {
                let is_possible = match &source {
                    Type::Declared(..) | Type::Anonymous(..) => {
                        self.is_interface(&source) || self.is_enumeration(&source)
                    }
                    Type::Array(_) => true,
                    _ => false,
                };
                is_possible.then_some((Level::Variant, 0.0))
            }
            (Type::Primitive(from), _) if from.is_variant() => {
                self.is_interface(&target).then_some((Level::Variant, 0.0))
            }
            (Type::Pointer(left), Type::Pointer(right)) => {
                if self.is_same_type(left, right) {
                    at(Level::Exact)
                } else {
                    // Without `{$T+}` the operator `@` returns a pointer that fits everything.
                    at(Level::L4)
                }
            }
            (Type::Primitive(Primitive::Pointer), Type::Pointer(_)) => at(Level::L1),
            (Type::Pointer(_), Type::Primitive(Primitive::Pointer)) => at(Level::L1),
            (Type::Pointer(element), Type::Primitive(string)) if string.is_string() => {
                pointer_to_string(&self.base_type(element), *string)
            }
            (Type::Primitive(from), Type::Pointer(element)) => {
                let Type::Primitive(character) = self.base_type(element) else {
                    return None;
                };
                match value.literal {
                    Literal::String | Literal::Character if character.is_character() => {
                        at(if from.is_wide() == character.is_wide() {
                            Level::L2
                        } else {
                            Level::L4
                        })
                    }
                    _ => None,
                }
            }
            (Type::ClassReference(left), Type::ClassReference(right)) => {
                self.ancestor_conversion(left, right)
            }
            (Type::ClassReference(_), Type::Primitive(Primitive::Pointer)) => at(Level::L2),
            (Type::Set(left), Type::Set(right)) => self.set_conversion(value, left, right),
            (Type::Set(_), Type::Array(array)) => match &value.literal {
                Literal::Set(elements) => {
                    let mut worst = (Level::L1, 0.0);
                    for element in elements {
                        let conversion = self.conversion(
                            &ArgumentValue {
                                ty: element.clone(),
                                ..ArgumentValue::default()
                            },
                            &array.element,
                        )?;
                        if conversion.0 > worst.0 {
                            worst = conversion;
                        }
                    }
                    Some(worst)
                }
                _ => None,
            },
            (Type::Set(_), Type::ArrayOfConst) => {
                matches!(value.literal, Literal::Set(_)).then_some((Level::L1, 0.0))
            }
            (Type::Array(left), Type::Array(right)) => {
                if !right.indexes.is_empty() && left.indexes.len() != right.indexes.len() {
                    return None;
                }
                if self.is_same_type(&left.element, &right.element) {
                    let is_same = left.indexes.len() == right.indexes.len();
                    at(if is_same { Level::Equal } else { Level::L1 })
                } else if left.element.depends_on_parameters()
                    || right.element.depends_on_parameters()
                    || left.element.is_unknown()
                    || right.element.is_unknown()
                {
                    at(Level::L3)
                } else {
                    None
                }
            }
            (Type::ArrayOfConst, Type::ArrayOfConst) => at(Level::Exact),
            (Type::Array(array), Type::Primitive(string)) if string.is_string() => {
                pointer_to_string(&self.base_type(&array.element), *string)
            }
            (Type::Array(array), Type::Pointer(element)) => self
                .is_same_type(&array.element, element)
                .then_some((Level::L2, 0.0)),
            (Type::Procedure(left), Type::Procedure(right)) => {
                if self.is_compatible_signature(left, right) {
                    at(Level::Equal)
                } else {
                    None
                }
            }
            (Type::Procedure(_), Type::Primitive(Primitive::Pointer)) => at(Level::L2),
            (Type::Primitive(Primitive::Pointer), _) if self.is_class_like(&target) => {
                at(Level::L4)
            }
            (Type::Primitive(Primitive::Pointer), Type::Procedure(_) | Type::ClassReference(_)) => {
                at(Level::L4)
            }
            (Type::File(_), Type::File(None)) => at(Level::L1),
            (Type::Primitive(Primitive::Text), Type::File(None)) => at(Level::L1),
            (
                Type::Declared(..) | Type::Anonymous(..),
                Type::Declared(..) | Type::Anonymous(..),
            ) => self.structure_conversion(&source, &target),
            (Type::Declared(..), Type::Primitive(Primitive::Pointer))
                if self.is_class_like(&source) =>
            {
                at(Level::L2)
            }
            _ if self.is_same_type(&source, &target) => at(Level::Exact),
            // One value for an open array.
            (_, Type::Array(array)) if array.indexes.is_empty() => {
                let (level, _) = self.conversion(value, &array.element)?;
                (level <= Level::Equal).then_some((Level::L5, 0.0))
            }
            _ => self.operator_conversion(&source, &target),
        }
    }

    /// The name of a type as an argument: a class reference, or a GUID.
    fn type_conversion(&self, from: &Type, to: &Type) -> Option<Conversion> {
        let target = self.resolve_alias(to);
        match &target {
            Type::ClassReference(class) => self.ancestor_conversion(from, class),
            Type::Primitive(Primitive::Pointer) => at(Level::L2),
            Type::Declared(declaration, _) if self.is_interface(from) => self
                .declaration(*declaration)
                .is_some_and(|found| found.name == "tguid")
                .then_some((Level::L1, 0.0)),
            Type::Parameter(_) => at(Level::Equal),
            _ => None,
        }
    }

    fn ancestor_conversion(&self, from: &Type, to: &Type) -> Option<Conversion> {
        match self.inheritance_distance(from, to) {
            Some(0) => at(Level::Exact),
            Some(distance) => Some((Level::L1, distance as f64)),
            None if self.may_have_unknown_ancestor(from) => at(Level::L4),
            None => None,
        }
    }

    fn may_have_unknown_ancestor(&self, ty: &Type) -> bool {
        self.visit_levels(ty, None, &mut |_| Flow::Continue(()))
            .continue_value()
            == Some(false)
    }

    fn structure_conversion(&self, from: &Type, to: &Type) -> Option<Conversion> {
        let same_declaration =
            from.declaration().is_some() && from.declaration() == to.declaration();
        if same_declaration {
            if self.is_same_type(from, to) {
                return at(Level::Exact);
            }
            // The same generic with other types.
            return if from.depends_on_parameters() || to.depends_on_parameters() {
                at(Level::L3)
            } else {
                None
            };
        }
        if self.is_enumeration(from) || self.is_enumeration(to) {
            return None;
        }
        match self.ancestor_conversion(from, to) {
            Some((Level::L1, distance)) if self.is_interface(to) && !self.is_interface(from) => {
                Some((Level::L2, distance))
            }
            Some(conversion) => Some(conversion),
            None => self.operator_conversion(from, to),
        }
    }

    pub fn is_enumeration(&self, ty: &Type) -> bool {
        self.type_with_members(ty)
            .and_then(|(node, ..)| self.type_node(node))
            .is_some_and(|node| matches!(node.kind, TypeKind::Enumeration { .. }))
    }

    fn set_conversion(
        &self,
        value: &ArgumentValue,
        left: &Type,
        right: &Type,
    ) -> Option<Conversion> {
        if left.is_unknown() {
            return at(Level::Equal);
        }
        let left = self.base_type(left);
        let right = self.base_type(right);
        if self.is_same_type(&left, &right) {
            return at(if matches!(value.literal, Literal::Set(_)) {
                Level::Equal
            } else {
                Level::Exact
            });
        }
        match (&left, &right) {
            (Type::Primitive(left), Type::Primitive(right)) => {
                (left.class() == right.class()).then_some((Level::L1, 0.0))
            }
            (Type::Unknown, _) | (_, Type::Unknown) => at(Level::L3),
            _ => None,
        }
    }

    /// Records which convert themselves with `class operator Implicit`.
    fn operator_conversion(&self, from: &Type, to: &Type) -> Option<Conversion> {
        let has_operator = [from, to].into_iter().any(|ty| {
            let is_record = matches!(
                self.structure_kind(ty),
                Some(StructureKind::Record | StructureKind::Object)
            );
            is_record
                && self.structure_info_of(ty).is_some_and(|info| {
                    ["implicit", ":="].iter().any(|name| {
                        info.names.get(Name::new(name)).iter().any(|(_, id)| {
                            let Some(unit) = self
                                .type_with_members(&self.resolve_alias(ty))
                                .map(|(node, ..)| node.unit)
                            else {
                                return false;
                            };
                            let signature = self.signature(DeclarationRef::new(unit, *id));
                            let accepts = signature
                                .parameters
                                .first()
                                .is_some_and(|parameter| self.is_loosely_same(&parameter.ty, from));
                            let returns = signature
                                .result
                                .as_ref()
                                .is_some_and(|result| self.is_loosely_same(result, to));
                            accepts && returns
                        })
                    })
                })
        });
        has_operator.then_some((Level::Operator, 0.0))
    }

    fn is_loosely_same(&self, left: &Type, right: &Type) -> bool {
        if self.is_same_type(left, right) || left.depends_on_parameters() {
            return true;
        }
        let left = self.base_type(left);
        let right = self.base_type(right);
        match (&left, &right) {
            (Type::Primitive(left), Type::Primitive(right)) => left.class() == right.class(),
            (Type::Declared(left, _), Type::Declared(right, _)) => left == right,
            (Type::Array(_), Type::Array(_)) | (Type::Nil, _) => true,
            _ => false,
        }
    }

    /// Whether a routine can be assigned to a procedural type.
    pub(super) fn is_compatible_signature(&self, routine: &Signature, target: &Signature) -> bool {
        routine.parameters.len() == target.parameters.len()
            && routine.result.is_some() == target.result.is_some()
            && routine
                .parameters
                .iter()
                .zip(&target.parameters)
                .all(|(left, right)| {
                    left.ty.is_unknown()
                        || right.ty.is_unknown()
                        || left.ty.depends_on_parameters()
                        || right.ty.depends_on_parameters()
                        || self.is_same_type(&left.ty, &right.ty)
                        || self.inheritance_distance(&right.ty, &left.ty).is_some()
                })
    }

    /// Finds what the parameters in `pattern` have to stand for to make it equal to `ty`.
    fn unify(
        &self,
        pattern: &Type,
        ty: &Type,
        bindings: &mut Vec<(DeclarationRef, Type)>,
        depth: usize,
    ) {
        if depth > 16 || ty.is_unknown() || !pattern.depends_on_parameters() {
            return;
        }
        match pattern {
            Type::Parameter(parameter) => {
                if !matches!(ty, Type::Nil | Type::Nothing | Type::Untyped)
                    && !bindings.iter().any(|(known, _)| known == parameter)
                {
                    bindings.push((*parameter, ty.clone()));
                }
            }
            Type::Declared(declaration, environment) => {
                let mut found = false;
                if let Type::Declared(other, bound) = ty
                    && other == declaration
                {
                    found = true;
                    for ((_, pattern), (_, ty)) in
                        environment.bindings().iter().zip(bound.bindings())
                    {
                        self.unify(pattern, ty, bindings, depth + 1);
                    }
                }
                if found {
                    return;
                }
                let base = self.resolve_alias(pattern);
                if !matches!(&base, Type::Declared(base, _) if base == declaration) {
                    self.unify(&base, ty, bindings, depth + 1);
                    return;
                }
                // `procedure Foo<T>(List: TEnumerable<T>)` with a `TList<Integer>`.
                let mut matches = Vec::new();
                let mut interfaces = Vec::new();
                let _ = self.visit_levels(ty, None, &mut |level| {
                    if level.owner == *declaration {
                        for ((_, pattern), (_, ty)) in environment
                            .bindings()
                            .iter()
                            .zip(level.environment.bindings())
                        {
                            matches.push((pattern.clone(), ty.clone()));
                        }
                        return Flow::Break(());
                    }
                    if let Some(info) = level.structure() {
                        interfaces.extend(
                            info.interfaces
                                .iter()
                                .map(|interface| interface.substitute(&level.environment)),
                        );
                    }
                    Flow::Continue(())
                });
                if matches.is_empty() && depth < 4 && self.is_interface(&base) {
                    for interface in interfaces {
                        if interface != *ty {
                            self.unify(pattern, &interface, bindings, depth + 1);
                        }
                    }
                }
                for (pattern, ty) in matches {
                    self.unify(&pattern, &ty, bindings, depth + 1);
                }
            }
            _ => {
                let ty = self.resolve_alias(ty);
                match (pattern, &ty) {
                    (Type::Pointer(pattern), Type::Pointer(ty))
                    | (Type::ClassReference(pattern), Type::ClassReference(ty))
                    | (Type::Set(pattern), Type::Set(ty)) => {
                        self.unify(pattern, ty, bindings, depth + 1);
                    }
                    (Type::Array(pattern), Type::Array(ty)) => {
                        self.unify(&pattern.element, &ty.element, bindings, depth + 1);
                    }
                    (Type::Array(pattern), Type::Set(ty)) => {
                        self.unify(&pattern.element, ty, bindings, depth + 1);
                    }
                    (Type::Procedure(pattern), Type::Procedure(ty)) => {
                        for (pattern, ty) in pattern.parameters.iter().zip(&ty.parameters) {
                            self.unify(&pattern.ty, &ty.ty, bindings, depth + 1);
                        }
                        if let (Some(pattern), Some(ty)) = (&pattern.result, &ty.result) {
                            self.unify(pattern, ty, bindings, depth + 1);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Operators
    // -----------------------------------------------------------------------------------------

    /// The result of the overloaded operator that fits, if there is one.
    pub(super) fn choose_operator(&self, groups: &[Group], operands: &[&Type]) -> Option<Type> {
        let mut best: Option<(u32, Type)> = None;
        for group in groups {
            for item in &group.items {
                let Some(routine) = self.routine(*item) else {
                    continue;
                };
                if routine.kind != ProcedureKind::Operator {
                    continue;
                }
                let signature = self.signature(*item);
                if signature.parameters.len() != operands.len() {
                    continue;
                }
                let mut cost = 0;
                let mut fits = true;
                let mut has_own = false;
                for (parameter, operand) in signature.parameters.iter().zip(operands) {
                    let ty = parameter.ty.substitute(&group.environment);
                    match self.conversion_level(operand, &ty) {
                        Some(level) => {
                            has_own |= level <= Level::L2;
                            cost += level as u32;
                        }
                        None => fits = false,
                    }
                }
                if fits && has_own && best.as_ref().is_none_or(|(known, _)| cost < *known) {
                    let result = signature.result.clone().unwrap_or_default();
                    best = Some((cost, result.substitute(&group.environment)));
                }
            }
        }
        best.map(|(_, ty)| ty)
    }

    /// The type of `left + right`, `left and right`, ... for display: the larger operand's type,
    /// with its name. Free Pascal calculates with 64 bits, but nobody wants to read that.
    pub(super) fn arithmetic_type(
        &self,
        left: &Type,
        right: &Type,
        left_is_literal: bool,
        right_is_literal: bool,
        default_string: Primitive,
    ) -> Type {
        let left_base = self.base_type(left);
        let right_base = self.base_type(right);
        match (&left_base, &right_base) {
            (Type::Primitive(first), Type::Primitive(second)) => {
                let is_text =
                    |primitive: &Primitive| primitive.is_string() || primitive.is_character();
                if is_text(first) || is_text(second) {
                    return self.sum_type(left, right, default_string);
                }
                if first.is_variant() || second.is_variant() {
                    return Type::Primitive(Primitive::Variant);
                }
                if left_is_literal != right_is_literal && first.class() == second.class() {
                    return if left_is_literal { right } else { left }.clone();
                }
                if number_rank(*second) < number_rank(*first) {
                    right.clone()
                } else {
                    left.clone()
                }
            }
            (Type::Pointer(_), Type::Pointer(_)) => Type::Primitive(Primitive::Int64),
            (Type::Pointer(_), Type::Primitive(second)) => {
                if second.is_string() || second.is_character() {
                    self.sum_type(left, right, default_string)
                } else {
                    left.clone()
                }
            }
            (Type::Primitive(first), Type::Pointer(_)) if first.is_string() => left.clone(),
            (Type::Set(element), Type::Set(_)) if element.is_unknown() => right.clone(),
            (Type::Set(_) | Type::Array(_), _) => left.clone(),
            (Type::Unknown, _) | (_, Type::Unknown) => Type::Unknown,
            (Type::Primitive(first), _) if first.is_variant() => left.clone(),
            (_, Type::Primitive(second)) if second.is_variant() => right.clone(),
            _ => left.clone(),
        }
    }

    /// The type of texts put together.
    pub(super) fn sum_type(&self, left: &Type, right: &Type, default_string: Primitive) -> Type {
        let left_base = self.base_type(left);
        let right_base = self.base_type(right);
        let default = Type::Primitive(default_string);
        let (Type::Primitive(first), Type::Primitive(second)) = (&left_base, &right_base) else {
            return match (&left_base, &right_base) {
                (Type::Primitive(first), _) if first.is_string() => left.clone(),
                (_, Type::Primitive(second)) if second.is_string() => right.clone(),
                (Type::Pointer(_), _) | (_, Type::Pointer(_)) => default,
                (Type::Unknown, _) | (_, Type::Unknown) => Type::Unknown,
                _ => left.clone(),
            };
        };
        if first.is_variant() || second.is_variant() {
            return Type::Primitive(Primitive::Variant);
        }
        let rank = |primitive: Primitive| match (primitive.is_string(), primitive.is_wide()) {
            (true, true) => 0,
            (true, false) if primitive.canonical() != Primitive::ShortString => 1,
            (true, false) => 2,
            (false, true) => 3,
            (false, false) => 4,
        };
        let is_mixed = first.is_wide() != second.is_wide();
        match rank(*first).min(rank(*second)) {
            0 if first.is_wide() && first.is_string() => left.clone(),
            0 => right.clone(),
            // A wide character makes the whole text wide.
            1 | 2 if is_mixed => Type::Primitive(Primitive::UnicodeString),
            1 if rank(*first) == 1 => left.clone(),
            1 => right.clone(),
            2 if rank(*first) == 2 => left.clone(),
            2 => right.clone(),
            _ if first.is_character() && second.is_character() => default,
            _ => left.clone(),
        }
    }
}

/// The type with the smaller number is the type of a calculation.
fn number_rank(primitive: Primitive) -> u32 {
    match primitive.canonical() {
        Primitive::Currency => 0,
        Primitive::Extended => 1,
        Primitive::Real48 | Primitive::Comp => 2,
        Primitive::Double => 3,
        Primitive::Single => 4,
        Primitive::Int64 => 5,
        Primitive::UInt64 => 6,
        Primitive::Int32 => 7,
        Primitive::UInt32 => 8,
        Primitive::Int16 => 9,
        Primitive::UInt16 => 10,
        Primitive::Int8 => 11,
        Primitive::UInt8 => 12,
        Primitive::QWordBool | Primitive::Boolean64 => 13,
        Primitive::LongBool | Primitive::Boolean32 => 14,
        Primitive::WordBool | Primitive::Boolean16 => 15,
        Primitive::Boolean => 16,
        Primitive::ByteBool => 17,
        _ => 20,
    }
}

fn pointer_to_string(element: &Type, string: Primitive) -> Option<Conversion> {
    let Type::Primitive(character) = element else {
        return None;
    };
    if !character.is_character() {
        return None;
    }
    at(match (character.is_wide(), string.canonical()) {
        (false, Primitive::AnsiString) => Level::L2,
        (false, Primitive::ShortString) => Level::L4,
        (false, _) => Level::L3,
        (true, Primitive::UnicodeString | Primitive::WideString) => Level::L1,
        (true, _) => Level::L3,
    })
}

/// The table in `compare_defs_ext` of Free Pascal.
fn primitive_conversion(from: Primitive, to: Primitive, literal: &Literal) -> Option<Conversion> {
    let source = from.canonical();
    let target = to.canonical();
    match (source.class(), target.class()) {
        (_, PrimitiveClass::Variant) if source == target => at(Level::Exact),
        (_, PrimitiveClass::Variant) | (PrimitiveClass::Variant, _) => {
            (source.class() != PrimitiveClass::Pointer && target.class() != PrimitiveClass::Pointer)
                .then_some((Level::Variant, 0.0))
        }
        (PrimitiveClass::Integer, PrimitiveClass::Integer) => {
            integer_conversion(source, target, literal)
        }
        (PrimitiveClass::Integer, PrimitiveClass::Real) => at(match target {
            Primitive::Single => Level::L3,
            _ => Level::L4,
        }),
        (PrimitiveClass::Real, PrimitiveClass::Real) => {
            if source == target {
                return at(if *literal == Literal::Real {
                    Level::Equal
                } else {
                    Level::Exact
                });
            }
            let precision = |primitive| match primitive {
                Primitive::Single => 1,
                Primitive::Real48 => 2,
                Primitive::Double => 3,
                Primitive::Currency | Primitive::Comp => 4,
                _ => 5,
            };
            let (first, second) = (precision(source), precision(target));
            if source == Primitive::Currency {
                return at(match target {
                    Primitive::Extended => Level::L1,
                    Primitive::Double => Level::L2,
                    _ => Level::L3,
                });
            }
            if second > first {
                Some((Level::L1, f64::from(second - first)))
            } else {
                Some((Level::L2, f64::from(first - second)))
            }
        }
        (PrimitiveClass::Boolean, PrimitiveClass::Boolean) => at(if source == target {
            Level::Exact
        } else {
            Level::L1
        }),
        (PrimitiveClass::Character, PrimitiveClass::Character) => at(if source == target {
            Level::Exact
        } else {
            Level::L1
        }),
        (PrimitiveClass::Character, PrimitiveClass::String) => {
            at(match (source.is_wide(), target) {
                (false, Primitive::ShortString) => Level::L1,
                (false, Primitive::AnsiString) => Level::L2,
                (false, Primitive::UnicodeString) => Level::L3,
                (false, _) => Level::L4,
                (true, Primitive::UnicodeString) => Level::L1,
                (true, Primitive::WideString) => Level::L2,
                (true, Primitive::AnsiString) => Level::L3,
                (true, _) => Level::L4,
            })
        }
        (PrimitiveClass::String, PrimitiveClass::String) => {
            if *literal == Literal::String {
                return at(literal_string_level(source, target));
            }
            if source == target {
                return at(Level::Exact);
            }
            at(match (source, target) {
                (Primitive::ShortString, Primitive::AnsiString) => Level::L3,
                (Primitive::ShortString, Primitive::UnicodeString) => Level::L5,
                (Primitive::ShortString, _) => Level::L6,
                (Primitive::AnsiString, Primitive::UnicodeString) => Level::L4,
                (Primitive::AnsiString, Primitive::WideString) => Level::L5,
                (Primitive::AnsiString, _) => Level::L6,
                (_, Primitive::AnsiString) => Level::L2,
                (_, Primitive::ShortString) => Level::L3,
                _ => Level::L1,
            })
        }
        (PrimitiveClass::Pointer, PrimitiveClass::Pointer)
        | (PrimitiveClass::File, PrimitiveClass::File) => at(Level::Exact),
        _ => None,
    }
}

fn literal_string_level(default: Primitive, target: Primitive) -> Level {
    match (default, target) {
        _ if default == target => Level::Equal,
        (Primitive::AnsiString, Primitive::ShortString)
        | (Primitive::ShortString, Primitive::AnsiString)
        | (Primitive::UnicodeString, Primitive::WideString) => Level::L1,
        (Primitive::AnsiString, _) | (Primitive::ShortString, _) => Level::L3,
        (_, Primitive::AnsiString) => Level::L4,
        _ => Level::L5,
    }
}

fn integer_conversion(
    source: Primitive,
    target: Primitive,
    literal: &Literal,
) -> Option<Conversion> {
    let (from, is_literal) = match literal {
        Literal::Integer(value) => (smallest_type(*value), true),
        _ => (source, false),
    };
    if from == target && !is_literal {
        return at(Level::Exact);
    }
    let (from_low, from_high) = from.integer_range()?;
    let (to_low, to_high) = target.integer_range()?;
    if from == target {
        return at(Level::Equal);
    }
    let distance = (from_low - to_low).unsigned_abs() + (to_high - from_high).unsigned_abs();
    let level = if to_low <= from_low && from_high <= to_high {
        Level::Equal
    } else {
        Level::L3
    };
    Some((level, distance as f64))
}

/// The type Free Pascal gives to an integer constant.
fn smallest_type(value: i128) -> Primitive {
    [
        Primitive::Int8,
        Primitive::UInt8,
        Primitive::Int16,
        Primitive::UInt16,
        Primitive::Int32,
        Primitive::UInt32,
        Primitive::Int64,
    ]
    .into_iter()
    .find(|primitive| {
        primitive
            .integer_range()
            .is_some_and(|(low, high)| low <= value && value <= high)
    })
    .unwrap_or(Primitive::UInt64)
}

impl Resolver<'_, '_> {
    /// The method `name` of a type without parameters, such as `GetEnumerator`.
    pub fn method_result(&self, ty: &Type, name: &str) -> Option<(Type, DeclarationRef)> {
        let semantics = self.semantics;
        let name = Name::new(name);
        let mut results: Vec<(Type, DeclarationRef)> = Vec::new();
        for rules in [Rules::Strict, Rules::Lenient] {
            let _ =
                semantics.visit_members(ty, name, Filter::Any, rules, &self.scope, &mut |group| {
                    for item in &group.items {
                        let signature = semantics.signature(*item);
                        if semantics.routine(*item).is_some()
                            && signature.required_parameters() == 0
                            && let Some(result) = &signature.result
                        {
                            results.push((result.substitute(&group.environment), *item));
                        }
                    }
                    Flow::Continue(())
                });
            if !results.is_empty() {
                break;
            }
        }
        // `IEnumerable<T>` also has the method of `IEnumerable`, which returns objects.
        let is_generic = |ty: &Type| {
            matches!(semantics.resolve_alias(ty), Type::Declared(_, environment)
                if !environment.is_empty())
        };
        let position = results
            .iter()
            .position(|(ty, _)| is_generic(ty))
            .unwrap_or(0);
        (position < results.len()).then(|| results.swap_remove(position))
    }
}
