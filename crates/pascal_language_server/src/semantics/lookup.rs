//! Finds what a name stands for: walks from the nearest scope to the farthest.

use std::{ops::ControlFlow, rc::Rc};

use smallvec::SmallVec;

use super::{
    Semantics,
    builtins::{self, Builtin},
    queries::Receiver,
    scope::{Frame, RoutineFrame, Scope},
    types::{DeclarationRef, Environment, Type},
    units::Used,
};
use crate::{
    syntax::{
        Name,
        ast::{DeclarationKind, ModeSwitches},
        names,
    },
    workspace::UnitKey,
};

/// Declarations with one name in one scope, in source order. More than one are overloaded routines,
/// or a class with its forward declaration.
#[derive(Clone, Debug, Default)]
pub(super) struct Group {
    pub items: SmallVec<[DeclarationRef; 2]>,
    /// Applies to the types of the declarations.
    pub environment: Environment,
    /// For members: the type in front of the dot, the subject of `with`, or the class around the
    /// method.
    pub receiver: Option<Type>,
}

/// One or more parts of the dotted name of a unit in a `uses` clause.
#[derive(Clone, Debug)]
pub(super) struct UnitPath {
    pub parts: SmallVec<[Name; 2]>,
    /// Set when the parts are the whole name of a unit.
    pub unit: Option<Option<UnitKey>>,
}

