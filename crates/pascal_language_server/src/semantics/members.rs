//! Members of types: ancestors, helpers and visibility.

use std::ops::ControlFlow;

use smallvec::SmallVec;

use super::{
    Semantics,
    lookup::{Filter, Flow, Group, Rules},
    scope::{Frame, Scope},
    types::{DeclarationRef, Environment, Type, TypeRef},
    units::StructureInfo,
};
use crate::{
    syntax::{
        Name,
        ast::{DeclarationId, DeclarationKind, ModeSwitches, StructureKind, TypeKind, Visibility},
    },
    workspace::UnitKey,
};

/// One class of a chain of ancestors.
pub(super) struct Level<'a> {
    /// The declaration of the type, or the variable with the type when that has no name.
    pub owner: DeclarationRef,
    pub names: LevelNames<'a>,
    pub environment: Environment,
    /// 0 for the type itself.
    pub distance: usize,
}

pub(super) enum LevelNames<'a> {
    Structure(&'a StructureInfo),
    Enumeration(&'a [DeclarationId]),
}

impl Level<'_> {
    pub fn structure(&self) -> Option<&StructureInfo> {
        match self.names {
            LevelNames::Structure(info) => Some(info),
            LevelNames::Enumeration(_) => None,
        }
    }
}

/// A member of a type for completion.
#[derive(Clone, Debug)]
pub struct Member {
    pub name: Name,
    pub declaration: DeclarationRef,
    pub environment: Environment,
    /// 0 for members of the type itself, 1 for those of its ancestor, ...
    pub distance: usize,
}

const MAX_ANCESTORS: usize = 200;

impl<'w> Semantics<'w> {
    /// Calls the visitor with the structures in which the members of a type are declared, in the
    /// order in which they are searched: the active helper of a class and the ancestors of the
    /// helper, the class, the helper of its ancestor, the ancestor, ... Returns false when there may
    /// be more members, because something could not be resolved.
    pub(super) fn visit_levels(
        &self,
        ty: &Type,
        scope: Option<&Scope>,
        visitor: &mut dyn FnMut(Level) -> Flow,
    ) -> ControlFlow<(), bool> {
        self.visit_levels_from(ty, scope, true, 0, visitor)
    }

    fn visit_levels_from(
        &self,
        ty: &Type,
        scope: Option<&Scope>,
        with_helpers: bool,
        depth: usize,
        visitor: &mut dyn FnMut(Level) -> Flow,
    ) -> ControlFlow<(), bool> {
        if depth > 8 {
            return ControlFlow::Continue(false);
        }
        if with_helpers && let Some(scope) = scope {
            self.visit_helpers(ty, scope, 0, visitor)?;
        }
        let base = self.resolve_alias(ty);
        match &base {
            Type::Declared(..) | Type::Anonymous(..) => {}
            Type::Pointer(target) | Type::ClassReference(target) => {
                let resolved = self.resolve_alias(target);
                if matches!(
                    resolved,
                    Type::Declared(..) | Type::Anonymous(..) | Type::Parameter(_) | Type::Unknown
                ) {
                    return self.visit_levels_from(target, scope, true, depth + 1, visitor);
                }
                return ControlFlow::Continue(true);
            }
            Type::Parameter(parameter) => {
                return self.visit_constraints(*parameter, scope, depth, visitor);
            }
            Type::Unknown => return ControlFlow::Continue(false),
            Type::Primitive(primitive) if primitive.is_variant() => {
                return ControlFlow::Continue(false);
            }
            _ => return ControlFlow::Continue(true),
        }

        let mut is_complete = true;
        let mut visited: SmallVec<[TypeRef; 16]> = SmallVec::new();
        let mut pending: SmallVec<[(Type, usize); 4]> = SmallVec::from_iter([(base, 0)]);
        while let Some((ty, distance)) = pending.pop() {
            let Some((node, owner, environment)) = self.type_with_members(&ty) else {
                is_complete = false;
                continue;
            };
            if visited.contains(&node) || visited.len() >= MAX_ANCESTORS {
                continue;
            }
            visited.push(node);
            // The start has been handled above, with the name under which the type was used.
            if distance > 0
                && with_helpers
                && let Some(scope) = scope
            {
                self.visit_helpers(&ty, scope, distance, visitor)?;
            }
            if let Some(TypeKind::Enumeration { values, .. }) =
                self.type_node(node).map(|node| &node.kind)
            {
                visitor(Level {
                    owner,
                    names: LevelNames::Enumeration(values),
                    environment,
                    distance,
                })?;
                continue;
            }
            let info = self.structure_info(node, owner);
            visitor(Level {
                owner,
                names: LevelNames::Structure(info),
                environment: environment.clone(),
                distance,
            })?;
            is_complete &= !info.has_unknown_ancestor;
            for ancestor in info.ancestors.iter().rev() {
                let ancestor = self.resolve_alias(&ancestor.substitute(&environment));
                pending.push((ancestor, distance + 1));
            }
            if let Some(extended) = &info.helper_for
                && info.ancestors.is_empty()
            {
                // Only inside of the helper itself, elsewhere values do not have its type.
                let extended = extended.clone();
                let result = self.visit_levels_from(&extended, None, false, depth + 1, visitor)?;
                is_complete &= result;
            }
        }
        ControlFlow::Continue(is_complete)
    }

