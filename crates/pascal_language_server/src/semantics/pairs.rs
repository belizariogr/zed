//! Which body belongs to which declaration of a routine. Compares the headers as they are written:
//! the compiler demands that they agree, and while the user is editing one of them the best guess is
//! the one that is left over.

use rustc_hash::{FxHashMap, FxHashSet};

use crate::syntax::{
    Name, ParsedUnit,
    ast::{
        DeclarationId, DeclarationKind, ProcedureDeclaration, ProcedureKind, StructureType, TypeId,
        TypeKind,
    },
    name::names,
    token::TokenKind,
};

#[derive(Debug, Default)]
pub(super) struct Pairs {
    declarations: FxHashMap<DeclarationId, DeclarationId>,
    bodies: FxHashMap<DeclarationId, DeclarationId>,
    /// Bodies of methods and the type whose name is in front of theirs, also when the type does not
    /// declare the method.
    owners: FxHashMap<DeclarationId, DeclarationId>,
}

impl Pairs {
    pub fn new(tree: &ParsedUnit) -> Self {
        let mut pairs = Self::default();
        let heads = tree
            .interface
            .as_ref()
            .map_or(&[][..], |section| section.declarations.as_slice());
        let bodies = tree
            .implementation
            .as_ref()
            .map_or(&[][..], |section| section.declarations.as_slice());
        pairs.match_routines(tree, heads, bodies);
        pairs.match_methods(tree, heads, bodies);
        pairs.match_local_routines(tree);
        pairs
    }

    /// The declaration in the interface section, the class or with `forward`, given the body.
    pub fn declaration_of(&self, body: DeclarationId) -> Option<DeclarationId> {
        self.declarations.get(&body).copied()
    }

    pub fn body_of(&self, declaration: DeclarationId) -> Option<DeclarationId> {
        self.bodies.get(&declaration).copied()
    }

    /// The class of the method with this body.
    pub fn owner_of(&self, body: DeclarationId) -> Option<DeclarationId> {
        self.owners.get(&body).copied()
    }

    fn insert(&mut self, declaration: DeclarationId, body: DeclarationId) {
        self.declarations.insert(body, declaration);
        self.bodies.insert(declaration, body);
    }

    fn match_routines(
        &mut self,
        tree: &ParsedUnit,
        interface: &[DeclarationId],
        implementation: &[DeclarationId],
    ) {
        let mut heads: FxHashMap<Name, Vec<DeclarationId>> = FxHashMap::default();
        let mut bodies: FxHashMap<Name, Vec<DeclarationId>> = FxHashMap::default();
        for &id in interface {
            if let Some((name, procedure)) = routine(tree, id)
                && procedure.qualifier.is_empty()
            {
                heads.entry(name).or_default().push(id);
            }
        }
        for &id in implementation {
            if let Some((name, procedure)) = routine(tree, id)
                && procedure.qualifier.is_empty()
            {
                if procedure.has_directive("forward") {
                    heads.entry(name).or_default().push(id);
                } else {
                    bodies.entry(name).or_default().push(id);
                }
            }
        }
        for (name, bodies) in bodies {
            if let Some(heads) = heads.get(&name) {
                self.match_group(tree, heads, &bodies);
            }
        }
    }

    fn match_methods(
        &mut self,
        tree: &ParsedUnit,
        interface: &[DeclarationId],
        implementation: &[DeclarationId],
    ) {
        let mut types: FxHashMap<Name, Vec<DeclarationId>> = FxHashMap::default();
        for &id in interface.iter().chain(implementation) {
            if let Some(declaration) = tree.declarations.get(id)
                && structure_declaration(tree, id).is_some()
            {
                types.entry(declaration.name).or_default().push(id);
            }
        }
        let mut groups: FxHashMap<(DeclarationId, Name), Vec<DeclarationId>> = FxHashMap::default();
        for &id in implementation {
            let Some((name, procedure)) = routine(tree, id) else {
                continue;
            };
            let Some(owner) = find_owner(tree, &types, name, procedure) else {
                continue;
            };
            let owner = structure_declaration(tree, owner).unwrap_or(owner);
            self.owners.insert(id, owner);
            groups.entry((owner, name)).or_default().push(id);
        }
        for ((owner, name), bodies) in groups {
            let Some(structure) = structure_of(tree, owner) else {
                continue;
            };
            let heads: Vec<DeclarationId> = structure
                .members
                .iter()
                .copied()
                .filter(|member| {
                    routine(tree, *member).is_some_and(|(member_name, procedure)| {
                        member_name == name && procedure.resolution_target.is_none()
                    })
                })
                .collect();
            self.match_group(tree, &heads, &bodies);
        }
    }

