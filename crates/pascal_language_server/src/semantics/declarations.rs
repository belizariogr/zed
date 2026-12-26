//! The types of declarations.

use std::sync::Arc;

use super::{
    Semantics, Task,
    lookup::{Filter, Flow, Found},
    resolver::Resolver,
    types::{DeclarationRef, Environment, Parameter, Signature, Type, TypeRef},
    units::{Facts, StructureInfo, structure_names},
};
use crate::{
    syntax::{
        Name,
        ast::{
            Declaration, DeclarationId, DeclarationKind, ParameterModifier, ProcedureKind,
            StructureKind, TypeId, TypeKind, VariableKind,
        },
    },
    workspace::UnitKey,
};

static UNKNOWN_STRUCTURE: std::sync::LazyLock<StructureInfo> =
    std::sync::LazyLock::new(|| StructureInfo {
        has_unknown_ancestor: true,
        ..StructureInfo::default()
    });

impl<'w> Semantics<'w> {
    fn facts(&self, declaration: DeclarationRef) -> (&Facts, usize) {
        let facts = if self.is_in_implementation(declaration) {
            &self.implementation(declaration.unit).facts
        } else {
            &self.interface(declaration.unit).facts
        };
        let index = (declaration.id.0 as usize).saturating_sub(facts.first_declaration);
        (facts, index)
    }

    /// The parameters of a generic type or routine.
    pub fn type_parameters(&self, declaration: DeclarationRef) -> &[DeclarationId] {
        match self
            .declaration(declaration)
            .map(|declaration| &declaration.kind)
        {
            Some(DeclarationKind::Type(ty)) => &ty.type_parameters,
            Some(DeclarationKind::Procedure(procedure)) => &procedure.type_parameters,
            _ => &[],
        }
    }

    /// The type a declaration is made with: `T` for `V: T`, the definition for a type name.
    pub(super) fn definition_node(&self, declaration: DeclarationRef) -> Option<TypeRef> {
        let id = match &self.declaration(declaration)?.kind {
            DeclarationKind::Type(ty) => ty.definition,
            DeclarationKind::Variable(variable) => variable.ty,
            DeclarationKind::Constant(constant) => constant.ty,
            DeclarationKind::Parameter(parameter) => parameter.ty,
            DeclarationKind::Property(property) => property.ty,
            _ => None,
        }?;
        Some(TypeRef {
            unit: declaration.unit,
            id,
        })
    }

    pub(super) fn is_structure(&self, declaration: DeclarationRef) -> bool {
        self.definition_node(declaration)
            .and_then(|node| self.type_node(node))
            .is_some_and(|node| matches!(node.kind, TypeKind::Structure(_)))
    }

    /// Binds the own parameters of a generic type to `arguments` and those of the types around it as
    /// `outer` says. Without arguments the parameters stand for themselves.
    pub(super) fn instantiate(
        &self,
        declaration: DeclarationRef,
        arguments: &[Type],
        outer: &Environment,
    ) -> Type {
        let mut bindings = Vec::new();
        for (index, id) in self.type_parameters(declaration).iter().enumerate() {
            let parameter = DeclarationRef::new(declaration.unit, *id);
            let ty = arguments
                .get(index)
                .cloned()
                .unwrap_or(Type::Parameter(parameter));
            bindings.push((parameter, ty));
        }
        let mut current = declaration;
        for _ in 0..32 {
            let Some(parent) = self.parent(current) else {
                break;
            };
            for id in self.type_parameters(parent) {
                let parameter = DeclarationRef::new(parent.unit, *id);
                let ty = outer
                    .get(parameter)
                    .cloned()
                    .unwrap_or(Type::Parameter(parameter));
                bindings.push((parameter, ty));
            }
            current = parent;
        }
        Type::Declared(declaration, Environment::new(bindings))
    }

    /// The type with this name, seen from inside of it.
    pub fn type_of_declaration(&self, declaration: DeclarationRef) -> Type {
        self.instantiate(declaration, &[], &Environment::EMPTY)
    }

