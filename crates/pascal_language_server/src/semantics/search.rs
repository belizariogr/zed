//! Looks up single names and pairs of declarations, for navigation, rename and forms.

use super::{
    Semantics,
    lookup::{Filter, Flow, Found, Rules},
    resolution::{Definition, Resolution},
    resolver::Resolver,
    scope::Scope,
    types::{DeclarationRef, Environment, Type, TypeRef},
};
use crate::{
    syntax::{
        Name,
        ast::{DeclarationId, DeclarationKind, ExpressionId, TypeKind},
        token::TokenIndex,
    },
    workspace::UnitKey,
};

impl Semantics<'_> {
    /// The nearest member with a name, whether or not it is visible. Of overloaded methods the first.
    pub fn find_member(&self, ty: &Type, name: Name) -> Option<(DeclarationRef, Environment)> {
        let mut result = None;
        let _ = self.visit_levels(ty, None, &mut |level| {
            let Some(info) = level.structure() else {
                return Flow::Continue(());
            };
            result = info.names.get(name).first().map(|(_, id)| {
                (
                    DeclarationRef::new(level.owner.unit, *id),
                    level.environment.clone(),
                )
            });
            match result {
                Some(_) => Flow::Break(()),
                None => Flow::Continue(()),
            }
        });
        result
    }

    /// All members called `name` which a type itself declares.
    pub fn own_members(&self, ty: DeclarationRef, name: Name) -> Vec<DeclarationRef> {
        match self.structure_info_of(&self.type_of_declaration(ty)) {
            Some(info) => info
                .names
                .get(name)
                .iter()
                .map(|(_, id)| DeclarationRef::new(ty.unit, *id))
                .collect(),
            None => Vec::new(),
        }
    }

    /// The type a name stands for at the end of a unit.
    pub fn find_type(&self, unit: UnitKey, name: Name) -> Option<DeclarationRef> {
        let scope = self.scope_at_end(unit);
        let mut result = None;
        let _ =
            self.visit_scope(
                &scope,
                name,
                Filter::Types,
                Rules::Lenient,
                &mut |found| match found {
                    Found::Group(group) => {
                        result = group.items.last().copied();
                        Flow::Break(())
                    }
                    _ => Flow::Continue(()),
                },
            );
        result.map(|declaration| self.main_declaration(declaration))
    }

    /// The property behind `[...]` without a name, the nearest one of several.
    pub fn default_property_of(&self, ty: &Type) -> Option<(DeclarationRef, Environment)> {
        let mut result = None;
        let _ = self.visit_levels(ty, None, &mut |level| {
            let property = level
                .structure()
                .and_then(|info| info.default_properties.last().copied());
            match property {
                Some(id) => {
                    result = Some((DeclarationRef::new(level.owner.unit, id), level.environment));
                    Flow::Break(())
                }
                None => Flow::Continue(()),
            }
        });
        result
    }

    /// What a name stands for at the end of a unit.
    pub fn find_at_end(&self, unit: UnitKey, name: Name) -> Option<Definition> {
        self.find_name(&self.scope_at_end(unit), name)
    }

    /// The value of an enumeration, whether or not it is visible without the name of the type.
    pub fn enumeration_value(&self, ty: &Type, name: Name) -> Option<DeclarationRef> {
        self.enumeration_values(ty)?.into_iter().find(|value| {
            self.declaration(*value)
                .is_some_and(|found| found.name == name)
        })
    }

    pub fn enumeration_values(&self, ty: &Type) -> Option<Vec<DeclarationRef>> {
        let (node, owner) = match self.base_type(ty) {
            Type::Declared(declaration, _) => (self.definition_node(declaration)?, declaration),
            Type::Anonymous(node, owner, _) => (node, owner),
            _ => return None,
        };
        let TypeKind::Enumeration { values, .. } = &self.type_node(node)?.kind else {
            return None;
        };
        let values = values.iter().map(|id| DeclarationRef::new(owner.unit, *id));
        Some(values.collect())
    }

    /// The bounds of `Low..High`, and the tree they are in.
    pub fn subrange_bounds(&self, range: TypeRef) -> Option<(ExpressionId, ExpressionId)> {
        match self.type_node(range)?.kind {
            TypeKind::Subrange { low, high } => Some((low, high)),
            _ => None,
        }
    }

    fn scope_at_end(&self, unit: UnitKey) -> Scope {
        let end = self.tree(unit).tokens.len().saturating_sub(1);
        self.unit_scope(unit, TokenIndex(end as u32))
    }

    /// What a name written at a position would mean.
    pub fn find_name(&self, scope: &Scope, name: Name) -> Option<Definition> {
        let mut result = None;
        for rules in [Rules::Strict, Rules::Lenient] {
            let _ = self.visit_scope(scope, name, Filter::Any, rules, &mut |found| {
                result = match found {
                    Found::Group(group) => group
                        .items
                        .last()
                        .map(|item| Definition::Declaration(self.main_declaration(*item))),
                    Found::Result(routine) => {
                        Some(Definition::Result(self.main_declaration(routine)))
                    }
                    Found::SelfInstance(ty) => {
                        let class = match &ty {
                            Type::ClassReference(class) => class.declaration(),
                            ty => ty.declaration(),
                        };
                        class.map(Definition::SelfInstance)
                    }
                    Found::Unit(path) => path.unit.flatten().map(Definition::Unit),
                    Found::Builtin(builtin) => Some(Definition::Builtin(builtin)),
                };
                Flow::Break(())
            });
            if result.is_some() {
                break;
            }
        }
        result
    }

    /// The type of the value a definition stands for: for routines that of their result, for the name of
    /// a type the type itself.
    pub fn type_of_value(&self, definition: Definition) -> Type {
        match definition {
            Definition::Declaration(declaration) if self.routine(declaration).is_some() => self
                .signature(declaration)
                .result
                .clone()
                .unwrap_or_default(),
            Definition::Declaration(declaration) => self.declared_type(declaration),
            Definition::Result(routine) => {
                self.signature(routine).result.clone().unwrap_or_default()
            }
            Definition::SelfInstance(ty) => self.type_of_declaration(ty),
            Definition::Builtin(builtin) => builtin.ty(),
            Definition::Unit(_) => Type::Unknown,
        }
    }

    /// Like [`Self::resolve_alias`], and follows pointers.
    pub fn dereferenced_type(&self, ty: &Type) -> Type {
        let mut current = self.resolve_alias(ty);
        for _ in 0..8 {
            match &current {
                Type::Pointer(target) => current = self.resolve_alias(target),
                _ => break,
            }
        }
        current
    }

    /// The same parameter in the other header of a routine. The names can differ, except for those of
    /// type parameters in Delphi.
    pub fn counterpart_parameter(&self, parameter: DeclarationRef) -> Option<DeclarationRef> {
        let routine = self.parent(parameter)?;
        let other = self.counterpart(routine)?;
        let (own, others) = (self.routine(routine)?, self.routine(other)?);
        let find = |own: &[DeclarationId], others: &[DeclarationId]| {
            let index = own.iter().position(|id| *id == parameter.id)?;
            others.get(index).copied()
        };
        find(&own.parameters, &others.parameters)
            .or_else(|| find(&own.type_parameters, &others.type_parameters))
            .map(|id| DeclarationRef::new(other.unit, id))
    }

    /// Resolves nothing but one declaration, without its body. Not cached.
    pub fn declaration_resolution(&self, declaration: DeclarationRef) -> Resolution {
        let has_body = self
            .routine(declaration)
            .is_some_and(|routine| routine.body.is_some());
        if has_body {
            return Resolution::default();
        }
        let mut resolver = Resolver::recording(self, self.scope_of(declaration), declaration);
        resolver.resolve_declaration(declaration.id);
        resolver.into_resolution()
    }

    /// The property with the accessors: a redeclared property has those of its ancestor unless it
    /// has some of its own.
    pub fn property_with_accessors(&self, property: DeclarationRef) -> DeclarationRef {
        let mut current = property;
        for _ in 0..64 {
            let Some(DeclarationKind::Property(found)) =
                self.declaration(current).map(|found| &found.kind)
            else {
                break;
            };
            if found.read.is_some() || found.write.is_some() {
                break;
            }
            match self.inherited_property(current) {
                Some((inherited, _)) => current = inherited,
                None => break,
            }
        }
        current
    }

    /// Whether other units can not see a declaration: it is private, local or in the implementation
    /// section.
    pub fn is_confined_to_unit(&self, declaration: DeclarationRef) -> bool {
        use crate::syntax::ast::Visibility;
        if self.is_in_implementation(declaration) {
            return true;
        }
        self.declaration(declaration).is_some_and(|found| {
            matches!(
                found.visibility,
                Visibility::Private | Visibility::StrictPrivate
            ) || matches!(found.kind, DeclarationKind::TypeParameter(_))
        })
    }
}