    fn visit_constraints(
        &self,
        parameter: DeclarationRef,
        scope: Option<&Scope>,
        depth: usize,
        visitor: &mut dyn FnMut(Level) -> Flow,
    ) -> ControlFlow<(), bool> {
        let Some(DeclarationKind::TypeParameter(constraints)) =
            self.declaration(parameter).map(|parameter| &parameter.kind)
        else {
            return ControlFlow::Continue(false);
        };
        for constraint in self.constraint_types(parameter) {
            self.visit_levels_from(&constraint, scope, true, depth + 1, visitor)?;
        }
        if constraints.is_class || constraints.has_constructor {
            let object = self.system_type(parameter.unit, "tobject");
            self.visit_levels_from(&object, scope, true, depth + 1, visitor)?;
        }
        ControlFlow::Continue(false)
    }

    /// The active helper of a type, without the members of the type.
    fn visit_helpers(
        &self,
        ty: &Type,
        scope: &Scope,
        distance: usize,
        visitor: &mut dyn FnMut(Level) -> Flow,
    ) -> Flow {
        for helper in self.active_helpers(ty, scope) {
            let mut current = self.type_of_declaration(helper);
            for _ in 0..MAX_ANCESTORS {
                let Some((node, owner, environment)) = self.type_with_members(&current) else {
                    break;
                };
                let info = self.structure_info(node, owner);
                if !info.is_helper() {
                    break;
                }
                visitor(Level {
                    owner,
                    names: LevelNames::Structure(info),
                    environment: environment.clone(),
                    distance,
                })?;
                match info.ancestors.first() {
                    Some(ancestor) => {
                        current = self.resolve_alias(&ancestor.substitute(&environment));
                    }
                    None => break,
                }
            }
        }
        Flow::Continue(())
    }

    /// The node of a class, record, interface, helper or enumeration. Aliases have to be resolved.
    pub(super) fn type_with_members(
        &self,
        ty: &Type,
    ) -> Option<(TypeRef, DeclarationRef, Environment)> {
        match ty {
            Type::Declared(declaration, environment) => {
                let node = self.definition_node(*declaration)?;
                let kind = &self.type_node(node)?.kind;
                matches!(kind, TypeKind::Structure(_) | TypeKind::Enumeration { .. })
                    .then(|| (node, *declaration, environment.clone()))
            }
            Type::Anonymous(node, owner, environment) => Some((*node, *owner, environment.clone())),
            _ => None,
        }
    }

