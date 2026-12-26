//! The questions the features ask.

use std::sync::Arc;

use rustc_hash::FxHashSet;

use super::{
    Builtin, Semantics, Task,
    lookup::Flow,
    resolution::{Access, Definition, Reference, Resolution},
    resolver::Resolver,
    scope::Scope,
    types::{DeclarationRef, Signature, Type},
};
use crate::{
    syntax::{
        Name,
        ast::{DeclarationId, DeclarationKind, Section, StatementId, TypeKind},
        token::{FileIndex, TokenIndex, TokenKind, TokenSpan},
    },
    workspace::{Cancellable, SearchScope, UnitKey},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpressionInfo {
    pub ty: Type,
    /// The expression names the type itself, as in `TFoo.Create`.
    pub is_type: bool,
}

/// The parts of a unit which are resolved and cached separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    /// The interface section with the header of the unit.
    Interface,
    /// The declarations of the implementation section except for the routines with a body.
    Implementation,
    /// A routine outside of any other with everything in it.
    Body(DeclarationId),
    /// `initialization`, `finalization`, and the statements of a program.
    Initialization,
}

/// What stands in front of the dot.
#[derive(Clone, Debug)]
pub enum Receiver {
    Value(Type),
    /// The name of a type.
    Type(Type),
    /// `None` when the unit was not found.
    Unit(Option<UnitKey>),
    /// The beginning of names of units such as `System.`.
    Namespace(Vec<Name>),
}

/// A call around a position.
#[derive(Clone, Debug)]
pub struct Call {
    /// The name of the routine.
    pub name: Option<TokenIndex>,
    /// All routines that can be meant, the nearest first. A procedural variable has one without a
    /// declaration.
    pub candidates: Vec<Arc<Signature>>,
    /// The candidate that fits the arguments best.
    pub chosen: usize,
    /// For routines of the compiler, which have no candidates.
    pub builtin: Option<&'static Builtin>,
    /// Which argument the position is in, starting with 0.
    pub argument: usize,
}

/// What is known about a position in the source.
#[derive(Clone, Debug)]
pub struct Position {
    pub scope: Scope,
    /// The types something written here should have, more than one for overloaded routines.
    pub expected_types: Vec<Type>,
    /// Set for a name behind a dot.
    pub receiver: Option<Receiver>,
    pub call: Option<Call>,
}

/// Collects a [`Position`] while the code around it is being resolved. Inner parts come later and
/// replace what the outer ones have left.
#[derive(Debug)]
pub(super) struct Probe {
    pub token: TokenIndex,
    pub scope: Option<Scope>,
    pub expected_types: Vec<Type>,
    pub receiver: Option<Receiver>,
    pub call: Option<Call>,
}

impl Probe {
    fn new(token: TokenIndex) -> Self {
        Self {
            token,
            scope: None,
            expected_types: Vec::new(),
            receiver: None,
            call: None,
        }
    }

    /// Whether the position is in the span or directly behind its last token.
    pub fn touches(&self, span: TokenSpan) -> bool {
        span.start <= self.token && self.token <= span.end
    }
}

// ---------------------------------------------------------------------------------------------
// Resolutions
// ---------------------------------------------------------------------------------------------

impl<'w> Semantics<'w> {
    pub(super) fn body_resolution(&self, unit: UnitKey, id: DeclarationId) -> Arc<Resolution> {
        let bodies = &self.implementation(unit).bodies;
        if let Some(resolution) = bodies.get(id.0 as usize) {
            return resolution.clone();
        }
        let reference = DeclarationRef::new(unit, id);
        let result = self.guarded(Task::Body(reference), || {
            let position = self
                .declaration(reference)
                .map_or(TokenIndex(0), |declaration| declaration.name_token);
            let mut scope = self.unit_scope(unit, position);
            scope.in_implementation = self.is_in_implementation(reference);
            let mut resolver = Resolver::recording(self, scope, reference);
            resolver.resolve_declaration(id);
            Arc::new(resolver.into_resolution())
        });
        match result {
            Some((resolution, true)) => bodies
                .store(id.0 as usize, resolution)
                .map_or_else(|resolution| resolution, |stored| stored.clone()),
            Some((resolution, false)) => resolution,
            None => Arc::default(),
        }
    }

