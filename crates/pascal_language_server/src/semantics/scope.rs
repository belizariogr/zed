//! What is visible at a position.

use smallvec::SmallVec;

use super::{
    Semantics,
    builtins::{self, Builtin},
    types::{DeclarationRef, Environment, Type},
    units::collect_section,
};
use crate::{
    syntax::{
        Name, ParsedUnit,
        ast::{
            DeclarationId, DeclarationKind, ModeSwitches, ProcedureDeclaration, ProcedureKind,
            TypeKind,
        },
        token::TokenIndex,
    },
    workspace::UnitKey,
};

/// The scopes around a position. Hold it only as long as the [`Semantics`] it came from.
#[derive(Clone, Debug)]
pub struct Scope {
    pub(super) unit: UnitKey,
    pub(super) position: TokenIndex,
    pub(super) in_implementation: bool,
    /// From the outermost to the innermost.
    pub(super) frames: Vec<Frame>,
    /// The type whose definition or heritage is being resolved: its name does not mean itself.
    pub(super) skipped: Option<DeclarationId>,
}

#[derive(Clone, Debug)]
pub(super) enum Frame {
    /// The parameters of a generic type or routine.
    TypeParameters(DeclarationRef),
    /// `procedure TFoo<U>.Bar` where the class was declared as `TFoo<T>`.
    RenamedParameters(Vec<(Name, DeclarationRef)>),
    /// The members of a class around a method or a member declaration.
    Structure(Type),
    /// The class of a method which could not be found.
    UnknownStructure,
    Routine(RoutineFrame),
    /// Variables declared by statements.
    Block(Vec<(Name, DeclarationId)>),
    With(Type),
}

#[derive(Clone, Debug)]
pub(super) struct RoutineFrame {
    /// The routine with the body.
    pub declaration: DeclarationRef,
    /// Parameters and local declarations in source order.
    pub names: Vec<(Name, DeclarationId)>,
    /// The type of `Self`.
    pub instance: Option<Type>,
    pub is_function: bool,
}

/// Something that can be written at a position.
#[derive(Clone, Debug)]
pub struct Symbol {
    /// Empty for units: see [`SymbolOrigin::Unit`].
    pub name: Name,
    pub kind: SymbolKind,
    pub origin: SymbolOrigin,
    /// What the type of the declaration has to be substituted with, for members of generics.
    pub environment: Environment,
    /// Grows with the distance of the scope or, among members, of the ancestor.
    pub distance: usize,
}