impl UnitPath {
    /// What stands in front of the next dot.
    pub fn receiver(&self) -> Receiver {
        match self.unit {
            Some(unit) => Receiver::Unit(unit),
            None => Receiver::Namespace(self.parts.to_vec()),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) enum Found {
    Group(Group),
    /// `Result` of a function.
    Result(DeclarationRef),
    SelfInstance(Type),
    Unit(UnitPath),
    Builtin(&'static Builtin),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Filter {
    Any,
    /// Where only a type can be written, variables and routines with the same name do not matter.
    Types,
}

/// Whether to respect the order of declarations and their visibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Rules {
    Strict,
    /// Finds what the user probably means when nothing is found otherwise.
    Lenient,
}

pub(super) type Flow = ControlFlow<()>;
pub(super) type Visitor<'v> = dyn FnMut(Found) -> Flow + 'v;

impl<'w> Semantics<'w> {
    pub(super) fn accepts(&self, filter: Filter, declaration: DeclarationRef) -> bool {
        filter == Filter::Any
            || self.declaration(declaration).is_some_and(|declaration| {
                matches!(
                    declaration.kind,
                    DeclarationKind::Type(_) | DeclarationKind::TypeParameter(_)
                )
            })
    }

    /// Calls the visitor with everything called `name`, the nearest first, until it breaks.
    pub(super) fn visit_scope(
        &self,
        scope: &Scope,
        name: Name,
        filter: Filter,
        rules: Rules,
        visitor: &mut Visitor,
    ) -> Flow {
        if name.is_empty() {
            return Flow::Continue(());
        }
        for frame in scope.frames.iter().rev() {
            self.visit_frame(scope, frame, name, filter, rules, visitor)?;
        }
        self.visit_unit_level(scope, name, filter, rules, visitor)
    }

    fn visit_frame(
        &self,
        scope: &Scope,
        frame: &Frame,
        name: Name,
        filter: Filter,
        rules: Rules,
        visitor: &mut Visitor,
    ) -> Flow {
        match frame {
            Frame::Block(names) => {
                if filter == Filter::Any
                    && let Some((_, id)) = names.iter().rev().find(|(known, _)| *known == name)
                {
                    let declaration = DeclarationRef::new(scope.unit, *id);
                    return visitor(Found::Group(Group::of(declaration)));
                }
                Flow::Continue(())
            }
            Frame::TypeParameters(owner) => {
                let tree = self.tree_of(*owner);
                let parameter = self.type_parameters(*owner).iter().find(|id| {
                    tree.declarations
                        .get(**id)
                        .is_some_and(|parameter| parameter.name == name)
                });
                match parameter {
                    Some(id) => {
                        let declaration = DeclarationRef::new(owner.unit, *id);
                        visitor(Found::Group(Group::of(declaration)))
                    }
                    None => Flow::Continue(()),
                }
            }
            Frame::RenamedParameters(names) => {
                match names.iter().find(|(known, _)| *known == name) {
                    Some((_, declaration)) => visitor(Found::Group(Group::of(*declaration))),
                    None => Flow::Continue(()),
                }
            }
            Frame::Routine(routine) => {
                self.visit_routine(scope, routine, name, filter, rules, visitor)
            }
            Frame::Structure(ty) | Frame::With(ty) => {
                self.visit_members(ty, name, filter, rules, scope, &mut |group| {
                    visitor(Found::Group(group))
                })
            }
            Frame::UnknownStructure => Flow::Continue(()),
        }
    }

    fn visit_routine(
        &self,
        scope: &Scope,
        routine: &RoutineFrame,
        name: Name,
        filter: Filter,
        rules: Rules,
        visitor: &mut Visitor,
    ) -> Flow {
        let unit = routine.declaration.unit;
        let items: SmallVec<[DeclarationRef; 2]> = routine
            .names
            .iter()
            .filter(|(known, _)| *known == name)
            .map(|(_, id)| DeclarationRef::new(unit, *id))
            .filter(|declaration| {
                self.is_declared(scope, *declaration, rules) && self.accepts(filter, *declaration)
            })
            .collect();
        if !items.is_empty() {
            visitor(Found::Group(Group {
                items,
                ..Group::default()
            }))?;
        }
        if filter == Filter::Types {
            return Flow::Continue(());
        }
        if name == names::RESULT
            && routine.is_function
            && self.switches(scope).contains(ModeSwitches::RESULT)
        {
            visitor(Found::Result(routine.declaration))?;
        }
        if name == names::SELF
            && let Some(instance) = &routine.instance
        {
            visitor(Found::SelfInstance(instance.clone()))?;
        }
        Flow::Continue(())
    }

    /// Whether a declaration of the own unit is visible at the position.
    fn is_declared(&self, scope: &Scope, declaration: DeclarationRef, rules: Rules) -> bool {
        if scope.skipped == Some(declaration.id) {
            return false;
        }
        if rules == Rules::Lenient {
            return true;
        }
        let Some(found) = self.tree_at(scope).declarations.get(declaration.id) else {
            return false;
        };
        found.name_token < scope.position
            && !(matches!(
                found.kind,
                DeclarationKind::Variable(_) | DeclarationKind::Constant(_)
            ) && found.span.contains(scope.position))
    }

    fn visit_unit_level(
        &self,
        scope: &Scope,
        name: Name,
        filter: Filter,
        rules: Rules,
        visitor: &mut Visitor,
    ) -> Flow {
        let interface = self.interface(scope.unit);
        let visit_own = |entries: &[(Name, crate::syntax::ast::DeclarationId)],
                         visitor: &mut Visitor| {
            let items: SmallVec<[DeclarationRef; 2]> = entries
                .iter()
                .map(|(_, id)| DeclarationRef::new(scope.unit, *id))
                .filter(|declaration| {
                    self.is_declared(scope, *declaration, rules)
                        && self.accepts(filter, *declaration)
                })
                .collect();
            if items.is_empty() {
                Flow::Continue(())
            } else {
                visitor(Found::Group(Group {
                    items,
                    ..Group::default()
                }))
            }
        };

        if scope.in_implementation {
            let implementation = self.implementation(scope.unit);
            visit_own(implementation.names.get(name), visitor)?;
            visit_own(interface.names.names.get(name), visitor)?;
            self.visit_used(scope, true, &implementation.uses, name, filter, visitor)?;
        } else {
            visit_own(interface.names.names.get(name), visitor)?;
        }
        self.visit_used(scope, false, &interface.uses, name, filter, visitor)?;

        if let Some(path) = self.implicit_unit_path(scope, &[name]) {
            visitor(Found::Unit(path))?;
        }
        for unit in interface.implicit.iter().rev() {
            self.visit_interface(*unit, name, filter, visitor)?;
        }
        match builtins::builtin(name) {
            Some(builtin) if filter == Filter::Any || builtin.is_type() => {
                visitor(Found::Builtin(builtin))
            }
            _ => Flow::Continue(()),
        }
    }

    pub(super) fn visit_interface(
        &self,
        unit: UnitKey,
        name: Name,
        filter: Filter,
        visitor: &mut Visitor,
    ) -> Flow {
        let group = self.interface_group(unit, name);
        self.visit_filtered(&group, filter, visitor)
    }

    fn visit_filtered(&self, group: &Group, filter: Filter, visitor: &mut Visitor) -> Flow {
        let items: SmallVec<[DeclarationRef; 2]> = group
            .items
            .iter()
            .copied()
            .filter(|declaration| self.accepts(filter, *declaration))
            .collect();
        if items.is_empty() {
            return Flow::Continue(());
        }
        visitor(Found::Group(Group {
            items,
            ..Group::default()
        }))
    }

    fn interface_group(&self, unit: UnitKey, name: Name) -> Group {
        Group {
            items: self
                .interface(unit)
                .names
                .names
                .get(name)
                .iter()
                .map(|(_, id)| DeclarationRef::new(unit, *id))
                .collect(),
            ..Group::default()
        }
    }

    /// The names of the units hide everything the units declare.
    fn visit_used(
        &self,
        scope: &Scope,
        in_implementation: bool,
        uses: &[Used],
        name: Name,
        filter: Filter,
        visitor: &mut Visitor,
    ) -> Flow {
        if let Some(path) = self.used_unit_path(uses, &[name]) {
            visitor(Found::Unit(self.or_implicit(scope, path)))?;
        }
        let key = (scope.unit, in_implementation, name);
        let cached = self.used_groups.borrow().get(&key).cloned();
        let groups = cached.unwrap_or_else(|| {
            let groups: Rc<[Group]> = uses
                .iter()
                .rev()
                .filter_map(|used| used.unit)
                .map(|unit| self.interface_group(unit, name))
                .filter(|group| !group.items.is_empty())
                .collect();
            self.used_groups.borrow_mut().insert(key, groups.clone());
            groups
        });
        for group in groups.iter() {
            self.visit_filtered(group, filter, visitor)?;
        }
        Flow::Continue(())
    }

    /// The unit whose name starts with the parts, as far as it is visible in the scope.
    pub(super) fn unit_path(&self, scope: &Scope, parts: &[Name]) -> Option<UnitPath> {
        if scope.in_implementation
            && let Some(path) = self.used_unit_path(&self.implementation(scope.unit).uses, parts)
        {
            return Some(self.or_implicit(scope, path));
        }
        self.used_unit_path(&self.interface(scope.unit).uses, parts)
            .map(|path| self.or_implicit(scope, path))
            .or_else(|| self.implicit_unit_path(scope, parts))
    }

    fn or_implicit(&self, scope: &Scope, path: UnitPath) -> UnitPath {
        if path.unit.is_some() {
            return path;
        }
        self.implicit_unit_path(scope, &path.parts)
            .filter(|found| found.unit.is_some())
            .unwrap_or(path)
    }

    fn used_unit_path(&self, uses: &[Used], parts: &[Name]) -> Option<UnitPath> {
        let path = |unit| {
            Some(UnitPath {
                parts: parts.into(),
                unit,
            })
        };
        if let Some(used) = uses
            .iter()
            .rev()
            .find(|used| used.parts.as_slice() == parts)
        {
            return path(Some(used.unit));
        }
        if uses.iter().any(|used| used.parts.starts_with(parts)) {
            return path(None);
        }
        // `uses SysUtils` can lead to a unit whose full name is `System.SysUtils`, which is a valid
        // qualifier too.
        if parts.len() > 1 {
            let last = parts.last()?;
            for used in uses
                .iter()
                .rev()
                .filter(|used| used.parts.last() == Some(last))
            {
                if let Some(unit) = used.unit
                    && self.own_name(unit).as_slice() == parts
                {
                    return path(Some(used.unit));
                }
            }
        }
        None
    }

    fn implicit_unit_path(&self, scope: &Scope, parts: &[Name]) -> Option<UnitPath> {
        let own = self.own_name(scope.unit);
        if own.as_slice() == parts {
            return Some(UnitPath {
                parts: parts.into(),
                unit: Some(Some(scope.unit)),
            });
        }
        let implicit = self
            .interface(scope.unit)
            .implicit
            .iter()
            .rev()
            .find(|unit| {
                let name = self.own_name(**unit);
                name.as_slice() == parts || name.last() == parts.first() && parts.len() == 1
            });
        if let Some(unit) = implicit {
            return Some(UnitPath {
                parts: parts.into(),
                unit: Some(Some(*unit)),
            });
        }
        own.starts_with(parts).then(|| UnitPath {
            parts: parts.into(),
            unit: None,
        })
    }

    /// The parts of the name in the header of a unit.
    pub(super) fn own_name(&self, unit: UnitKey) -> SmallVec<[Name; 2]> {
        let tree = self.interface_tree(unit);
        match &tree.name {
            Some(name) => name
                .parts
                .iter()
                .filter_map(|part| tree.token(*part))
                .map(|token| token.name)
                .collect(),
            None => SmallVec::new(),
        }
    }
}

impl Group {
    pub fn of(declaration: DeclarationRef) -> Self {
        Self {
            items: SmallVec::from_slice(&[declaration]),
            ..Self::default()
        }
    }
}