    pub(super) fn initialization_resolution(&self, unit: UnitKey) -> Arc<Resolution> {
        let cell = &self.implementation(unit).initialization;
        if let Some(resolution) = cell.get() {
            return resolution.clone();
        }
        // No declaration has the largest id, so it can stand for the statements.
        let reference = DeclarationRef::new(unit, DeclarationId(u32::MAX));
        let result = self.guarded(Task::Body(reference), || {
            let mut resolver = self.statement_resolver(unit, reference);
            for statement in self.initialization(unit) {
                resolver.resolve_statement(statement);
            }
            Arc::new(resolver.into_resolution())
        });
        match result {
            Some((resolution, true)) => cell.get_or_init(|| resolution).clone(),
            Some((resolution, false)) => resolution,
            None => Arc::default(),
        }
    }

    fn statement_resolver(&self, unit: UnitKey, owner: DeclarationRef) -> Resolver<'_, 'w> {
        let position = self
            .initialization(unit)
            .next()
            .and_then(|statement| self.tree(unit).statements.get(statement))
            .map_or(TokenIndex(0), |statement| statement.span.start);
        let mut scope = self.unit_scope(unit, position);
        scope.in_implementation = true;
        Resolver::recording(self, scope, owner)
    }

    fn initialization(&self, unit: UnitKey) -> impl Iterator<Item = StatementId> + use<> {
        let tree = self.tree(unit);
        tree.initialization.into_iter().chain(tree.finalization)
    }

    fn section_resolution(&self, unit: UnitKey, in_implementation: bool) -> Arc<Resolution> {
        let implementation = self.implementation(unit);
        let cell = if in_implementation {
            &implementation.implementation
        } else {
            &implementation.interface
        };
        if let Some(resolution) = cell.get() {
            return resolution.clone();
        }
        let tree = self.tree(unit);
        let section = if in_implementation {
            &tree.implementation
        } else {
            &tree.interface
        };
        let mut resolver = self.section_resolver(unit, section.as_ref(), in_implementation);
        let is_first = in_implementation == tree.interface.is_none();
        if is_first && let Some(name) = &tree.name {
            for part in &name.parts {
                resolver.record(*part, Definition::Unit(unit), Access::Declaration);
            }
        }
        if let Some(section) = section {
            resolver.resolve_section(section, in_implementation);
        }
        let resolution = Arc::new(resolver.into_resolution());
        if self.is_cancelled.get() {
            return resolution;
        }
        cell.get_or_init(|| resolution).clone()
    }

    fn section_resolver(
        &self,
        unit: UnitKey,
        section: Option<&Section>,
        in_implementation: bool,
    ) -> Resolver<'_, 'w> {
        let position = section.map_or(TokenIndex(0), |section| section.span.start);
        let mut scope = self.unit_scope(unit, position);
        scope.in_implementation = in_implementation;
        Resolver::recording(
            self,
            scope,
            DeclarationRef::new(unit, DeclarationId(u32::MAX)),
        )
    }

    /// The parts of a unit in source order. Every token belongs to one of them at most.
    pub fn parts(&self, unit: UnitKey) -> Vec<Part> {
        let tree = self.tree(unit);
        let mut parts = Vec::new();
        if tree.interface.is_some() {
            parts.push(Part::Interface);
        }
        if let Some(section) = &tree.implementation {
            parts.push(Part::Implementation);
            parts.extend(
                section
                    .declarations
                    .iter()
                    .filter(|id| self.has_body(DeclarationRef::new(unit, **id)))
                    .map(|id| Part::Body(*id)),
            );
        }
        if tree.initialization.is_some() || tree.finalization.is_some() {
            parts.push(Part::Initialization);
        }
        parts
    }

    fn has_body(&self, declaration: DeclarationRef) -> bool {
        self.routine(declaration)
            .is_some_and(|routine| routine.body.is_some())
    }