    /// The type of the value a declaration stands for. For a type name this is the type itself, for
    /// a routine its signature. Parameters of generics stay what they are, see
    /// [`Type::substitute`].
    pub fn declared_type(&self, declaration: DeclarationRef) -> Type {
        match self.declaration(declaration).map(|found| &found.kind) {
            Some(DeclarationKind::Type(_)) => self.type_of_declaration(declaration),
            Some(DeclarationKind::TypeParameter(_)) => {
                Type::Parameter(self.main_type_parameter(declaration))
            }
            Some(DeclarationKind::Procedure(_)) => Type::Procedure(self.signature(declaration)),
            Some(_) => self.cached_type(declaration),
            None => Type::Unknown,
        }
    }

    /// What the name of a type stands for: `B` for `type A = B`, the name itself for classes,
    /// records and enumerations.
    pub(super) fn aliased_type(&self, declaration: DeclarationRef) -> Type {
        let has_members = self
            .definition_node(declaration)
            .and_then(|node| self.type_node(node))
            .is_some_and(|node| {
                matches!(
                    node.kind,
                    TypeKind::Structure(_) | TypeKind::Enumeration { .. }
                )
            });
        if has_members {
            return self.type_of_declaration(declaration);
        }
        self.cached_type(declaration)
    }

    fn cached_type(&self, declaration: DeclarationRef) -> Type {
        let (facts, index) = self.facts(declaration);
        if let Some(ty) = facts.types.get(index) {
            return ty.clone();
        }
        let result = self.guarded(Task::Type(declaration), || self.compute_type(declaration));
        match result {
            Some((ty, true)) => facts
                .types
                .store(index, ty)
                .map_or_else(|ty| ty, |stored| stored.clone()),
            Some((ty, false)) => ty,
            None => Type::Unknown,
        }
    }

    /// Remembers the type of a declaration that has been resolved on the way.
    pub(super) fn remember_type(&self, declaration: DeclarationRef, ty: &Type) {
        if self.met_cycle.get() || self.is_cancelled.get() {
            return;
        }
        let (facts, index) = self.facts(declaration);
        if facts.types.get(index).is_none() && facts.types.store(index, ty.clone()).is_err() {
            log::debug!("a declaration has an id beyond the end of its unit");
        }
    }

    fn compute_type(&self, declaration: DeclarationRef) -> Type {
        let Some(found) = self.declaration(declaration) else {
            return Type::Unknown;
        };
        let resolve = |ty: TypeId| {
            let mut resolver = Resolver::new(self, self.scope_of(declaration), declaration);
            resolver.resolve_type(ty)
        };
        match &found.kind {
            DeclarationKind::Type(ty) => match ty.definition {
                Some(definition) => resolve(definition),
                None => Type::Unknown,
            },
            DeclarationKind::Constant(constant) => match (constant.ty, constant.value) {
                (Some(ty), _) => resolve(ty),
                (None, Some(value)) => {
                    let mut resolver = Resolver::new(self, self.scope_of(declaration), declaration);
                    let ty = resolver.value(value, None);
                    super::expressions::type_of_variable(&ty)
                }
                (None, None) => Type::Unknown,
            },
            DeclarationKind::Variable(variable) => match variable.ty {
                Some(ty) => resolve(ty),
                None if matches!(
                    variable.kind,
                    VariableKind::Inline
                        | VariableKind::InlineConstant
                        | VariableKind::ExceptionVariable
                ) =>
                {
                    self.inferred_type(declaration)
                }
                None => Type::Unknown,
            },
            DeclarationKind::Parameter(parameter) => match parameter.ty {
                Some(ty) => resolve(ty),
                None => Type::Untyped,
            },
            DeclarationKind::Property(property) => match property.ty {
                Some(ty) => resolve(ty),
                None => self
                    .inherited_property(declaration)
                    .map(|(inherited, environment)| {
                        self.declared_type(inherited).substitute(&environment)
                    })
                    .unwrap_or_default(),
            },
            DeclarationKind::EnumerationValue { .. } => {
                self.enumeration_of(declaration, found).unwrap_or_default()
            }
            _ => Type::Unknown,
        }
    }

