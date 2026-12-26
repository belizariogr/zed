//! `class helper for`, `record helper for` and `type helper for`: which one extends a type at a
//! position. Only the last visible helper of a type is active.

use smallvec::SmallVec;

use super::{
    Semantics,
    scope::Scope,
    types::{DeclarationRef, Type},
    units::{HelperKey, Used, VisibleHelpers},
};
use crate::{
    syntax::ast::{DeclarationId, DeclarationKind, TypeKind},
    workspace::UnitKey,
};

impl<'w> Semantics<'w> {
    /// The keys under which helpers of a type can be found, the most specific first.
    /// `type A = B` shares the helper of `B`. For `type A = type B` the language says that it does
    /// not, but following it still tells the reader what was meant.
    fn helper_keys(&self, ty: &Type) -> SmallVec<[HelperKey; 2]> {
        let mut keys = SmallVec::new();
        let mut current = ty.clone();
        for _ in 0..32 {
            match &current {
                Type::Primitive(primitive) => {
                    keys.push(HelperKey::Primitive(primitive.canonical()));
                    break;
                }
                Type::Declared(declaration, environment) => {
                    let Some(DeclarationKind::Type(found)) = self
                        .declaration(*declaration)
                        .map(|declaration| &declaration.kind)
                    else {
                        break;
                    };
                    let is_alias = self.is_alias(*declaration);
                    if found.distinct || !is_alias {
                        keys.push(HelperKey::Declaration(*declaration));
                    }
                    if !is_alias {
                        break;
                    }
                    current = self.aliased_type(*declaration).substitute(environment);
                }
                _ => break,
            }
        }
        keys
    }

    /// Whether a type is another name for a named type, or for `string`.
    fn is_alias(&self, declaration: DeclarationRef) -> bool {
        self.definition_node(declaration)
            .and_then(|node| self.type_node(node))
            .is_some_and(|node| matches!(node.kind, TypeKind::Named(_) | TypeKind::String { .. }))
    }

    /// The key of the type a helper extends.
    fn key_of_helper(&self, helper: DeclarationRef) -> Option<HelperKey> {
        let node = self.definition_node(helper)?;
        let TypeKind::Structure(structure) = &self.type_node(node)?.kind else {
            return None;
        };
        let extended = structure.helper_for?;
        let was_resolving = self.is_resolving_helpers.replace(true);
        let extended = super::resolver::Resolver::new(self, self.scope_of(helper), helper)
            .resolve_type(extended);
        self.is_resolving_helpers.set(was_resolving);
        self.helper_keys(&extended).into_iter().next()
    }

    fn exported_helpers(&self, unit: UnitKey) -> &[(HelperKey, DeclarationRef)] {
        let interface = self.interface(unit);
        if let Some(helpers) = interface.exported_helpers.get() {
            return helpers;
        }
        let helpers = self.with_keys(unit, &interface.names.helpers);
        interface.exported_helpers.get_or_init(|| helpers)
    }

    fn with_keys(
        &self,
        unit: UnitKey,
        helpers: &[DeclarationId],
    ) -> Vec<(HelperKey, DeclarationRef)> {
        helpers
            .iter()
            .map(|id| DeclarationRef::new(unit, *id))
            .filter_map(|helper| Some((self.key_of_helper(helper)?, helper)))
            .collect()
    }

    fn visible_helpers(&self, scope: &Scope) -> &VisibleHelpers {
        let interface = self.interface(scope.unit);
        let slot = if scope.in_implementation {
            &self.implementation(scope.unit).visible_helpers
        } else {
            &interface.visible_helpers
        };
        if let Some(helpers) = slot.get() {
            return helpers;
        }
        let mut result = VisibleHelpers::default();
        let mut add = |helpers: &[(HelperKey, DeclarationRef)]| {
            for (key, helper) in helpers.iter().rev() {
                let known = result.0.entry(*key).or_default();
                if !known.contains(helper) {
                    known.push(*helper);
                }
            }
        };
        let add_uses = |uses: &[Used], add: &mut dyn FnMut(&[(HelperKey, DeclarationRef)])| {
            for unit in uses.iter().rev().filter_map(|used| used.unit) {
                add(self.exported_helpers(unit));
            }
        };
        if scope.in_implementation {
            let implementation = self.implementation(scope.unit);
            add(&self.with_keys(scope.unit, &implementation.helpers));
            add_uses(&implementation.uses, &mut add);
        }
        add(self.exported_helpers(scope.unit));
        add_uses(&interface.uses, &mut add);
        for unit in interface.implicit.iter().rev() {
            add(self.exported_helpers(*unit));
        }
        slot.get_or_init(|| result)
    }

    pub(super) fn active_helpers(&self, ty: &Type, scope: &Scope) -> SmallVec<[DeclarationRef; 1]> {
        if self.is_resolving_helpers.get() {
            return SmallVec::new();
        }
        let helpers = self.visible_helpers(scope);
        if helpers.0.is_empty() {
            return SmallVec::new();
        }
        let tree = self.tree_at(scope);
        for key in self.helper_keys(ty) {
            let Some(candidates) = helpers.0.get(&key) else {
                continue;
            };
            let mut active: SmallVec<[DeclarationRef; 1]> = candidates
                .iter()
                .copied()
                .filter(|helper| {
                    helper.unit != scope.unit
                        || tree
                            .declarations
                            .get(helper.id)
                            .is_some_and(|helper| helper.name_token < scope.position)
                })
                .collect();
            if !self.uses_all_helpers(scope) {
                active.truncate(1);
            }
            if !active.is_empty() {
                return active;
            }
        }
        SmallVec::new()
    }
}