    pub fn resolution(&self, unit: UnitKey, part: Part) -> Cancellable<Arc<Resolution>> {
        self.check_cancelled();
        let resolution = match part {
            Part::Interface => self.section_resolution(unit, false),
            Part::Implementation => self.section_resolution(unit, true),
            Part::Body(id) => self.body_resolution(unit, id),
            Part::Initialization => self.initialization_resolution(unit),
        };
        self.finish(resolution)
    }

    /// All references and types of a unit, in one piece per [`Part`].
    pub fn resolutions(&self, unit: UnitKey) -> Cancellable<Vec<Arc<Resolution>>> {
        self.parts(unit)
            .into_iter()
            .map(|part| self.resolution(unit, part))
            .collect()
    }

    pub fn part_at(&self, unit: UnitKey, token: TokenIndex) -> Option<Part> {
        let tree = self.tree(unit);
        let is_statement = |id: &Option<StatementId>| {
            id.and_then(|id| tree.statements.get(id))
                .is_some_and(|statement| statement.span.contains(token))
        };
        if is_statement(&tree.initialization) || is_statement(&tree.finalization) {
            return Some(Part::Initialization);
        }
        if let Some(interface) = &tree.interface
            && token < interface.span.end
        {
            return Some(Part::Interface);
        }
        let section = tree.implementation.as_ref()?;
        match declaration_at(&self.tree(unit).declarations, section, token) {
            Some(id) if self.has_body(DeclarationRef::new(unit, id)) => Some(Part::Body(id)),
            _ => Some(Part::Implementation),
        }
    }

    /// The references and types around a token.
    pub fn resolution_at(
        &self,
        unit: UnitKey,
        token: TokenIndex,
    ) -> Cancellable<Option<Arc<Resolution>>> {
        self.part_at(unit, token)
            .map(|part| self.resolution(unit, part))
            .transpose()
    }

    /// What the identifier at a token stands for. This includes the names of declarations.
    pub fn reference_at(&self, unit: UnitKey, token: TokenIndex) -> Cancellable<Option<Reference>> {
        let resolution = self.resolution_at(unit, token)?;
        Ok(resolution.and_then(|resolution| resolution.reference(token).copied()))
    }