    /// The type of a variable declared by a statement, which depends on the statements before.
    fn inferred_type(&self, declaration: DeclarationRef) -> Type {
        let mut routine = declaration;
        for _ in 0..64 {
            match self.parent(routine) {
                Some(parent) => routine = parent,
                None => break,
            }
        }
        let resolution = if self.routine(routine).is_some() {
            self.body_resolution(routine.unit, routine.id)
        } else {
            self.initialization_resolution(routine.unit)
        };
        resolution
            .inferred_types
            .get(&declaration.id)
            .cloned()
            .unwrap_or_default()
    }

    /// `property Color;` repeats a property of an ancestor.
    pub fn inherited_property(
        &self,
        declaration: DeclarationRef,
    ) -> Option<(DeclarationRef, Environment)> {
        let name = self.declaration(declaration)?.name;
        let owner = self.parent(declaration)?;
        let mut result = None;
        let _ = self.visit_levels(&self.type_of_declaration(owner), None, &mut |level| {
            if level.distance == 0 {
                return Flow::Continue(());
            }
            let Some(info) = level.structure() else {
                return Flow::Continue(());
            };
            let property = info
                .names
                .get(name)
                .iter()
                .map(|(_, id)| DeclarationRef::new(level.owner.unit, *id))
                .rfind(|member| {
                    self.declaration(*member)
                        .is_some_and(|member| matches!(member.kind, DeclarationKind::Property(_)))
                });
            match property {
                Some(property) => {
                    result = Some((property, level.environment.clone()));
                    Flow::Break(())
                }
                None => Flow::Continue(()),
            }
        });
        result
    }

    /// The property with the type and the parameters: the declaration itself or an inherited one.
    pub fn full_property(&self, declaration: DeclarationRef) -> (DeclarationRef, Environment) {
        let mut current = declaration;
        let mut environment = Environment::EMPTY;
        for _ in 0..64 {
            let Some(DeclarationKind::Property(property)) =
                self.declaration(current).map(|found| &found.kind)
            else {
                break;
            };
            if property.ty.is_some() {
                break;
            }
            match self.inherited_property(current) {
                Some((inherited, bindings)) => {
                    current = inherited;
                    environment = bindings;
                }
                None => break,
            }
        }
        (current, environment)
    }

    fn enumeration_of(&self, value: DeclarationRef, found: &Declaration) -> Option<Type> {
        let owner = DeclarationRef::new(value.unit, found.parent?);
        let is_enumeration = |node: TypeId| {
            let node = TypeRef {
                unit: value.unit,
                id: node,
            };
            matches!(self.type_node(node).map(|node| &node.kind),
                Some(TypeKind::Enumeration { values, .. }) if values.contains(&value.id))
        };
        if self
            .definition_node(owner)
            .is_some_and(|node| is_enumeration(node.id))
        {
            return Some(match self.declaration(owner)?.kind {
                DeclarationKind::Type(_) => self.type_of_declaration(owner),
                _ => Type::Anonymous(self.definition_node(owner)?, owner, Environment::EMPTY),
            });
        }
        // `set of (A, B)`: the node of the enumeration comes shortly after its last value.
        let tree = self.tree_of(owner);
        let node = tree
            .types
            .iter()
            .map(|(id, _)| id)
            .find(|id| is_enumeration(*id))?;
        Some(Type::Anonymous(
            TypeRef {
                unit: value.unit,
                id: node,
            },
            owner,
            Environment::EMPTY,
        ))
    }