    /// Nested routines can be declared with `forward` too.
    fn match_local_routines(&mut self, tree: &ParsedUnit) {
        for (_, declaration) in tree.declarations.iter() {
            if let DeclarationKind::Procedure(procedure) = &declaration.kind
                && let Some(body) = &procedure.body
                && body.declarations.iter().any(|id| {
                    routine(tree, *id).is_some_and(|(_, nested)| nested.has_directive("forward"))
                })
            {
                self.match_routines(tree, &[], &body.declarations);
            }
        }
    }

    /// `heads` and `bodies` have the same name.
    fn match_group(
        &mut self,
        tree: &ParsedUnit,
        heads: &[DeclarationId],
        bodies: &[DeclarationId],
    ) {
        if let ([head], [body]) = (heads, bodies) {
            self.insert(*head, *body);
            return;
        }
        let mut used = FxHashSet::default();
        let mut remaining: Vec<DeclarationId> = bodies.to_vec();
        let mut pass = |this: &mut Self, matches: &dyn Fn(DeclarationId, DeclarationId) -> bool| {
            remaining.retain(|body| {
                let head = heads
                    .iter()
                    .find(|head| !used.contains(*head) && matches(**head, *body));
                match head {
                    Some(head) => {
                        used.insert(*head);
                        this.insert(*head, *body);
                        false
                    }
                    None => true,
                }
            });
        };
        pass(self, &|head, body| {
            header_key(tree, head) == header_key(tree, body)
        });
        pass(self, &|head, body| {
            kind_of(tree, head) == kind_of(tree, body)
                && parameter_count(tree, head) == parameter_count(tree, body)
        });
        pass(self, &|head, body| {
            kind_of(tree, head) == kind_of(tree, body)
        });
    }
}

/// The type named by `procedure TOuter.TInner<T>.Name`.
fn find_owner(
    tree: &ParsedUnit,
    types: &FxHashMap<Name, Vec<DeclarationId>>,
    name: Name,
    procedure: &ProcedureDeclaration,
) -> Option<DeclarationId> {
    let mut candidates: Vec<DeclarationId> = Vec::new();
    for (depth, segment) in procedure.qualifier.iter().enumerate() {
        let matches = |id: &DeclarationId| {
            tree.declarations.get(*id).is_some_and(|declaration| {
                declaration.name == segment.name && structure_declaration(tree, *id).is_some()
            })
        };
        let mut found: Vec<DeclarationId> = if depth == 0 {
            types.get(&segment.name).cloned().unwrap_or_default()
        } else {
            candidates
                .iter()
                .filter_map(|outer| {
                    structure_declaration(tree, *outer).and_then(|id| structure_of(tree, id))
                })
                .flat_map(|structure| structure.members.iter().copied())
                .filter(matches)
                .collect()
        };
        // `TFoo<T>` and `TFoo` can exist side by side, and forward declarations have the name of
        // the class too.
        found.sort_by_key(|id| {
            let is_forward = structure_declaration(tree, *id)
                .and_then(|id| structure_of(tree, id))
                .is_none_or(|structure| structure.is_forward);
            let arity = match tree.declarations.get(*id).map(|found| &found.kind) {
                Some(DeclarationKind::Type(ty)) => ty.type_parameters.len(),
                _ => 0,
            };
            (is_forward, arity != segment.arguments.len())
        });
        candidates = found;
    }
    let declares = |id: &&DeclarationId| {
        structure_declaration(tree, **id)
            .and_then(|id| structure_of(tree, id))
            .is_some_and(|structure| {
                structure
                    .members
                    .iter()
                    .any(|member| routine(tree, *member).is_some_and(|(member, _)| member == name))
            })
    };
    candidates
        .iter()
        .find(declares)
        .or(candidates.first())
        .copied()
}

pub(super) fn routine(
    tree: &ParsedUnit,
    id: DeclarationId,
) -> Option<(Name, &ProcedureDeclaration)> {
    let declaration = tree.declarations.get(id)?;
    match &declaration.kind {
        DeclarationKind::Procedure(procedure) => Some((declaration.name, procedure)),
        _ => None,
    }
}

pub(super) fn structure_of(tree: &ParsedUnit, id: DeclarationId) -> Option<&StructureType> {
    let DeclarationKind::Type(ty) = &tree.declarations.get(id)?.kind else {
        return None;
    };
    match &tree.types.get(ty.definition?)?.kind {
        TypeKind::Structure(structure) => Some(structure),
        _ => None,
    }
}