    /// The token that contains an offset. Of two tokens which touch there an identifier wins.
    pub fn token_at(&self, unit: UnitKey, file: FileIndex, offset: u32) -> Option<TokenIndex> {
        let tree = self.tree(unit);
        let mut before = None;
        for (index, token) in tree.tokens.iter().enumerate() {
            if token.file != file || token.start == token.end {
                continue;
            }
            if token.start > offset {
                break;
            }
            let index = TokenIndex(index as u32);
            let is_word = matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword(_));
            if offset < token.end {
                return if is_word {
                    Some(index)
                } else {
                    before.or(Some(index))
                };
            }
            before = (offset == token.end && is_word).then_some(index);
        }
        before
    }

    // -----------------------------------------------------------------------------------------
    // Positions
    // -----------------------------------------------------------------------------------------

    /// What can be written in front of a token or in its place: the visible scopes, the expected
    /// type, the type before the dot and the call around it. Pass the token which the cursor is in,
    /// or else the next one.
    pub fn position(&self, unit: UnitKey, token: TokenIndex) -> Cancellable<Position> {
        self.check_cancelled();
        let tree = self.tree(unit);
        let previous = TokenIndex(token.0.saturating_sub(1));
        let part = match self.part_at(unit, token) {
            // Behind the last token of a routine that is being written.
            Some(Part::Implementation) => match self.part_at(unit, previous) {
                Some(Part::Body(id)) if !self.is_token(unit, previous, TokenKind::Semicolon) => {
                    Some(Part::Body(id))
                }
                _ => Some(Part::Implementation),
            },
            part => part,
        };
        let owner = DeclarationRef::new(unit, DeclarationId(u32::MAX));
        let mut resolver;
        match part {
            Some(Part::Body(id)) => {
                let scope = self.unit_scope(unit, token);
                resolver = Resolver::recording(self, scope, owner);
                resolver.probe = Some(Box::new(Probe::new(token)));
                resolver.resolve_declaration(id);
            }
            Some(Part::Initialization) => {
                resolver = self.statement_resolver(unit, owner);
                resolver.probe = Some(Box::new(Probe::new(token)));
                for statement in self.initialization(unit) {
                    resolver.resolve_statement(statement);
                }
            }
            _ => {
                let in_implementation = part == Some(Part::Implementation);
                let section = if in_implementation {
                    tree.implementation.as_ref()
                } else {
                    tree.interface.as_ref()
                };
                resolver = self.section_resolver(unit, section, in_implementation);
                resolver.probe = Some(Box::new(Probe::new(token)));
                let id = section.and_then(|section| {
                    declaration_at(&tree.declarations, section, token).or_else(|| {
                        if self.is_token(unit, previous, TokenKind::Semicolon) {
                            None
                        } else {
                            declaration_at(&tree.declarations, section, previous)
                        }
                    })
                });
                if let Some(id) = id {
                    resolver.resolve_declaration(id);
                }
            }
        }
        let mut outer = resolver.scope.clone();
        outer.position = token;
        let probe = resolver
            .probe
            .take()
            .map_or_else(|| Probe::new(token), |probe| *probe);
        self.finish(Position {
            scope: probe.scope.unwrap_or(outer),
            expected_types: probe.expected_types,
            receiver: probe.receiver,
            call: probe.call,
        })
    }

    fn is_token(&self, unit: UnitKey, token: TokenIndex, kind: TokenKind) -> bool {
        self.tree(unit)
            .token(token)
            .is_some_and(|token| token.kind == kind)
    }

    // -----------------------------------------------------------------------------------------
    // Related declarations
    // -----------------------------------------------------------------------------------------

    /// The body of a routine that is declared in a class, in the interface or with `forward`.
    pub fn body_of(&self, declaration: DeclarationRef) -> Option<DeclarationRef> {
        self.implementation(declaration.unit)
            .pairs
            .body_of(declaration.id)
            .map(|id| DeclarationRef::new(declaration.unit, id))
    }

    /// The body for a declaration, and the declaration for a body.
    pub fn counterpart(&self, declaration: DeclarationRef) -> Option<DeclarationRef> {
        self.body_of(declaration).or_else(|| {
            let main = self.main_declaration(declaration);
            (main != declaration).then_some(main)
        })
    }

    /// Whether two references mean the same declaration, which they can do even though the units are
    /// compiled in different projects.
    pub fn is_same_declaration(&self, left: DeclarationRef, right: DeclarationRef) -> bool {
        left == right || left.id == right.id && self.workspace.is_same_file(left.unit, right.unit)
    }

    /// The nearest method of an ancestor with the same name and parameters, whether or not it is
    /// overridden.
    pub fn inherited_method(&self, method: DeclarationRef) -> Option<DeclarationRef> {
        let method = self.main_declaration(method);
        let name = self.declaration(method)?.name;
        let owner = self.owner_of_routine(method)?;
        let mut result = None;
        let _ = self.visit_levels(&self.type_of_declaration(owner), None, &mut |level| {
            if level.distance == 0 {
                return Flow::Continue(());
            }
            let Some(info) = level.structure() else {
                return Flow::Continue(());
            };
            result = info
                .names
                .get(name)
                .iter()
                .map(|(_, id)| DeclarationRef::new(level.owner.unit, *id))
                .find(|other| self.has_same_parameters(*other, method));
            if result.is_some() {
                Flow::Break(())
            } else {
                Flow::Continue(())
            }
        });
        result
    }

    /// The methods of interfaces which a method of a class implements.
    pub fn implemented_methods(&self, method: DeclarationRef) -> Vec<DeclarationRef> {
        let method = self.main_declaration(method);
        let (Some(found), Some(owner)) = (self.declaration(method), self.owner_of_routine(method))
        else {
            return Vec::new();
        };
        let name = found.name;
        let mut interfaces: Vec<Type> = Vec::new();
        let _ = self.visit_levels(&self.type_of_declaration(owner), None, &mut |level| {
            if let Some(info) = level.structure() {
                interfaces.extend(
                    info.interfaces
                        .iter()
                        .map(|interface| interface.substitute(&level.environment)),
                );
            }
            Flow::Continue(())
        });
        let mut methods = Vec::new();
        for interface in interfaces {
            let _ = self.visit_levels(&interface, None, &mut |level| {
                if let Some(info) = level.structure() {
                    for (_, id) in info.names.get(name) {
                        let other = DeclarationRef::new(level.owner.unit, *id);
                        if self.has_same_parameters(other, method) && !methods.contains(&other) {
                            methods.push(other);
                        }
                    }
                }
                Flow::Continue(())
            });
        }
        methods
    }

    /// The types which a class, interface or record names behind `class(...)`, with the generic
    /// arguments written there.
    pub fn direct_ancestors(&self, declaration: DeclarationRef) -> Vec<Type> {
        match self.structure_info_of(&self.type_of_declaration(declaration)) {
            Some(info) => info
                .ancestors
                .iter()
                .chain(&info.interfaces)
                .cloned()
                .collect(),
            None => Vec::new(),
        }
    }

    /// The classes and interfaces that name one of the types as their ancestor.
    pub fn direct_descendants(
        &self,
        types: &[DeclarationRef],
        search: SearchScope,
    ) -> Cancellable<Vec<DeclarationRef>> {
        let names: Vec<Name> = types
            .iter()
            .filter_map(|ty| self.declaration(*ty))
            .map(|declaration| declaration.name)
            .collect();
        let units = self.workspace.units_containing(&names, search)?;
        let workspace = self.workspace;
        let found = workspace.parallel_map(&units, |unit| {
            let semantics = Semantics::new(workspace);
            let tree = semantics.tree(*unit);
            let mut found = Vec::new();
            for (id, declaration) in tree.declarations.iter() {
                let DeclarationKind::Type(ty) = &declaration.kind else {
                    continue;
                };
                let has_heritage = ty
                    .definition
                    .and_then(|definition| tree.types.get(definition))
                    .is_some_and(|node| {
                        matches!(&node.kind, TypeKind::Structure(structure)
                            if !structure.ancestors.is_empty())
                    });
                if !has_heritage {
                    continue;
                }
                let reference = DeclarationRef::new(*unit, id);
                let is_descendant = semantics
                    .direct_ancestors(reference)
                    .iter()
                    .filter_map(|ancestor| semantics.resolve_alias(ancestor).declaration())
                    .any(|ancestor| {
                        types
                            .iter()
                            .any(|ty| semantics.is_same_declaration(ancestor, *ty))
                    });
                if is_descendant {
                    found.push(reference);
                }
            }
            semantics.finish(found)
        })?;
        Ok(found.into_iter().flatten().collect())
    }

    /// Everything that descends from a type, directly or not.
    pub fn descendants(
        &self,
        declaration: DeclarationRef,
        search: SearchScope,
    ) -> Cancellable<Vec<DeclarationRef>> {
        let mut known: FxHashSet<DeclarationRef> = FxHashSet::from_iter([declaration]);
        let mut result = Vec::new();
        let mut generation = vec![declaration];
        while !generation.is_empty() {
            let next = self.direct_descendants(&generation, search)?;
            generation = next
                .into_iter()
                .filter(|descendant| known.insert(*descendant))
                .collect();
            result.extend_from_slice(&generation);
        }
        Ok(result)
    }

    /// The methods which override or implement a method.
    pub fn overriding_methods(
        &self,
        method: DeclarationRef,
        search: SearchScope,
    ) -> Cancellable<Vec<DeclarationRef>> {
        let method = self.main_declaration(method);
        let (Some(found), Some(owner)) = (self.declaration(method), self.owner_of_routine(method))
        else {
            return Ok(Vec::new());
        };
        let name = found.name;
        let mut methods = Vec::new();
        for descendant in self.descendants(owner, search)? {
            let Some(info) = self.structure_info_of(&self.type_of_declaration(descendant)) else {
                continue;
            };
            methods.extend(
                info.names
                    .get(name)
                    .iter()
                    .map(|(_, id)| DeclarationRef::new(descendant.unit, *id))
                    .filter(|other| self.has_same_parameters(*other, method)),
            );
        }
        self.finish(methods)
    }

    /// The original property and every `property Name;` that repeats it.
    pub fn related_properties(
        &self,
        property: DeclarationRef,
        search: SearchScope,
    ) -> Cancellable<Vec<DeclarationRef>> {
        let (typed, _) = self.full_property(property);
        let Some(found) = self.declaration(typed) else {
            return Ok(Vec::new());
        };
        let name = found.name;
        let mut properties = vec![typed];
        let mut push = |declaration: DeclarationRef| {
            if !properties.contains(&declaration) {
                properties.push(declaration);
            }
        };
        let mut current = property;
        for _ in 0..32 {
            match self.inherited_property(current) {
                Some((parent, _)) => {
                    push(parent);
                    current = parent;
                }
                None => break,
            }
        }
        if let Some(owner) = self.parent(typed) {
            push(typed);
            for descendant in self.descendants(owner, search)? {
                let Some(info) = self.structure_info_of(&self.type_of_declaration(descendant))
                else {
                    continue;
                };
                for (_, id) in info.names.get(name) {
                    let other = DeclarationRef::new(descendant.unit, *id);
                    if self
                        .declaration(other)
                        .is_some_and(|member| matches!(member.kind, DeclarationKind::Property(_)))
                    {
                        push(other);
                    }
                }
            }
        }
        self.finish(properties)
    }
}