    /// Follows names of types until something with a structure of its own: a primitive, a class,
    /// record or enumeration, a pointer, an array, ...
    pub fn resolve_alias(&self, ty: &Type) -> Type {
        let mut current = ty.clone();
        for _ in 0..64 {
            let Type::Declared(declaration, environment) = &current else {
                return current;
            };
            let next = self.aliased_type(*declaration);
            if matches!(&next, Type::Declared(next, _) if next == declaration) {
                return current;
            }
            current = next.substitute(environment);
        }
        Type::Unknown
    }

    /// Like [`Self::resolve_alias`], and also replaces subranges by the type of their bounds.
    pub fn base_type(&self, ty: &Type) -> Type {
        let mut current = self.resolve_alias(ty);
        for _ in 0..8 {
            match current {
                Type::Subrange(_, base) => current = self.resolve_alias(&base),
                other => return other,
            }
        }
        Type::Unknown
    }

    /// The parameters and result of a routine.
    pub fn signature(&self, declaration: DeclarationRef) -> Arc<Signature> {
        let (facts, index) = self.facts(declaration);
        if let Some(signature) = facts.signatures.get(index) {
            return signature.clone();
        }
        let result = self.guarded(Task::Signature(declaration), || {
            self.compute_signature(declaration)
        });
        match result {
            Some((signature, true)) => facts
                .signatures
                .store(index, signature)
                .map_or_else(|signature| signature, |stored| stored.clone()),
            Some((signature, false)) => signature,
            None => Arc::default(),
        }
    }

    fn compute_signature(&self, declaration: DeclarationRef) -> Arc<Signature> {
        let Some(routine) = self.routine(declaration) else {
            return Arc::default();
        };
        let main = self.main_declaration(declaration);
        if main != declaration
            && routine.parameters.is_empty()
            && routine.result.is_none()
            && self
                .routine(main)
                .is_some_and(|main| !main.parameters.is_empty() || main.result.is_some())
        {
            return self.signature(main);
        }

        let mut scope = self.scope_of(declaration);
        scope.skipped = None;
        let mut resolver = Resolver::new(self, scope, declaration);
        let parameters = resolver.resolve_parameters(&routine.parameters);
        let result = match (routine.kind, routine.result) {
            (ProcedureKind::Constructor, _) => {
                let owner = self.owner_of_routine(declaration);
                Some(owner.map_or(Type::Unknown, |owner| self.type_of_declaration(owner)))
            }
            (_, Some(result)) => Some(resolver.resolve_type(result)),
            (ProcedureKind::Function, None) => Some(Type::Unknown),
            _ => None,
        };
        Arc::new(Signature {
            routine: Some(declaration),
            parameters,
            result,
            is_constructor: routine.kind == ProcedureKind::Constructor,
            is_method: self.owner_of_routine(declaration).is_some(),
            is_reference: false,
            has_variable_arguments: routine.has_directive("varargs"),
        })
    }

    /// The class or record of a method, given its declaration or its body.
    pub fn owner_of_routine(&self, routine: DeclarationRef) -> Option<DeclarationRef> {
        if let Some(parent) = self.parent(routine) {
            return self.is_structure(parent).then_some(parent);
        }
        if !self.is_in_implementation(routine) {
            return None;
        }
        let owner = self
            .implementation(routine.unit)
            .pairs
            .owner_of(routine.id)?;
        Some(DeclarationRef::new(routine.unit, owner))
    }

    pub(super) fn structure_info(&self, node: TypeRef, owner: DeclarationRef) -> &StructureInfo {
        let facts = if node.id.0 as usize >= self.interface(node.unit).names.type_count {
            &self.implementation(node.unit).facts
        } else {
            &self.interface(node.unit).facts
        };
        let index = (node.id.0 as usize).saturating_sub(facts.first_type);
        if let Some(info) = facts.structures.get(index) {
            return info;
        }
        let result = self.guarded(Task::Structure(node), || {
            self.compute_structure(node, owner)
        });
        match result {
            Some((info, true)) => facts
                .structures
                .store(index, Arc::new(info))
                .map_or(&UNKNOWN_STRUCTURE, |info| info),
            _ => &UNKNOWN_STRUCTURE,
        }
    }

