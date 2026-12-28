//! Walks declarations and resolves the names in them. The same code answers questions about single
//! declarations of other units, in which case nothing is recorded.

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::{
    Semantics,
    lookup::{Filter, Flow, Found, Group, Rules, UnitPath},
    queries::{ExpressionInfo, Probe, Receiver},
    resolution::{Access, Definition, Reference, Resolution, Unresolved},
    scope::{Frame, Scope},
    types::{
        ArrayType, DeclarationRef, Environment, Signature, Type, TypeRef, TypeRefOrExpression,
    },
};
use crate::{
    syntax::{
        Name, ParsedUnit,
        ast::{
            DeclarationId, DeclarationKind, ExpressionId, List, ModeSwitches, NameSegment,
            ProcedureDirective, Section, StructureType, TypeId, TypeKind, VariableDeclaration,
            VariableKind,
        },
        names,
        token::{TokenIndex, TokenKind, TokenSpan},
    },
    workspace::UnitKey,
};

pub(super) struct Resolver<'s, 'w> {
    pub semantics: &'s Semantics<'w>,
    pub tree: &'s ParsedUnit,
    pub scope: Scope,
    /// The declaration whose type or value is being resolved.
    pub owner: DeclarationRef,
    pub output: Option<Resolution>,
    /// Types of variables declared by statements, until the resolution is complete.
    pub local_types: FxHashMap<DeclarationId, Type>,
    pub depth: usize,
    /// Set to find out what can be written at a position.
    pub probe: Option<Box<Probe>>,
}

/// A type found by name.
pub(super) enum FoundType {
    Declaration(DeclarationRef, Environment),
    Builtin(Type),
    Unit(UnitPath),
}

impl<'s, 'w> Resolver<'s, 'w> {
    pub fn new(semantics: &'s Semantics<'w>, scope: Scope, owner: DeclarationRef) -> Self {
        Self {
            tree: semantics.tree_at(&scope),
            semantics,
            scope,
            owner,
            output: None,
            local_types: FxHashMap::default(),
            depth: 0,
            probe: None,
        }
    }

    pub fn recording(semantics: &'s Semantics<'w>, scope: Scope, owner: DeclarationRef) -> Self {
        Self {
            output: Some(Resolution::default()),
            ..Self::new(semantics, scope, owner)
        }
    }

    pub fn into_resolution(self) -> Resolution {
        let mut resolution = self.output.unwrap_or_default();
        // A name can be visited twice, the later visit knows more.
        resolution.references.reverse();
        resolution.references.sort_by_key(|(token, _)| *token);
        resolution.references.dedup_by_key(|(token, _)| *token);
        resolution.references.shrink_to_fit();
        let references = std::mem::take(&mut resolution.references);
        resolution.unresolved.retain(|unresolved| {
            references
                .binary_search_by_key(&unresolved.token, |(token, _)| *token)
                .is_err()
        });
        resolution
            .unresolved
            .sort_by_key(|unresolved| unresolved.token);
        resolution
            .unresolved
            .dedup_by_key(|unresolved| unresolved.token);
        resolution.references = references;
        resolution.inferred_types = self.local_types;
        resolution
    }

    pub fn reference(&self, id: DeclarationId) -> DeclarationRef {
        DeclarationRef::new(self.scope.unit, id)
    }

    pub fn is_recording(&self) -> bool {
        self.output.is_some()
    }

    pub fn record(&mut self, token: TokenIndex, definition: Definition, access: Access) {
        if let Some(output) = &mut self.output {
            let definition = match definition {
                Definition::Declaration(declaration) => {
                    Definition::Declaration(self.semantics.main_declaration(declaration))
                }
                other => other,
            };
            output
                .references
                .push((token, Reference { definition, access }));
        }
    }

    pub fn record_declaration(
        &mut self,
        token: TokenIndex,
        declaration: DeclarationRef,
        access: Access,
    ) {
        self.record(token, Definition::Declaration(declaration), access);
    }

    pub fn record_unresolved(&mut self, token: TokenIndex, is_certain: bool) {
        if self.output.is_none() {
            return;
        }
        let is_certain = is_certain && self.is_scope_complete();
        if let Some(output) = &mut self.output {
            output.unresolved.push(Unresolved {
                token,
                is_certain,
                is_unit: false,
            });
        }
    }

    pub fn record_missing_unit(&mut self, token: TokenIndex) {
        if let Some(output) = &mut self.output {
            output.unresolved.push(Unresolved {
                token,
                is_certain: false,
                is_unit: true,
            });
        }
    }

    pub fn record_expression(&mut self, expression: ExpressionId, ty: &Type, is_type: bool) {
        if let Some(output) = &mut self.output {
            output.expressions.insert(
                expression,
                ExpressionInfo {
                    ty: ty.clone(),
                    is_type,
                },
            );
        }
    }