/// The class or record a type name stands for, following `TReader = THandler`.
fn structure_declaration(tree: &ParsedUnit, id: DeclarationId) -> Option<DeclarationId> {
    let mut current = id;
    for _ in 0..16 {
        if structure_of(tree, current).is_some() {
            return Some(current);
        }
        current = alias_target(tree, current)?;
    }
    None
}

fn alias_target(tree: &ParsedUnit, id: DeclarationId) -> Option<DeclarationId> {
    let DeclarationKind::Type(ty) = &tree.declarations.get(id)?.kind else {
        return None;
    };
    let TypeKind::Named(segments) = &tree.types.get(ty.definition?)?.kind else {
        return None;
    };
    let name = segments.last()?.name;
    let mut alias = None;
    for (found, declaration) in tree.declarations.iter() {
        if found == id || declaration.name != name {
            continue;
        }
        if structure_of(tree, found).is_some() {
            return Some(found);
        }
        if matches!(declaration.kind, DeclarationKind::Type(_)) {
            alias.get_or_insert(found);
        }
    }
    alias
}

/// Constructors, destructors and operators can not be exchanged for other routines, and class
/// constructors not for instance constructors.
fn kind_of(tree: &ParsedUnit, id: DeclarationId) -> Option<(ProcedureKind, bool)> {
    let (_, procedure) = routine(tree, id)?;
    Some(match procedure.kind {
        ProcedureKind::Procedure | ProcedureKind::Function => (ProcedureKind::Procedure, false),
        kind => (kind, procedure.is_class_member),
    })
}

fn parameter_count(tree: &ParsedUnit, id: DeclarationId) -> usize {
    routine(tree, id).map_or(0, |(_, procedure)| procedure.parameters.len())
}

/// Two headers with equal keys declare the same routine. Names, modifiers and default values of
/// parameters do not matter.
pub(super) fn header_key(tree: &ParsedUnit, id: DeclarationId) -> String {
    let mut key = String::new();
    let Some((_, procedure)) = routine(tree, id) else {
        return key;
    };
    key.push_str(match kind_of(tree, id) {
        Some((ProcedureKind::Constructor, true)) => "class constructor",
        Some((ProcedureKind::Constructor, false)) => "constructor",
        Some((ProcedureKind::Destructor, true)) => "class destructor",
        Some((ProcedureKind::Destructor, false)) => "destructor",
        Some((ProcedureKind::Operator, _)) => "operator",
        _ => "",
    });
    for parameter in &procedure.parameters {
        key.push('(');
        if let Some(DeclarationKind::Parameter(parameter)) = tree
            .declarations
            .get(*parameter)
            .map(|declaration| &declaration.kind)
            && let Some(ty) = parameter.ty
        {
            write_type_key(tree, ty, &mut key, 0);
        }
        key.push(')');
    }
    if procedure.kind == ProcedureKind::Operator
        && let Some(result) = procedure.result
    {
        key.push(':');
        write_type_key(tree, result, &mut key, 0);
    }
    key
}

fn write_type_key(tree: &ParsedUnit, ty: TypeId, key: &mut String, depth: usize) {
    let Some(node) = tree.types.get(ty) else {
        return;
    };
    if depth > 16 {
        return;
    }
    match &node.kind {
        TypeKind::Named(segments) => {
            // The unit or the outer class in front of the name can be left out.
            if let Some(segment) = segments.last() {
                key.push_str(segment.name.as_str());
                for argument in &segment.arguments {
                    key.push('<');
                    write_type_key(tree, *argument, key, depth + 1);
                }
            }
        }
        TypeKind::Array {
            indexes, element, ..
        } if indexes.is_empty() => {
            key.push_str("array of ");
            write_type_key(tree, *element, key, depth + 1);
        }
        TypeKind::Pointer { target } => {
            key.push('^');
            write_type_key(tree, *target, key, depth + 1);
        }
        _ => {
            for index in node.span.start.0..node.span.end.0 {
                let Some(token) = tree.tokens.get(index as usize) else {
                    break;
                };
                if token.kind == TokenKind::Identifier && token.name == names::SPECIALIZE {
                    continue;
                }
                if token.name.is_empty() {
                    key.push_str(tree.text(token.range()));
                } else {
                    key.push_str(token.name.as_str());
                }
                key.push(' ');
            }
        }
    }
}