    pub(super) fn structure_info_of(&self, ty: &Type) -> Option<&StructureInfo> {
        let base = self.resolve_alias(ty);
        let (node, owner, _) = self.type_with_members(&base)?;
        matches!(
            self.type_node(node).map(|node| &node.kind),
            Some(TypeKind::Structure(_))
        )
        .then(|| self.structure_info(node, owner))
    }

    fn compute_structure(&self, node: TypeRef, owner: DeclarationRef) -> StructureInfo {
        let Some(TypeKind::Structure(structure)) = self.type_node(node).map(|node| &node.kind)
        else {
            return StructureInfo::default();
        };
        let tree = self.tree_of(owner);
        let names = structure_names(tree, structure);
        let default_properties = structure
            .members
            .iter()
            .copied()
            .filter(|member| {
                matches!(tree.declarations.get(*member).map(|member| &member.kind),
                    Some(DeclarationKind::Property(property)) if property.is_default_array)
            })
            .collect();
        let mut resolver = Resolver::new(self, self.scope_of(owner), owner);
        let mut heritage: Vec<Type> = structure
            .ancestors
            .iter()
            .map(|ancestor| resolver.resolve_type(*ancestor))
            .collect();
        let helper_for = structure.helper_for.map(|ty| resolver.resolve_type(ty));

        let is_class = matches!(
            structure.kind,
            StructureKind::Class | StructureKind::ObjectiveCClass | StructureKind::CppClass
        );
        let mut interfaces = Vec::new();
        if is_class {
            // `class(IFoo)` descends from `TObject`.
            let first_is_interface = heritage.first().is_some_and(|first| {
                let node = self
                    .type_with_members(&self.resolve_alias(first))
                    .and_then(|(node, ..)| self.type_node(node));
                matches!(node.map(|node| &node.kind),
                    Some(TypeKind::Structure(first)) if first.kind.is_interface())
            });
            interfaces = heritage.split_off(if first_is_interface {
                0
            } else {
                heritage.len().min(1)
            });
        }
        let implicit = match structure.kind {
            StructureKind::Class => Some("tobject"),
            StructureKind::Interface => Some("iinterface"),
            StructureKind::DispInterface => Some("idispatch"),
            _ => None,
        };
        if heritage.is_empty()
            && let Some(name) = implicit
        {
            let ancestor = self.system_type(owner.unit, name);
            let is_root = self.is_root_type(owner, structure.kind);
            let is_same = self.resolve_alias(&ancestor).declaration() == Some(owner);
            if !is_root && !is_same {
                heritage.push(ancestor);
            }
        }
        let has_unknown_ancestor = heritage
            .iter()
            .chain(&helper_for)
            .any(|ancestor| self.resolve_alias(ancestor).is_unknown());
        StructureInfo {
            kind: Some(structure.kind),
            names,
            ancestors: heritage,
            interfaces,
            helper_for,
            has_unknown_ancestor,
            default_properties,
        }
    }

    /// `TObject` and `IUnknown` have no ancestor.
    fn is_root_type(&self, declaration: DeclarationRef, kind: StructureKind) -> bool {
        let Some(found) = self.declaration(declaration) else {
            return true;
        };
        match kind {
            StructureKind::Class => {
                found.name == "tobject" && self.is_system_unit(declaration.unit)
            }
            StructureKind::Interface => {
                (found.name == "iunknown" || found.name == "iinterface")
                    && self.is_system_unit(declaration.unit)
            }
            _ => false,
        }
    }

    pub(super) fn is_system_unit(&self, unit: UnitKey) -> bool {
        self.own_name(unit)
            .last()
            .is_some_and(|name| *name == "system")
            || self.interface(unit).implicit.is_empty()
    }