    pub fn token_name(&self, token: TokenIndex) -> Name {
        self.tree
            .token(token)
            .map_or(Name::EMPTY, |token| token.name)
    }

    /// Whether everything that could declare a name is known.
    fn is_scope_complete(&self) -> bool {
        let interface = self.semantics.interface(self.scope.unit);
        if interface.uses.iter().any(|used| used.unit.is_none())
            || interface.implicit.is_empty() && !self.semantics.is_system_unit(self.scope.unit)
        {
            return false;
        }
        if self.scope.in_implementation
            && self
                .semantics
                .implementation(self.scope.unit)
                .uses
                .iter()
                .any(|used| used.unit.is_none())
        {
            return false;
        }
        self.scope.frames.iter().all(|frame| match frame {
            Frame::UnknownStructure => false,
            Frame::Structure(ty) | Frame::With(ty) => self.has_known_members(ty),
            _ => true,
        })
    }

    pub fn has_known_members(&self, ty: &Type) -> bool {
        self.semantics
            .visit_levels(ty, None, &mut |_| Flow::Continue(()))
            .continue_value()
            .unwrap_or(false)
    }

    /// Runs something in a scope with more frames.
    pub fn nested<T>(&mut self, run: impl FnOnce(&mut Self) -> T) -> T {
        let frames = self.scope.frames.len();
        let result = run(self);
        self.scope.frames.truncate(frames);
        result
    }

    // -----------------------------------------------------------------------------------------
    // Types
    // -----------------------------------------------------------------------------------------

    fn node(&self, id: TypeId) -> TypeRef {
        TypeRef {
            unit: self.scope.unit,
            id,
        }
    }

    pub fn resolve_type(&mut self, id: TypeId) -> Type {
        let Some(node) = self.tree.types.get(id) else {
            return Type::Unknown;
        };
        if self.depth > 100 {
            return Type::Unknown;
        }
        let position = std::mem::replace(&mut self.scope.position, node.span.start);
        self.depth += 1;
        self.probe_open_scope(node.span);
        let ty = self.resolve_type_kind(id, &node.kind);
        self.depth -= 1;
        self.scope.position = position;
        ty
    }

    fn resolve_type_kind(&mut self, id: TypeId, kind: &'s TypeKind) -> Type {
        match kind {
            TypeKind::Named(segments) => self.resolve_segments(segments, false),
            TypeKind::String { length } => {
                if let Some(length) = length {
                    self.value(*length, None);
                }
                self.string_type(id, length.is_some())
            }
            TypeKind::Subrange { low, high } => {
                let low = self.value(*low, None);
                let high = self.value(*high, None);
                let base = if low.is_unknown() { high } else { low };
                Type::Subrange(self.node(id), base.into())
            }
            TypeKind::Enumeration { values, .. } => {
                if self.is_recording() {
                    for value in values {
                        self.resolve_declaration(*value);
                    }
                }
                self.own_type(id)
            }
            TypeKind::Structure(structure) => {
                let ty = self.own_type(id);
                if self.is_recording()
                    && let Some(node) = self.tree.types.get(id)
                {
                    self.resolve_structure(structure, node.span, &ty);
                }
                ty
            }
            TypeKind::Set { element, .. } => Type::set_of(self.resolve_type(*element)),
            TypeKind::Array {
                indexes, element, ..
            } => Type::Array(
                ArrayType {
                    indexes: indexes
                        .iter()
                        .map(|index| self.resolve_type(*index))
                        .collect(),
                    element: self.resolve_type(*element),
                }
                .into(),
            ),
            TypeKind::ArrayOfConst => Type::ArrayOfConst,
            TypeKind::File { element } => {
                Type::File(element.map(|element| self.resolve_type(element).into()))
            }
            TypeKind::Pointer { target } => Type::pointer_to(self.resolve_target(*target)),
            TypeKind::ClassReference { target } => {
                Type::class_reference(self.resolve_target(*target))
            }
            TypeKind::Procedure(procedure) => {
                let parameters = self.resolve_parameters(&procedure.parameters);
                if self.is_recording() {
                    for parameter in &procedure.parameters {
                        self.resolve_parameter_rest(*parameter);
                    }
                    self.resolve_directives(&procedure.directives);
                }
                let result = match procedure.result {
                    Some(result) => Some(self.resolve_type(result)),
                    None if procedure.is_function => Some(Type::Unknown),
                    None => None,
                };
                Type::Procedure(
                    Signature {
                        routine: None,
                        parameters,
                        result,
                        is_constructor: false,
                        is_method: procedure.of_object,
                        is_reference: procedure.is_reference,
                        has_variable_arguments: procedure
                            .directives
                            .iter()
                            .any(|directive| directive.name == names::VARARGS),
                    }
                    .into(),
                )
            }
            TypeKind::ConstantArgument(expression) => {
                self.value(*expression, None);
                Type::Constant(TypeRefOrExpression {
                    unit: self.scope.unit,
                    expression: *expression,
                })
            }
            TypeKind::Error => Type::Unknown,
        }
    }