#[derive(Clone, Copy, Debug)]
pub enum SymbolKind {
    Declaration(DeclarationRef),
    /// The unit can be missing.
    Unit(Option<UnitKey>),
    Builtin(&'static Builtin),
    /// `Result` of the function.
    Result(DeclarationRef),
    SelfInstance,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SymbolOrigin {
    /// Parameters, local variables, inline variables.
    Local,
    /// A member of the subject of a `with` statement.
    With,
    /// A member of the class around the position.
    Member,
    /// Declared in the unit itself.
    OwnUnit,
    /// The name of a unit in a `uses` clause.
    Unit,
    /// Declared in a used unit.
    UsedUnit,
    /// Known to the compiler, or in a unit which every unit uses.
    System,
}

impl Scope {
    pub fn unit(&self) -> UnitKey {
        self.unit
    }

    pub fn position(&self) -> TokenIndex {
        self.position
    }

    /// The types around the position from the innermost to the outermost.
    pub fn enclosing_types(&self) -> impl Iterator<Item = &Type> {
        self.frames.iter().rev().filter_map(|frame| match frame {
            Frame::Structure(ty) => Some(ty),
            _ => None,
        })
    }

    /// The routines around the position from the innermost to the outermost.
    pub fn enclosing_routines(&self) -> impl Iterator<Item = DeclarationRef> {
        self.frames.iter().rev().filter_map(|frame| match frame {
            Frame::Routine(routine) => Some(routine.declaration),
            _ => None,
        })
    }

    /// The type of `Self`.
    pub fn instance_type(&self) -> Option<&Type> {
        self.frames.iter().rev().find_map(|frame| match frame {
            Frame::Routine(routine) => routine.instance.as_ref(),
            _ => None,
        })
    }

    pub(super) fn routines(&self) -> impl Iterator<Item = &RoutineFrame> {
        self.frames.iter().rev().filter_map(|frame| match frame {
            Frame::Routine(routine) => Some(routine),
            _ => None,
        })
    }
}

impl<'w> Semantics<'w> {
    pub(super) fn unit_scope(&self, unit: UnitKey, position: TokenIndex) -> Scope {
        let tree = self.interface_tree(unit);
        // The interface tree ends with the interface section, so a later position is behind it.
        let in_implementation = match (&tree.interface, &tree.implementation) {
            (None, _) => true,
            (Some(_), Some(implementation)) => position >= implementation.span.start,
            (Some(interface), None) => position > interface.span.end,
        };
        Scope {
            unit,
            position,
            in_implementation,
            frames: Vec::new(),
            skipped: None,
        }
    }

    pub(super) fn switches(&self, scope: &Scope) -> ModeSwitches {
        self.tree_at(scope).switches_at(scope.position).switches
    }

    pub(super) fn tree_at(&self, scope: &Scope) -> &ParsedUnit {
        if scope.in_implementation {
            self.tree(scope.unit)
        } else {
            self.interface_tree(scope.unit)
        }
    }

    /// The scope in which the parts of a declaration are resolved. For a type this includes its own
    /// parameters, but not its members.
    pub(super) fn scope_of(&self, declaration: DeclarationRef) -> Scope {
        let position = self
            .declaration(declaration)
            .map_or(TokenIndex(0), |found| found.name_token);
        let mut scope = self.unit_scope(declaration.unit, position);
        scope.in_implementation = self.is_in_implementation(declaration);
        scope.skipped = Some(declaration.id);
        self.push_parents(&mut scope, declaration, 0);
        if let Some(routine) = self.routine(declaration)
            && !routine.qualifier.is_empty()
            && let Some(owner) = self.owner_of_routine(declaration)
            && self.parent(declaration).is_none()
        {
            self.push_owner(&mut scope, owner, routine);
        }
        self.push_type_parameters(&mut scope, declaration);
        scope
    }

    fn push_parents(&self, scope: &mut Scope, declaration: DeclarationRef, depth: usize) {
        let Some(parent) = self.parent(declaration) else {
            return;
        };
        if depth > 64 {
            return;
        }
        self.push_parents(scope, parent, depth + 1);
        match self.declaration(parent).map(|parent| &parent.kind) {
            Some(DeclarationKind::Type(_)) => self.push_structure(scope, parent),
            Some(DeclarationKind::Procedure(_)) => self.push_routine(scope, parent),
            _ => {}
        }
    }

    pub(super) fn push_type_parameters(&self, scope: &mut Scope, declaration: DeclarationRef) {
        if !self.type_parameters(declaration).is_empty() {
            scope.frames.push(Frame::TypeParameters(declaration));
        }
    }

    /// Opens a class or record for its members.
    pub(super) fn push_structure(&self, scope: &mut Scope, declaration: DeclarationRef) {
        self.push_type_parameters(scope, declaration);
        if self.is_structure(declaration) {
            scope
                .frames
                .push(Frame::Structure(self.type_of_declaration(declaration)));
        }
    }

    /// Opens a routine: the class it belongs to, its parameters and local declarations. The body of
    /// a method is not inside of the class, so this looks for it.
    pub(super) fn push_routine(&self, scope: &mut Scope, declaration: DeclarationRef) {
        let Some(routine) = self.routine(declaration) else {
            return;
        };
        let mut main = None;
        if self.is_in_implementation(declaration) {
            let pairs = &self.implementation(declaration.unit).pairs;
            main = pairs
                .declaration_of(declaration.id)
                .map(|id| DeclarationRef::new(declaration.unit, id));
            if !routine.qualifier.is_empty() {
                match pairs.owner_of(declaration.id) {
                    Some(owner) => {
                        let owner = DeclarationRef::new(declaration.unit, owner);
                        self.push_owner(scope, owner, routine);
                    }
                    None => scope.frames.push(Frame::UnknownStructure),
                }
            }
        }

        self.push_type_parameters(scope, declaration);
        let mut names = Vec::new();
        let tree = self.tree_of(declaration);
        let mut parameters = routine.parameters.as_slice();
        // Delphi allows leaving out the parameters in the header of the body.
        if parameters.is_empty()
            && let Some(main) = main.and_then(|main| self.routine(main))
        {
            parameters = &main.parameters;
        }
        for id in parameters.iter().chain(&routine.result_name) {
            if let Some(parameter) = tree.declarations.get(*id) {
                names.push((parameter.name, *id));
            }
        }
        if let Some(body) = &routine.body {
            let pairs = &self.implementation(declaration.unit).pairs;
            collect_section(tree, &body.declarations, &mut names, &mut Vec::new());
            names.retain(|(_, id)| pairs.declaration_of(*id).is_none());
        }
        let main_routine = main.and_then(|main| self.routine(main)).unwrap_or(routine);
        let is_function = main_routine.result.is_some() || routine.result.is_some();
        let instance = self.instance_of(scope, main_routine);
        scope.frames.push(Frame::Routine(RoutineFrame {
            declaration,
            names,
            instance,
            is_function,
        }));
    }

    /// The type of `Self` in a routine directly inside of the innermost structure of the scope.
    fn instance_of(&self, scope: &Scope, routine: &ProcedureDeclaration) -> Option<Type> {
        let Some(Frame::Structure(owner)) = scope.frames.iter().rev().find(|frame| {
            !matches!(
                frame,
                Frame::TypeParameters(_) | Frame::RenamedParameters(_)
            )
        }) else {
            return None;
        };
        if routine.kind == ProcedureKind::Operator
            || routine.is_class_member && routine.has_directive("static")
        {
            return None;
        }
        let info = self.structure_info_of(owner)?;
        let ty = match &info.helper_for {
            Some(extended) => extended.clone(),
            None => owner.clone(),
        };
        Some(if routine.is_class_member {
            Type::class_reference(ty)
        } else {
            ty
        })
    }

    fn push_owner(&self, scope: &mut Scope, owner: DeclarationRef, routine: &ProcedureDeclaration) {
        let mut chain: SmallVec<[DeclarationRef; 2]> = SmallVec::new();
        let mut current = Some(owner);
        while let Some(declaration) = current
            && chain.len() < 32
        {
            chain.push(declaration);
            current = self.parent(declaration);
        }
        for declaration in chain.iter().rev() {
            self.push_structure(scope, *declaration);
        }

        let tree = self.tree(owner.unit);
        let mut renamed = Vec::new();
        for (segment, declaration) in routine.qualifier.iter().rev().zip(&chain) {
            let parameters = self.type_parameters(*declaration);
            for (argument, parameter) in segment.arguments.iter().zip(parameters) {
                if let Some(TypeKind::Named(name)) =
                    tree.types.get(*argument).map(|node| &node.kind)
                    && let [name] = name.as_slice()
                    && tree
                        .declarations
                        .get(*parameter)
                        .is_some_and(|parameter| parameter.name != name.name)
                {
                    let parameter = DeclarationRef::new(owner.unit, *parameter);
                    renamed.push((name.name, parameter));
                }
            }
        }
        if !renamed.is_empty() {
            scope.frames.push(Frame::RenamedParameters(renamed));
        }
    }

    /// Everything that can be named at a position, from the nearest scope to the farthest. A symbol
    /// can be hidden by another one with the same name that comes earlier; routines with the
    /// directive `overload` are not. Names of used units come as a whole, such as `System.SysUtils`.
    pub fn visible_symbols(&self, scope: &Scope) -> crate::workspace::Cancellable<Vec<Symbol>> {
        let (mut symbols, distance) = self.scoped_symbols(scope);
        self.visible_unit_symbols(scope, distance + 1, &mut symbols);
        self.finish(symbols)
    }

    /// The beginning of [`Self::visible_symbols`]: what is declared around the position and in the
    /// unit itself. The interfaces of [`Self::searched_units`] and the builtins follow.
    pub fn near_symbols(&self, scope: &Scope) -> crate::workspace::Cancellable<Vec<Symbol>> {
        let (mut symbols, distance) = self.scoped_symbols(scope);
        self.own_unit_symbols(scope, distance + 1, &mut symbols);
        self.finish(symbols)
    }

    /// The units whose interfaces are searched after the own unit, the first one first.
    pub fn searched_units(&self, scope: &Scope) -> Vec<(UnitKey, SymbolOrigin)> {
        let interface = self.interface(scope.unit);
        let implementation = scope
            .in_implementation
            .then(|| &self.implementation(scope.unit).uses);
        let mut units: Vec<(UnitKey, SymbolOrigin)> = Vec::new();
        for used in implementation
            .into_iter()
            .chain([&interface.uses])
            .flat_map(|uses| uses.iter().rev())
        {
            units.extend(used.unit.map(|unit| (unit, SymbolOrigin::UsedUnit)));
        }
        units.extend(
            interface
                .implicit
                .iter()
                .rev()
                .map(|unit| (*unit, SymbolOrigin::System)),
        );
        let mut seen = rustc_hash::FxHashSet::default();
        units.retain(|(unit, _)| seen.insert(*unit));
        units
    }

    fn scoped_symbols(&self, scope: &Scope) -> (Vec<Symbol>, usize) {
        let mut symbols = Vec::new();
        let mut distance = 0;
        let tree = self.tree_at(scope);
        let is_declared = |id: DeclarationId| {
            tree.declarations
                .get(id)
                .is_some_and(|declaration| declaration.name_token < scope.position)
        };
        let local = |name: Name, id: DeclarationId, distance: usize| Symbol {
            name,
            kind: SymbolKind::Declaration(DeclarationRef::new(scope.unit, id)),
            origin: SymbolOrigin::Local,
            environment: Environment::EMPTY,
            distance,
        };
        for frame in scope.frames.iter().rev() {
            distance += 1;
            match frame {
                Frame::TypeParameters(owner) => {
                    for &id in self.type_parameters(*owner) {
                        if let Some(parameter) = tree.declarations.get(id) {
                            symbols.push(local(parameter.name, id, distance));
                        }
                    }
                }
                Frame::RenamedParameters(names) => {
                    symbols.extend(
                        names
                            .iter()
                            .map(|(name, parameter)| local(*name, parameter.id, distance)),
                    );
                }
                Frame::UnknownStructure => {}
                Frame::Block(names) => {
                    symbols.extend(
                        names
                            .iter()
                            .rev()
                            .map(|(name, id)| local(*name, *id, distance)),
                    );
                }
                Frame::Routine(routine) => {
                    symbols.extend(
                        routine
                            .names
                            .iter()
                            .rev()
                            .filter(|(name, id)| !name.is_empty() && is_declared(*id))
                            .map(|(name, id)| local(*name, *id, distance)),
                    );
                    if routine.is_function {
                        symbols.push(Symbol {
                            name: crate::syntax::names::RESULT,
                            kind: SymbolKind::Result(self.main_declaration(routine.declaration)),
                            origin: SymbolOrigin::Local,
                            environment: Environment::EMPTY,
                            distance,
                        });
                    }
                    if routine.instance.is_some() {
                        symbols.push(Symbol {
                            name: crate::syntax::names::SELF,
                            kind: SymbolKind::SelfInstance,
                            origin: SymbolOrigin::Local,
                            environment: Environment::EMPTY,
                            distance,
                        });
                    }
                }
                Frame::With(ty) | Frame::Structure(ty) => {
                    let origin = match frame {
                        Frame::With(_) => SymbolOrigin::With,
                        _ => SymbolOrigin::Member,
                    };
                    let members = self.collect_members(ty, scope);
                    let deepest = members.iter().map(|member| member.distance).max();
                    symbols.extend(members.into_iter().map(|member| Symbol {
                        name: member.name,
                        kind: SymbolKind::Declaration(member.declaration),
                        origin,
                        environment: member.environment,
                        distance: distance + member.distance,
                    }));
                    distance += deepest.unwrap_or(0);
                }
            }
        }
        (symbols, distance)
    }

    fn own_unit_symbols(&self, scope: &Scope, distance: usize, symbols: &mut Vec<Symbol>) {
        let tree = self.tree_at(scope);
        let mut own_names = Vec::new();
        if scope.in_implementation {
            own_names.push(&self.implementation(scope.unit).names);
        }
        own_names.push(&self.interface(scope.unit).names.names);
        for names in own_names {
            symbols.extend(
                names
                    .iter()
                    .filter(|(_, id)| {
                        tree.declarations
                            .get(*id)
                            .is_some_and(|declaration| declaration.name_token < scope.position)
                    })
                    .map(|(name, id)| Symbol {
                        name,
                        kind: SymbolKind::Declaration(DeclarationRef::new(scope.unit, id)),
                        origin: SymbolOrigin::OwnUnit,
                        environment: Environment::EMPTY,
                        distance,
                    }),
            );
        }
    }

    fn visible_unit_symbols(&self, scope: &Scope, start: usize, symbols: &mut Vec<Symbol>) {
        self.own_unit_symbols(scope, start, symbols);
        let mut distance = start + 1;
        let interface = self.interface(scope.unit);
        let mut uses = Vec::new();
        if scope.in_implementation {
            uses.push(&self.implementation(scope.unit).uses);
        }
        uses.push(&interface.uses);
        let mut seen = rustc_hash::FxHashSet::default();
        let mut add_unit = |unit: UnitKey, origin, distance| {
            if !seen.insert(unit) || self.check_cancelled() {
                return;
            }
            symbols.extend(
                self.interface(unit)
                    .names
                    .names
                    .iter()
                    .map(|(name, id)| Symbol {
                        name,
                        kind: SymbolKind::Declaration(DeclarationRef::new(unit, id)),
                        origin,
                        environment: Environment::EMPTY,
                        distance,
                    }),
            );
        };
        for used in uses.iter().flat_map(|uses| uses.iter().rev()) {
            distance += 1;
            if let Some(unit) = used.unit {
                add_unit(unit, SymbolOrigin::UsedUnit, distance);
            }
        }
        for unit in interface.implicit.iter().rev() {
            distance += 1;
            add_unit(*unit, SymbolOrigin::System, distance);
        }
        for used in uses.iter().flat_map(|uses| uses.iter().rev()) {
            symbols.push(Symbol {
                name: Name::new(
                    &used
                        .parts
                        .iter()
                        .map(|part| part.as_str())
                        .collect::<Vec<_>>()
                        .join("."),
                ),
                kind: SymbolKind::Unit(used.unit),
                origin: SymbolOrigin::Unit,
                environment: Environment::EMPTY,
                distance: start + 1,
            });
        }
        distance += 1;
        symbols.extend(builtins::all().map(|builtin| Symbol {
            name: Name::new(builtin.name),
            kind: SymbolKind::Builtin(builtin),
            origin: SymbolOrigin::System,
            environment: Environment::EMPTY,
            distance,
        }));
    }
}