    /// A type of the units every unit uses, such as `TObject`.
    pub(super) fn system_type(&self, unit: UnitKey, name: &str) -> Type {
        let name = Name::new(name);
        let mut result = Type::Unknown;
        let mut visit = |found| match found {
            Found::Group(group) => match group.items.last() {
                Some(declaration) => {
                    let main = self.main_declaration(*declaration);
                    result = self.instantiate(main, &[], &Environment::EMPTY);
                    Flow::Break(())
                }
                None => Flow::Continue(()),
            },
            _ => Flow::Continue(()),
        };
        let implicit = self.interface(unit).implicit.clone();
        for system in implicit.iter().rev() {
            if self
                .visit_interface(*system, name, Filter::Types, &mut visit)
                .is_break()
            {
                return result;
            }
        }
        // Inside of the unit `System` itself.
        if implicit.is_empty() || self.is_system_unit(unit) {
            let _ = self.visit_interface(unit, name, Filter::Types, &mut visit);
        }
        result
    }

    /// The type constraints of a generic's parameter.
    pub(super) fn constraint_types(&self, parameter: DeclarationRef) -> Vec<Type> {
        let Some(DeclarationKind::TypeParameter(found)) =
            self.declaration(parameter).map(|found| &found.kind)
        else {
            return Vec::new();
        };
        if found.constraints.is_empty() {
            return Vec::new();
        }
        let mut resolver = Resolver::new(self, self.scope_of(parameter), parameter);
        found
            .constraints
            .iter()
            .map(|constraint| resolver.resolve_type(*constraint))
            .collect()
    }

    /// Of several declarations of one thing the one that counts: the class instead of its forward
    /// declaration, the header in the class or interface section instead of the body.
    pub fn main_declaration(&self, declaration: DeclarationRef) -> DeclarationRef {
        let Some(found) = self.declaration(declaration) else {
            return declaration;
        };
        match &found.kind {
            DeclarationKind::Procedure(_) if self.is_in_implementation(declaration) => self
                .implementation(declaration.unit)
                .pairs
                .declaration_of(declaration.id)
                .map_or(declaration, |id| DeclarationRef::new(declaration.unit, id)),
            DeclarationKind::Type(ty) if self.is_forward(declaration) => self
                .complete_type(declaration, found, ty.type_parameters.len())
                .unwrap_or(declaration),
            _ => declaration,
        }
    }

    /// The parameter of a generic method in the class for the one repeated in the body.
    fn main_type_parameter(&self, parameter: DeclarationRef) -> DeclarationRef {
        let Some(owner) = self.parent(parameter) else {
            return parameter;
        };
        let main = self.main_declaration(owner);
        if main == owner || self.routine(owner).is_none() {
            return parameter;
        }
        self.type_parameters(owner)
            .iter()
            .position(|id| *id == parameter.id)
            .and_then(|index| self.type_parameters(main).get(index))
            .map_or(parameter, |id| DeclarationRef::new(main.unit, *id))
    }

    fn is_forward(&self, declaration: DeclarationRef) -> bool {
        self.definition_node(declaration)
            .and_then(|node| self.type_node(node))
            .is_some_and(
                |node| matches!(&node.kind, TypeKind::Structure(structure) if structure.is_forward),
            )
    }