    /// The type a class, record or enumeration stands for: the declared name if it has one.
    fn own_type(&self, id: TypeId) -> Type {
        let semantics = self.semantics;
        let is_definition = semantics.definition_node(self.owner) == Some(self.node(id));
        let is_type = semantics
            .declaration(self.owner)
            .is_some_and(|owner| matches!(owner.kind, DeclarationKind::Type(_)));
        if is_definition && is_type {
            return semantics.type_of_declaration(self.owner);
        }
        let mut bindings = Vec::new();
        for frame in &self.scope.frames {
            if let Frame::TypeParameters(owner) = frame {
                bindings.extend(semantics.type_parameters(*owner).iter().map(|id| {
                    let parameter = DeclarationRef::new(owner.unit, *id);
                    (parameter, Type::Parameter(parameter))
                }));
            }
        }
        Type::Anonymous(self.node(id), self.owner, Environment::new(bindings))
    }

    pub fn string_type(&self, id: TypeId, has_argument: bool) -> Type {
        let start = self.tree.types.get(id).map(|node| node.span.start);
        let is_keyword = start
            .and_then(|start| self.tree.token(start))
            .is_none_or(|token| token.kind != TokenKind::Identifier);
        Type::Primitive(match (has_argument, is_keyword) {
            (true, true) => super::Primitive::ShortString,
            (true, false) => super::Primitive::AnsiString,
            _ => self.default_string(),
        })
    }

    pub fn default_string(&self) -> super::Primitive {
        let switches = self.tree.switches_at(self.scope.position).switches;
        if switches.contains(ModeSwitches::UNICODE_STRINGS) {
            super::Primitive::StringAsUnicode
        } else if switches.contains(ModeSwitches::ANSI_STRINGS) {
            super::Primitive::StringAsAnsi
        } else {
            super::Primitive::StringAsShort
        }
    }

    /// The type behind `^` and `class of` can be declared later in the same `type` section, and then
    /// hides others with this name.
    fn resolve_target(&mut self, id: TypeId) -> Type {
        let later = match self.tree.types.get(id).map(|node| &node.kind) {
            Some(TypeKind::Named(segments)) => match segments.as_slice() {
                [segment] => self
                    .later_type(segment)
                    .map(|declaration| (declaration, segment)),
                _ => None,
            },
            _ => None,
        };
        let Some((declaration, segment)) = later else {
            // `PFoo = ^TFoo` in the definition of `TFoo` itself does mean `TFoo`.
            let skipped = self.scope.skipped.take();
            let ty = self.resolve_type(id);
            self.scope.skipped = skipped;
            return ty;
        };
        let arguments = self.resolve_type_arguments(segment);
        self.record_declaration(segment.token, declaration, Access::Name);
        self.semantics
            .instantiate(declaration, &arguments, &Environment::EMPTY)
    }

    fn later_type(&self, segment: &NameSegment) -> Option<DeclarationRef> {
        let mut current = Some(self.owner);
        for _ in 0..16 {
            let owner = current?;
            if let Some(found) = self.later_sibling(owner.id, segment) {
                return Some(found);
            }
            current = self.semantics.parent(owner);
        }
        None
    }

    fn later_sibling(&self, id: DeclarationId, segment: &NameSegment) -> Option<DeclarationRef> {
        let siblings = self.siblings(id)?;
        let position = siblings.binary_search(&id).ok()?;
        siblings
            .get(position + 1..)?
            .iter()
            .map_while(|id| {
                let declaration = self.tree.declarations.get(*id)?;
                match &declaration.kind {
                    DeclarationKind::Type(ty) => Some((id, declaration, ty)),
                    _ => None,
                }
            })
            .filter(|(_, declaration, ty)| {
                declaration.name == segment.name
                    && ty.type_parameters.len() == segment.arguments.len()
            })
            .map(|(id, ..)| self.reference(*id))
            .last()
    }