/// The declaration of a section that contains a token.
fn declaration_at(
    declarations: &crate::syntax::ast::Arena<DeclarationId, crate::syntax::ast::Declaration>,
    section: &Section,
    token: TokenIndex,
) -> Option<DeclarationId> {
    let is_before = |id: &DeclarationId| {
        declarations
            .get(*id)
            .is_some_and(|declaration| declaration.span.start <= token)
    };
    let index = section.declarations.partition_point(is_before);
    let id = *section.declarations.get(index.checked_sub(1)?)?;
    declarations.get(id)?.span.contains(token).then_some(id)
}

// ---------------------------------------------------------------------------------------------
// Probes
// ---------------------------------------------------------------------------------------------

impl Resolver<'_, '_> {
    /// Remembers the scope if the position is inside of the span.
    pub(super) fn probe_scope(&mut self, span: TokenSpan) {
        if let Some(probe) = &mut self.probe
            && span.contains(probe.token)
        {
            let mut scope = self.scope.clone();
            scope.position = probe.token;
            probe.scope = Some(scope);
        }
    }

    /// Like [`Self::probe_scope`], and also for a position behind the last token.
    pub(super) fn probe_open_scope(&mut self, span: TokenSpan) {
        if let Some(probe) = &mut self.probe
            && probe.touches(span)
        {
            let mut scope = self.scope.clone();
            scope.position = probe.token;
            probe.scope = Some(scope);
        }
    }

    pub(super) fn probe_expected(
        &mut self,
        span: TokenSpan,
        types: impl IntoIterator<Item = Type>,
    ) {
        if let Some(probe) = &mut self.probe
            && probe.touches(span)
        {
            probe.expected_types.clear();
            for ty in types {
                if !ty.is_unknown() && !probe.expected_types.contains(&ty) {
                    probe.expected_types.push(ty);
                }
            }
        }
    }

    pub(super) fn probe_receiver(
        &mut self,
        name_token: TokenIndex,
        receiver: impl FnOnce() -> Receiver,
    ) {
        if let Some(probe) = &mut self.probe
            && probe.token == name_token
        {
            probe.receiver = Some(receiver());
        }
    }

    pub(super) fn probe_call(&mut self, call: Call) {
        if let Some(probe) = &mut self.probe {
            probe.call = Some(call);
        }
    }
}