    fn complete_type(
        &self,
        declaration: DeclarationRef,
        found: &Declaration,
        arity: usize,
    ) -> Option<DeclarationRef> {
        let unit = declaration.unit;
        let is_complete = |id: &DeclarationId| {
            let candidate = DeclarationRef::new(unit, *id);
            id.0 > declaration.id.0
                && self.definition_node(candidate).is_some()
                && self.type_parameters(candidate).len() == arity
                && !self.is_forward(candidate)
        };
        let id = match found.parent {
            None if self.is_in_implementation(declaration) => self
                .implementation(unit)
                .names
                .get(found.name)
                .iter()
                .map(|(_, id)| *id)
                .find(is_complete),
            None => self
                .interface(unit)
                .names
                .names
                .get(found.name)
                .iter()
                .map(|(_, id)| *id)
                .find(is_complete),
            Some(parent) => {
                let parent = DeclarationRef::new(unit, parent);
                let siblings: &[DeclarationId] = match self.routine(parent) {
                    Some(routine) => routine.body.as_ref().map_or(&[], |body| &body.declarations),
                    None => {
                        let node = self.definition_node(parent)?;
                        match &self.type_node(node)?.kind {
                            TypeKind::Structure(structure) => &structure.members,
                            _ => &[],
                        }
                    }
                };
                let tree = self.tree_of(declaration);
                siblings
                    .iter()
                    .copied()
                    .filter(|id| {
                        tree.declarations
                            .get(*id)
                            .is_some_and(|sibling| sibling.name == found.name)
                    })
                    .find(is_complete)
            }
        }?;
        Some(DeclarationRef::new(unit, id))
    }

    /// Whether two routines have the same number of parameters with equal types and modifiers, so
    /// that one overrides or hides the other.
    pub fn has_same_parameters(&self, left: DeclarationRef, right: DeclarationRef) -> bool {
        if self.routine(left).is_none() || self.routine(right).is_none() {
            return false;
        }
        let left = self.signature(left);
        let right = self.signature(right);
        left.parameters.len() == right.parameters.len()
            && left
                .parameters
                .iter()
                .zip(&right.parameters)
                .all(|(left, right)| {
                    left.ty.depends_on_parameters()
                        || right.ty.depends_on_parameters()
                        || self.is_same_type(&left.ty, &right.ty)
                })
    }

    /// Whether two types are the same for the compiler: names do not matter, but `type A = type B`
    /// makes a new type.
    pub fn is_same_type(&self, left: &Type, right: &Type) -> bool {
        if left == right {
            return true;
        }
        let left = self.resolve_alias(left);
        let right = self.resolve_alias(right);
        match (&left, &right) {
            (Type::Primitive(left), Type::Primitive(right)) => {
                left.canonical() == right.canonical()
            }
            (Type::Pointer(left), Type::Pointer(right))
            | (Type::ClassReference(left), Type::ClassReference(right))
            | (Type::Set(left), Type::Set(right)) => self.is_same_type(left, right),
            (Type::Array(left), Type::Array(right)) => {
                left.indexes.len() == right.indexes.len()
                    && self.is_same_type(&left.element, &right.element)
            }
            (Type::Declared(left, left_bound), Type::Declared(right, right_bound)) => {
                left == right
                    && left_bound.bindings().len() == right_bound.bindings().len()
                    && left_bound
                        .bindings()
                        .iter()
                        .zip(right_bound.bindings())
                        .all(|((_, left), (_, right))| self.is_same_type(left, right))
            }
            _ => left == right,
        }
    }
}

impl Resolver<'_, '_> {
    /// The parameters of a routine or procedural type.
    pub(super) fn resolve_parameters(&mut self, ids: &[DeclarationId]) -> Vec<Parameter> {
        let unit = self.scope.unit;
        let mut previous: Option<(TypeId, Type)> = None;
        ids.iter()
            .filter_map(|id| {
                let declaration = self.tree.declarations.get(*id)?;
                let DeclarationKind::Parameter(parameter) = &declaration.kind else {
                    return None;
                };
                let ty = match (parameter.ty, &previous) {
                    // `A, B: T`
                    (Some(node), Some((known, ty))) if node == *known => ty.clone(),
                    (Some(node), _) => {
                        let ty = self.resolve_type(node);
                        previous = Some((node, ty.clone()));
                        ty
                    }
                    (None, _) => Type::Untyped,
                };
                Some(Parameter {
                    declaration: DeclarationRef::new(unit, *id),
                    modifier: match parameter.modifier {
                        ParameterModifier::ConstRef => ParameterModifier::Const,
                        other => other,
                    },
                    ty,
                    has_default: parameter.default.is_some(),
                })
            })
            .collect()
    }
}