    /// The declarations in the same list as a type.
    fn siblings(&self, id: DeclarationId) -> Option<&'s [DeclarationId]> {
        let declaration = self.tree.declarations.get(id)?;
        if !matches!(declaration.kind, DeclarationKind::Type(_)) {
            return None;
        }
        match declaration.parent {
            None => {
                let section = if self.scope.in_implementation {
                    self.tree.implementation.as_ref()
                } else {
                    self.tree.interface.as_ref()
                };
                Some(&section?.declarations)
            }
            Some(parent) => match &self.tree.declarations.get(parent)?.kind {
                DeclarationKind::Procedure(procedure) => {
                    Some(&procedure.body.as_ref()?.declarations)
                }
                DeclarationKind::Type(ty) => match &self.tree.types.get(ty.definition?)?.kind {
                    TypeKind::Structure(structure) => Some(&structure.members),
                    _ => None,
                },
                _ => None,
            },
        }
    }

    pub fn resolve_type_arguments(&mut self, segment: &NameSegment) -> SmallVec<[Type; 2]> {
        let skipped = self.scope.skipped.take();
        let arguments = segment
            .arguments
            .iter()
            .map(|argument| self.resolve_type_argument(*argument))
            .collect();
        self.scope.skipped = skipped;
        arguments
    }

    /// `N` in `TBuffer<N>` can be a constant.
    pub fn resolve_type_argument(&mut self, id: TypeId) -> Type {
        let position = self.tree.types.get(id).map(|node| node.span.start);
        if let Some(TypeKind::Named(segments)) = self.tree.types.get(id).map(|node| &node.kind)
            && let [segment] = segments.as_slice()
            && segment.arguments.is_empty()
            && self.find_type(segment.name, 0, position).is_none()
            && let Some(Found::Group(group)) = self.find_first(segment.name)
            && let Some(declaration) = group.items.last()
            && self
                .semantics
                .declaration(*declaration)
                .is_some_and(|found| matches!(found.kind, DeclarationKind::Constant(_)))
        {
            self.record_declaration(segment.token, *declaration, Access::Read);
            return Type::Unknown;
        }
        self.resolve_type(id)
    }

    /// Whatever a name stands for.
    pub fn find_first(&self, name: Name) -> Option<Found> {
        for rules in [Rules::Strict, Rules::Lenient] {
            let mut result = None;
            let _ =
                self.semantics
                    .visit_scope(&self.scope, name, Filter::Any, rules, &mut |found| {
                        result = Some(found);
                        Flow::Break(())
                    });
            if result.is_some() {
                return result;
            }
        }
        None
    }

    /// Finds the type `name` with `arity` parameters. Another number of parameters is better than
    /// nothing, and right inside of the generic, where its name alone means itself.
    pub fn find_type(
        &self,
        name: Name,
        arity: usize,
        position: Option<TokenIndex>,
    ) -> Option<FoundType> {
        let semantics = self.semantics;
        let mut scope = self.scope.clone();
        if let Some(position) = position {
            scope.position = position;
        }
        for rules in [Rules::Strict, Rules::Lenient] {
            let mut fallback = None;
            let mut result = None;
            let mut unit = None;
            let _ =
                semantics.visit_scope(
                    &scope,
                    name,
                    Filter::Types,
                    rules,
                    &mut |found| match found {
                        Found::Group(group) => {
                            match self.pick_type(&group, arity) {
                                Some((declaration, true)) => {
                                    result = Some(FoundType::Declaration(
                                        declaration,
                                        group.environment.clone(),
                                    ));
                                    return Flow::Break(());
                                }
                                Some((declaration, false)) if fallback.is_none() => {
                                    fallback = Some(FoundType::Declaration(
                                        declaration,
                                        group.environment.clone(),
                                    ));
                                }
                                _ => {}
                            }
                            Flow::Continue(())
                        }
                        Found::Builtin(builtin) => {
                            if fallback.is_none() {
                                fallback = Some(FoundType::Builtin(self.builtin_type(builtin)));
                            }
                            Flow::Continue(())
                        }
                        Found::Unit(path) => {
                            if unit.is_none() {
                                unit = Some(FoundType::Unit(path));
                            }
                            Flow::Continue(())
                        }
                        _ => Flow::Continue(()),
                    },
                );
            let result = result.or(fallback).or(unit);
            if result.is_some() {
                return result;
            }
        }
        None
    }

    pub fn builtin_type(&self, builtin: &'static super::Builtin) -> Type {
        match builtin.kind {
            super::BuiltinKind::Type(super::Primitive::CharAsAnsi)
                if self
                    .tree
                    .switches_at(self.scope.position)
                    .switches
                    .contains(ModeSwitches::UNICODE_STRINGS) =>
            {
                Type::Primitive(super::Primitive::CharAsWide)
            }
            _ => builtin.ty(),
        }
    }

    fn pick_type(&self, group: &Group, arity: usize) -> Option<(DeclarationRef, bool)> {
        let semantics = self.semantics;
        let mut other = None;
        for declaration in group.items.iter().rev() {
            let declaration = semantics.main_declaration(*declaration);
            let count = semantics.type_parameters(declaration).len();
            let is_exact = count == arity
                || arity == 0
                    && self
                        .scope
                        .enclosing_types()
                        .any(|ty| ty.declaration() == Some(declaration));
            if is_exact {
                return Some((declaration, true));
            }
            other.get_or_insert(declaration);
        }
        other.map(|declaration| (declaration, false))
    }

    /// `System.Generics.Collections.TDictionary<string, Integer>.TPair`
    pub fn resolve_segments(&mut self, segments: &[NameSegment], is_method_owner: bool) -> Type {
        let Some((first, rest)) = segments.split_first() else {
            return Type::Unknown;
        };
        let arguments = self.resolve_type_arguments(first);
        let position = Some(first.token);
        let found = self.find_type(first.name, first.arguments.len(), position);
        let mut current = match found {
            Some(FoundType::Declaration(declaration, environment)) => {
                self.record_declaration(first.token, declaration, Access::Name);
                self.type_with_arguments(declaration, &arguments, &environment)
            }
            Some(FoundType::Builtin(ty)) => {
                if let Some(builtin) = super::builtin(first.name) {
                    self.record(first.token, Definition::Builtin(builtin), Access::Name);
                }
                ty
            }
            Some(FoundType::Unit(path)) => return self.resolve_in_unit(path, first, rest),
            None => {
                if !is_method_owner {
                    if first.name == "system" {
                        // Every unit uses it, but its source may not be installed.
                        self.record_missing_unit(first.token);
                    } else {
                        self.record_unresolved(first.token, true);
                    }
                }
                return Type::Unknown;
            }
        };
        for segment in rest {
            current = self.resolve_nested_type(&current, segment);
        }
        current
    }

    fn type_with_arguments(
        &self,
        declaration: DeclarationRef,
        arguments: &[Type],
        environment: &Environment,
    ) -> Type {
        match self
            .semantics
            .declaration(declaration)
            .map(|found| &found.kind)
        {
            Some(DeclarationKind::TypeParameter(_)) => {
                let ty = self.semantics.declared_type(declaration);
                ty.substitute(environment)
            }
            _ => self
                .semantics
                .instantiate(declaration, arguments, environment),
        }
    }

    fn resolve_nested_type(&mut self, outer: &Type, segment: &NameSegment) -> Type {
        self.probe_receiver(segment.token, || Receiver::Type(outer.clone()));
        let arguments = self.resolve_type_arguments(segment);
        let mut result = None;
        for rules in [Rules::Strict, Rules::Lenient] {
            let mut fallback = None;
            let _ = self.semantics.visit_members(
                outer,
                segment.name,
                Filter::Types,
                rules,
                &self.scope,
                &mut |group| match self.pick_type(&group, segment.arguments.len()) {
                    Some((declaration, true)) => {
                        result = Some((declaration, group.environment));
                        Flow::Break(())
                    }
                    Some((declaration, false)) => {
                        fallback.get_or_insert((declaration, group.environment));
                        Flow::Continue(())
                    }
                    None => Flow::Continue(()),
                },
            );
            result = result.or(fallback);
            if result.is_some() {
                break;
            }
        }
        match result {
            Some((declaration, environment)) => {
                self.record_declaration(segment.token, declaration, Access::Name);
                self.type_with_arguments(declaration, &arguments, &environment)
            }
            None => {
                let is_certain = !outer.is_unknown() && self.has_known_members(outer);
                self.record_unresolved(segment.token, is_certain);
                Type::Unknown
            }
        }
    }

    /// `path` stands for the first segment. The longest name of a unit wins.
    fn resolve_in_unit(
        &mut self,
        mut path: UnitPath,
        first: &NameSegment,
        rest: &[NameSegment],
    ) -> Type {
        let mut tokens: SmallVec<[TokenIndex; 4]> = SmallVec::from_iter([first.token]);
        let mut rest = rest;
        while let Some((segment, after)) = rest.split_first() {
            let mut parts = path.parts.clone();
            self.probe_receiver(segment.token, || path.receiver());
            parts.push(segment.name);
            let Some(longer) = self.semantics.unit_path(&self.scope, &parts) else {
                break;
            };
            path = longer;
            tokens.push(segment.token);
            rest = after;
        }
        let Some(Some(unit)) = path.unit else {
            for token in tokens {
                self.record_missing_unit(token);
            }
            return Type::Unknown;
        };
        for token in tokens {
            self.record(token, Definition::Unit(unit), Access::Name);
        }
        let Some((segment, rest)) = rest.split_first() else {
            return Type::Unknown;
        };
        let arguments = self.resolve_type_arguments(segment);
        let mut result = None;
        let mut fallback = None;
        let _ = self.visit_unit(unit, segment.name, Filter::Types, &mut |found| {
            if let Found::Group(group) = found {
                match self.pick_type(&group, segment.arguments.len()) {
                    Some((declaration, true)) => {
                        result = Some(declaration);
                        return Flow::Break(());
                    }
                    Some((declaration, false)) => {
                        fallback.get_or_insert(declaration);
                    }
                    None => {}
                }
            }
            Flow::Continue(())
        });
        let mut current = match result.or(fallback) {
            Some(declaration) => {
                self.record_declaration(segment.token, declaration, Access::Name);
                self.type_with_arguments(declaration, &arguments, &Environment::EMPTY)
            }
            // `System.Integer`: types of the compiler belong to the unit `System`.
            None => match super::builtin(segment.name).filter(|builtin| builtin.is_type()) {
                Some(builtin) if self.semantics.is_system_unit(unit) => {
                    self.record(segment.token, Definition::Builtin(builtin), Access::Name);
                    self.builtin_type(builtin)
                }
                _ => {
                    self.record_unresolved(segment.token, true);
                    Type::Unknown
                }
            },
        };
        for segment in rest {
            current = self.resolve_nested_type(&current, segment);
        }
        current
    }

    /// Names behind `UnitName.`: the whole unit if it is the own one.
    pub fn visit_unit(
        &self,
        unit: UnitKey,
        name: Name,
        filter: Filter,
        visitor: &mut super::lookup::Visitor,
    ) -> Flow {
        if unit == self.scope.unit {
            let entries: &[_] = if self.scope.in_implementation {
                self.semantics.implementation(unit).names.get(name)
            } else {
                &[]
            };
            let items: SmallVec<[DeclarationRef; 2]> = entries
                .iter()
                .map(|(_, id)| DeclarationRef::new(unit, *id))
                .filter(|declaration| self.semantics.accepts(filter, *declaration))
                .collect();
            if !items.is_empty() {
                visitor(Found::Group(Group {
                    items,
                    ..Group::default()
                }))?;
            }
        }
        self.semantics.visit_interface(unit, name, filter, visitor)
    }

    // -----------------------------------------------------------------------------------------
    // Declarations
    // -----------------------------------------------------------------------------------------

    /// The `uses` clauses and declarations of a section, without the bodies.
    pub fn resolve_section(&mut self, section: &'s Section, in_implementation: bool) {
        let semantics = self.semantics;
        let uses = if in_implementation {
            &semantics.implementation(self.scope.unit).uses
        } else {
            &semantics.interface(self.scope.unit).uses
        };
        for used in uses {
            let Some(name) = section
                .uses
                .get(used.clause)
                .and_then(|clause| clause.units.get(used.index))
                .map(|used| &used.name)
            else {
                continue;
            };
            for token in &name.parts {
                match used.unit {
                    Some(unit) => self.record(*token, Definition::Unit(unit), Access::Name),
                    None => self.record_unresolved(*token, true),
                }
            }
        }
        for (index, declaration) in section.declarations.iter().enumerate() {
            if index % 64 == 0 && semantics.check_cancelled() {
                return;
            }
            let has_body = semantics
                .routine(self.reference(*declaration))
                .is_some_and(|routine| routine.body.is_some());
            if has_body {
                continue;
            }
            self.resolve_declaration(*declaration);
        }
        for expression in section.exports.iter().chain(&section.export_arguments) {
            if let Some(expression) = self.tree.expressions.get(*expression) {
                self.scope.position = expression.span.start;
            }
            self.designator(*expression, Access::Read);
        }
    }

    pub fn resolve_declaration(&mut self, id: DeclarationId) {
        let Some(declaration) = self.tree.declarations.get(id) else {
            return;
        };
        let reference = self.reference(id);
        let owner = std::mem::replace(&mut self.owner, reference);
        let skipped = self.scope.skipped.replace(id);
        let position = std::mem::replace(&mut self.scope.position, declaration.name_token);

        for attribute in &declaration.attributes {
            self.resolve_attribute(*attribute);
        }
        let main = self.semantics.main_declaration(reference);
        let access = if main == reference {
            Access::Declaration
        } else {
            Access::Implementation
        };
        if !declaration.name.is_empty() {
            self.record_declaration(declaration.name_token, main, access);
        }
        self.resolve_directives(&declaration.hints);
        match &declaration.kind {
            DeclarationKind::Type(ty) => {
                self.nested(|this| {
                    this.resolve_type_parameters(reference, &ty.type_parameters);
                    if let Some(definition) = ty.definition {
                        this.resolve_type(definition);
                    }
                });
            }
            DeclarationKind::Constant(constant) => {
                let ty = constant.ty.map(|ty| {
                    let ty = self.resolve_type(ty);
                    self.semantics.remember_type(reference, &ty);
                    ty
                });
                if let Some(value) = constant.value {
                    self.scope.position = declaration.name_token;
                    self.value(value, ty.as_ref());
                }
            }
            DeclarationKind::Variable(variable) => {
                self.resolve_variable(reference, variable);
            }
            DeclarationKind::Parameter(_) => self.resolve_parameter(reference),
            DeclarationKind::EnumerationValue { value } => {
                if let Some(value) = value {
                    self.value(*value, None);
                }
            }
            DeclarationKind::Procedure(_) => self.resolve_routine(reference),
            DeclarationKind::Property(_) => self.resolve_property(reference),
            DeclarationKind::TypeParameter(_) | DeclarationKind::Label => {}
        }

        self.owner = owner;
        self.scope.skipped = skipped;
        self.scope.position = position;
    }

    fn resolve_type_parameters(&mut self, owner: DeclarationRef, parameters: &[DeclarationId]) {
        self.semantics.push_type_parameters(&mut self.scope, owner);
        if !self.is_recording() {
            return;
        }
        for id in parameters {
            let Some(declaration) = self.tree.declarations.get(*id) else {
                continue;
            };
            self.record_declaration(
                declaration.name_token,
                self.reference(*id),
                Access::Declaration,
            );
            if let DeclarationKind::TypeParameter(parameter) = &declaration.kind {
                for constraint in parameter.constraints.iter().chain(&parameter.constant_type) {
                    self.resolve_type(*constraint);
                }
            }
        }
    }

    pub fn resolve_variable(&mut self, reference: DeclarationRef, variable: &VariableDeclaration) {
        let mut ty = None;
        // The type of `A, B: T` is shared and resolved once.
        if let Some(node) = variable.ty {
            let resolved = self.resolve_type(node);
            self.semantics.remember_type(reference, &resolved);
            ty = Some(resolved);
        }
        if let Some(value) = variable.value {
            self.value(value, ty.as_ref());
        }
        if let Some(absolute) = variable.absolute {
            self.value(absolute, None);
        }
        if variable.kind != VariableKind::Inline {
            self.resolve_directives(&variable.directives);
        }
    }

    fn resolve_parameter(&mut self, reference: DeclarationRef) {
        let Some(DeclarationKind::Parameter(parameter)) = self
            .tree
            .declarations
            .get(reference.id)
            .map(|declaration| &declaration.kind)
        else {
            return;
        };
        let ty = parameter.ty.map(|ty| self.resolve_type(ty));
        if let Some(ty) = &ty {
            self.semantics.remember_type(reference, ty);
        }
        if let Some(default) = parameter.default {
            self.value(default, ty.as_ref());
        }
    }

    /// The name and default value, when the type has been resolved together with the others.
    fn resolve_parameter_rest(&mut self, id: DeclarationId) {
        let Some(declaration) = self.tree.declarations.get(id) else {
            return;
        };
        self.record_declaration(
            declaration.name_token,
            self.reference(id),
            Access::Declaration,
        );
        for attribute in &declaration.attributes {
            self.resolve_attribute(*attribute);
        }
        if let DeclarationKind::Parameter(parameter) = &declaration.kind
            && let Some(default) = parameter.default
        {
            self.value(default, None);
        }
    }

    /// `message WM_PAINT`, `external LibraryName name 'x'`, `deprecated 'reason'`, ...
    pub fn resolve_directives(&mut self, directives: &List<ProcedureDirective>) {
        for directive in directives {
            for argument in &directive.arguments {
                self.value(*argument, None);
            }
        }
    }

    fn resolve_structure(&mut self, structure: &'s StructureType, span: TokenSpan, ty: &Type) {
        for ancestor in structure.ancestors.iter().chain(&structure.helper_for) {
            self.resolve_type(*ancestor);
        }
        if let Some(guid) = structure.guid {
            self.value(guid, None);
        }
        let skipped = self.scope.skipped.take();
        self.nested(|this| {
            this.scope.frames.push(Frame::Structure(ty.clone()));
            if structure.end_token.is_some() {
                this.probe_scope(span);
            }
            this.resolve_directives(&structure.directives);
            for selector in &structure.variant_selectors {
                this.resolve_type(*selector);
            }
            for label in &structure.variant_labels {
                this.value(*label, None);
            }
            for member in &structure.members {
                this.resolve_declaration(*member);
            }
        });
        self.scope.skipped = skipped;
    }

    fn resolve_property(&mut self, reference: DeclarationRef) {
        let Some(DeclarationKind::Property(property)) = self
            .tree
            .declarations
            .get(reference.id)
            .map(|declaration| &declaration.kind)
        else {
            return;
        };
        for parameter in &property.parameters {
            self.resolve_declaration(*parameter);
        }
        let ty = match property.ty {
            Some(ty) => {
                let ty = self.resolve_type(ty);
                self.semantics.remember_type(reference, &ty);
                ty
            }
            None => self.semantics.declared_type(reference),
        };
        if let Some(index) = property.index {
            self.value(index, None);
        }
        if let Some(read) = property.read {
            self.designator(read, Access::Read);
        }
        if let Some(write) = property.write {
            self.designator(write, Access::Write);
        }
        if let Some(stored) = property.stored {
            self.designator(stored, Access::Read);
        }
        if let Some(default) = property.default {
            self.value(default, Some(&ty));
        }
        for implemented in &property.implements {
            self.resolve_type(*implemented);
        }
        self.resolve_directives(&property.directives);
    }

    /// The header of a routine, and its body unless those are left out.
    fn resolve_routine(&mut self, reference: DeclarationRef) {
        let semantics = self.semantics;
        let Some(routine) = semantics.routine(reference) else {
            return;
        };
        let skipped = self.scope.skipped.take();
        self.nested(|this| {
            if !routine.qualifier.is_empty() && routine.resolution_target.is_none() {
                this.resolve_owner(reference, &routine.qualifier);
            }
            semantics.push_routine(&mut this.scope, reference);
            if let Some(declaration) = semantics.declaration(reference) {
                this.probe_scope(declaration.span);
            }
            this.nested(|this| {
                this.resolve_type_parameters(reference, &routine.type_parameters);
            });
            for parameter in &routine.parameters {
                this.resolve_declaration(*parameter);
            }
            match routine.result_name {
                Some(result) => this.resolve_declaration(result),
                None => {
                    if let Some(result) = routine.result {
                        this.resolve_type(result);
                    }
                }
            }
            this.resolve_directives(&routine.directives);
            if let Some(target) = routine.resolution_target {
                this.resolve_method_resolution(reference, routine, target);
            }
            if routine.body.is_some() {
                this.resolve_body(reference);
            }
        });
        self.scope.skipped = skipped;
    }

    /// The `TFoo<T>.TBar` in front of a method's name.
    fn resolve_owner(&mut self, reference: DeclarationRef, qualifier: &[NameSegment]) {
        let owner = self.semantics.owner_of_routine(reference);
        let Some(owner) = owner else {
            // A class of another unit, or one that does not exist.
            self.resolve_segments(qualifier, false);
            return;
        };
        let mut current = Some(owner);
        for segment in qualifier.iter().rev() {
            let Some(declaration) = current else {
                break;
            };
            self.record_declaration(segment.token, declaration, Access::Name);
            let parameters = self.semantics.type_parameters(declaration);
            for (argument, parameter) in segment.arguments.iter().zip(parameters) {
                if let Some(TypeKind::Named(name)) =
                    self.tree.types.get(*argument).map(|node| &node.kind)
                    && let [name] = name.as_slice()
                {
                    self.record_declaration(
                        name.token,
                        DeclarationRef::new(declaration.unit, *parameter),
                        Access::Name,
                    );
                }
            }
            current = self.semantics.parent(declaration);
        }
    }

    /// `procedure IFoo.Bar = Baz;`: `Bar` of the interface is implemented by the method `Baz`.
    fn resolve_method_resolution(
        &mut self,
        reference: DeclarationRef,
        routine: &crate::syntax::ast::ProcedureDeclaration,
        target: TokenIndex,
    ) {
        let Some(declaration) = self.tree.declarations.get(reference.id) else {
            return;
        };
        let interface = self.resolve_segments(&routine.qualifier, false);
        let scope = self.scope.clone();
        let find = |ty: &Type, name: Name| {
            let mut result = None;
            let _ = self.semantics.visit_members(
                ty,
                name,
                Filter::Any,
                Rules::Lenient,
                &scope,
                &mut |group| {
                    result =
                        group.items.iter().copied().find(|item| {
                            *item != reference && self.semantics.routine(*item).is_some()
                        });
                    match result {
                        Some(_) => Flow::Break(()),
                        None => Flow::Continue(()),
                    }
                },
            );
            result
        };
        let method = find(&interface, declaration.name);
        let implementation = scope
            .enclosing_types()
            .next()
            .and_then(|class| find(class, self.token_name(target)));
        if let Some(method) = method {
            self.record_declaration(declaration.name_token, method, Access::Name);
        }
        match implementation {
            Some(implementation) => {
                self.record_declaration(target, implementation, Access::Address)
            }
            None => self.record_unresolved(target, true),
        }
    }

    /// `[Weak]`, `[Foo(1, 'x')]`: the class can have the suffix `Attribute`, which is left out here.
    pub fn resolve_attribute(&mut self, attribute: ExpressionId) {
        use crate::syntax::ast::ExpressionKind;
        let Some(expression) = self.tree.expressions.get(attribute) else {
            return;
        };
        let (name, arguments) = match &expression.kind {
            ExpressionKind::Call { base, arguments } => (*base, arguments.as_slice()),
            _ => (attribute, &[][..]),
        };
        if let Some(ExpressionKind::Name(name)) =
            self.tree.expressions.get(name).map(|name| &name.kind)
        {
            let token = expression.span.start;
            let long_name = Name::new(&format!("{}Attribute", name.as_str()));
            let found = self
                .find_type(long_name, 0, None)
                .or_else(|| self.find_type(*name, 0, None));
            match found {
                Some(FoundType::Declaration(declaration, _)) => {
                    self.record_declaration(token, declaration, Access::Name);
                }
                // `[Weak]`, `[Ref]`, `[Volatile]`: some are known to the compiler only.
                _ => self.record_unresolved(token, false),
            }
        } else {
            self.designator(name, Access::Name);
        }
        for argument in arguments {
            self.value(argument.value, None);
        }
    }
}