    /// Calls the visitor with the members called `name`, one group per class.
    pub(super) fn visit_members(
        &self,
        ty: &Type,
        name: Name,
        filter: Filter,
        rules: Rules,
        scope: &Scope,
        visitor: &mut dyn FnMut(Group) -> Flow,
    ) -> Flow {
        let result = self.visit_levels(ty, Some(scope), &mut |level| {
            self.visit_level(&level, ty, name, filter, rules, scope, visitor)
        });
        match result {
            ControlFlow::Break(()) => Flow::Break(()),
            ControlFlow::Continue(_) => Flow::Continue(()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn visit_level(
        &self,
        level: &Level,
        receiver: &Type,
        name: Name,
        filter: Filter,
        rules: Rules,
        scope: &Scope,
        visitor: &mut dyn FnMut(Group) -> Flow,
    ) -> Flow {
        let unit = level.owner.unit;
        let accept = |id: DeclarationId| {
            let declaration = DeclarationRef::new(unit, id);
            (scope.unit != unit || scope.skipped != Some(id))
                && self.accepts(filter, declaration)
                && (rules == Rules::Lenient
                    || self.is_accessible(declaration, level.owner, receiver, scope))
        };
        let items: SmallVec<[DeclarationRef; 2]> = match level.names {
            LevelNames::Structure(info) => info
                .names
                .get(name)
                .iter()
                .map(|(_, id)| *id)
                .filter(|id| accept(*id))
                .map(|id| DeclarationRef::new(unit, id))
                .collect(),
            LevelNames::Enumeration(values) => values
                .iter()
                .copied()
                .filter(|id| {
                    self.declaration(DeclarationRef::new(unit, *id))
                        .is_some_and(|value| value.name == name)
                })
                .map(|id| DeclarationRef::new(unit, id))
                .collect(),
        };
        if items.is_empty() {
            return Flow::Continue(());
        }
        visitor(Group {
            items,
            environment: level.environment.clone(),
            receiver: Some(receiver.clone()),
        })
    }

    /// Whether a member can be used at the position. `receiver` is the type in front of the dot.
    pub(super) fn is_accessible(
        &self,
        member: DeclarationRef,
        owner: DeclarationRef,
        receiver: &Type,
        scope: &Scope,
    ) -> bool {
        let Some(declaration) = self.declaration(member) else {
            return false;
        };
        let is_same_unit = member.unit == scope.unit;
        match declaration.visibility {
            Visibility::Private => is_same_unit,
            Visibility::Protected => {
                is_same_unit
                    || self.is_type_of_unit(receiver, scope)
                    || self.is_inside_descendant(owner, scope)
            }
            Visibility::StrictPrivate => is_same_unit && self.is_inside(owner, scope),
            Visibility::StrictProtected => {
                is_same_unit && self.is_inside(owner, scope)
                    || self.is_inside_descendant(owner, scope)
            }
            _ => true,
        }
    }

    /// Code makes protected members accessible with `type TAccess = class(TControl);`.
    fn is_type_of_unit(&self, ty: &Type, scope: &Scope) -> bool {
        match self.resolve_alias(ty) {
            Type::Declared(declaration, _) => declaration.unit == scope.unit,
            Type::Pointer(target) | Type::ClassReference(target) => target
                .declaration()
                .is_some_and(|declaration| declaration.unit == scope.unit),
            _ => false,
        }
    }

    fn is_inside(&self, owner: DeclarationRef, scope: &Scope) -> bool {
        scope
            .frames
            .iter()
            .any(|frame| matches!(frame, Frame::Structure(ty) if ty.declaration() == Some(owner)))
    }

    fn is_inside_descendant(&self, owner: DeclarationRef, scope: &Scope) -> bool {
        scope.enclosing_types().any(|ty| {
            let mut is_descendant = false;
            let _ = self.visit_levels_from(ty, None, false, 0, &mut |level| {
                is_descendant = level.owner == owner;
                if is_descendant {
                    Flow::Break(())
                } else {
                    Flow::Continue(())
                }
            });
            is_descendant
        })
    }

    /// All members which can be used at the position. Overridden and hidden ones are left out, but
    /// overloaded routines are all included.
    pub fn members_of(
        &self,
        ty: &Type,
        scope: &Scope,
    ) -> crate::workspace::Cancellable<Vec<Member>> {
        let members = self.collect_members(ty, scope);
        self.finish(members)
    }

    pub(super) fn collect_members(&self, ty: &Type, scope: &Scope) -> Vec<Member> {
        let mut members: Vec<Member> = Vec::new();
        // The nearest level with a name, and whether farther routines are overloads of it.
        let mut seen: rustc_hash::FxHashMap<Name, (usize, bool)> = Default::default();
        let mut index = 0;
        let _ = self.visit_levels(ty, Some(scope), &mut |level| {
            index += 1;
            let mut add = |name: Name, id: DeclarationId| {
                let declaration = DeclarationRef::new(level.owner.unit, id);
                let routine = self.routine(declaration);
                let is_overloaded =
                    routine.is_some_and(|routine| routine.has_directive("overload"));
                match seen.get_mut(&name) {
                    Some((first, continues)) => {
                        let is_override =
                            routine.is_some_and(|routine| routine.has_directive("override"));
                        if *first != index && (!*continues || routine.is_none() || is_override) {
                            return;
                        }
                        if *first != index && self.is_hidden_overload(declaration, &members) {
                            return;
                        }
                        *continues |= is_overloaded;
                    }
                    None => {
                        seen.insert(name, (index, is_overloaded));
                    }
                }
                members.push(Member {
                    name,
                    declaration,
                    environment: level.environment.clone(),
                    distance: level.distance,
                });
            };
            match level.names {
                LevelNames::Structure(info) => {
                    for (name, id) in info.names.iter() {
                        let declaration = DeclarationRef::new(level.owner.unit, id);
                        if self.is_accessible(declaration, level.owner, ty, scope) {
                            add(name, id);
                        }
                    }
                }
                LevelNames::Enumeration(values) => {
                    for &id in values {
                        let declaration = DeclarationRef::new(level.owner.unit, id);
                        if let Some(value) = self.declaration(declaration) {
                            add(value.name, id);
                        }
                    }
                }
            }
            if self.check_cancelled() {
                Flow::Break(())
            } else {
                Flow::Continue(())
            }
        });
        members
    }

    /// Whether a descendant declares a routine with the same parameters.
    fn is_hidden_overload(&self, declaration: DeclarationRef, members: &[Member]) -> bool {
        let Some(name) = self.declaration(declaration).map(|found| found.name) else {
            return false;
        };
        members
            .iter()
            .filter(|member| member.name == name)
            .any(|member| self.has_same_parameters(member.declaration, declaration))
    }

    pub(super) fn uses_all_helpers(&self, scope: &Scope) -> bool {
        self.switches(scope).contains(ModeSwitches::MULTI_HELPERS)
    }

    /// What can follow the name of a unit and a dot, in source order.
    pub fn unit_members(
        &self,
        unit: UnitKey,
    ) -> crate::workspace::Cancellable<Vec<DeclarationRef>> {
        let mut members: Vec<DeclarationRef> = self
            .interface(unit)
            .names
            .names
            .iter()
            .map(|(_, id)| DeclarationRef::new(unit, id))
            .collect();
        members.sort_unstable();
        self.finish(members)
    }

    /// Whether the values of the type are references to objects or interfaces.
    pub fn is_class_like(&self, ty: &Type) -> bool {
        self.structure_kind(ty).is_some_and(|kind| {
            matches!(
                kind,
                StructureKind::Class
                    | StructureKind::Interface
                    | StructureKind::DispInterface
                    | StructureKind::ObjectiveCClass
                    | StructureKind::ObjectiveCProtocol
                    | StructureKind::CppClass
            )
        })
    }

    pub fn structure_kind(&self, ty: &Type) -> Option<StructureKind> {
        self.structure_info_of(ty)?.kind
    }

    /// The distance to an ancestor or implemented interface, 0 for the type itself.
    pub fn inheritance_distance(&self, ty: &Type, ancestor: &Type) -> Option<usize> {
        let target = self.resolve_alias(ancestor);
        let target_node = self.type_with_members(&target)?.0;
        let mut result = None;
        let mut interfaces: Vec<(Type, usize)> = Vec::new();
        let _ = self.visit_levels_from(ty, None, false, 0, &mut |level| {
            let node = self.definition_node(level.owner);
            if node == Some(target_node) {
                result = Some(level.distance);
                return Flow::Break(());
            }
            if let Some(info) = level.structure() {
                interfaces.extend(info.interfaces.iter().map(|interface| {
                    (interface.substitute(&level.environment), level.distance + 1)
                }));
            }
            Flow::Continue(())
        });
        if result.is_some() {
            return result;
        }
        if !self.is_interface(&target) {
            return None;
        }
        interfaces.into_iter().find_map(|(interface, distance)| {
            let mut result = None;
            let _ = self.visit_levels_from(&interface, None, false, 0, &mut |level| {
                if self.definition_node(level.owner) == Some(target_node) {
                    result = Some(distance + level.distance);
                    return Flow::Break(());
                }
                Flow::Continue(())
            });
            result
        })
    }

    pub fn is_interface(&self, ty: &Type) -> bool {
        self.structure_kind(ty)
            .is_some_and(StructureKind::is_interface)
    }
}
