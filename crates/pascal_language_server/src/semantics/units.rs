//! What is known about the names of one unit. Values of these types are shared by all threads and
//! filled in while they are needed.

use std::sync::{Arc, OnceLock};

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use super::{
    pairs::Pairs,
    resolution::Resolution,
    types::{DeclarationRef, Primitive, Signature, Type},
};
use crate::{
    syntax::{
        Name, ParsedUnit,
        ast::{DeclarationId, DeclarationKind, StructureKind, StructureType, TypeId, TypeKind},
    },
    workspace::{ResolvedUse, UnitKey},
};

/// Declarations by name, those with the same name in source order.
#[derive(Debug, Default)]
pub(super) struct NameTable {
    entries: Box<[(Name, DeclarationId)]>,
}

impl NameTable {
    fn new(mut entries: Vec<(Name, DeclarationId)>) -> Self {
        entries.retain(|(name, _)| !name.is_empty());
        entries.sort_unstable();
        entries.dedup();
        Self {
            entries: entries.into(),
        }
    }

    pub fn get(&self, name: Name) -> &[(Name, DeclarationId)] {
        let start = self.entries.partition_point(|(entry, _)| *entry < name);
        let rest = self.entries.get(start..).unwrap_or_default();
        let count = rest.iter().take_while(|(entry, _)| *entry == name).count();
        rest.get(..count).unwrap_or_default()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (Name, DeclarationId)> {
        self.entries.iter().copied()
    }
}

/// Values computed on demand, one per id. Several threads can compute the same value, all get the
/// first one that was stored.
pub(super) struct LazyArray<T> {
    chunks: Box<[OnceLock<Box<[OnceLock<T>]>>]>,
}

const CHUNK_SIZE: usize = 32;

impl<T> Default for LazyArray<T> {
    fn default() -> Self {
        Self::new(0)
    }
}

impl<T> LazyArray<T> {
    pub fn new(length: usize) -> Self {
        Self {
            chunks: std::iter::repeat_with(OnceLock::new)
                .take(length.div_ceil(CHUNK_SIZE))
                .collect(),
        }
    }

    pub fn get(&self, index: usize) -> Option<&T> {
        self.chunks
            .get(index / CHUNK_SIZE)?
            .get()?
            .get(index % CHUNK_SIZE)?
            .get()
    }

    /// Returns the value that counts, or the given one when the index is out of range.
    pub fn store(&self, index: usize, value: T) -> Result<&T, T> {
        let Some(chunk) = self.chunks.get(index / CHUNK_SIZE) else {
            return Err(value);
        };
        let chunk = chunk.get_or_init(|| {
            std::iter::repeat_with(OnceLock::new)
                .take(CHUNK_SIZE)
                .collect()
        });
        match chunk.get(index % CHUNK_SIZE) {
            Some(slot) => Ok(slot.get_or_init(|| value)),
            None => Err(value),
        }
    }
}

/// Facts about the declarations and types with ids from `first_declaration` and `first_type` on.
#[derive(Default)]
pub(super) struct Facts {
    pub first_declaration: usize,
    pub first_type: usize,
    /// The type of a variable, property, constant, ..., and what a type name stands for.
    pub types: LazyArray<Type>,
    pub signatures: LazyArray<Arc<Signature>>,
    pub structures: LazyArray<Arc<StructureInfo>>,
}

impl Facts {
    fn new(
        first_declaration: usize,
        declaration_count: usize,
        first_type: usize,
        type_count: usize,
    ) -> Self {
        Self {
            first_declaration,
            first_type,
            types: LazyArray::new(declaration_count.saturating_sub(first_declaration)),
            signatures: LazyArray::new(declaration_count.saturating_sub(first_declaration)),
            structures: LazyArray::new(type_count.saturating_sub(first_type)),
        }
    }
}

/// The members and ancestors of a class, record, interface, ...
#[derive(Debug, Default)]
pub(super) struct StructureInfo {
    pub kind: Option<StructureKind>,
    /// Members, and the values of enumerations declared by them.
    pub names: NameTable,
    /// In terms of the parameters of the structure itself. The implicit ancestor is included. For
    /// classes only the class, for interfaces all of them.
    pub ancestors: Vec<Type>,
    /// The interfaces a class implements.
    pub interfaces: Vec<Type>,
    pub helper_for: Option<Type>,
    /// Members may be missing because an ancestor could not be found.
    pub has_unknown_ancestor: bool,
    pub default_properties: SmallVec<[DeclarationId; 1]>,
}

impl StructureInfo {
    pub fn is_helper(&self) -> bool {
        self.kind.is_some_and(StructureKind::is_helper)
    }
}

/// Which types a helper extends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum HelperKey {
    Primitive(Primitive),
    Declaration(DeclarationRef),
}

/// The helpers visible in a section, for each type the one that counts first.
#[derive(Debug, Default)]
pub(super) struct VisibleHelpers(pub FxHashMap<HelperKey, SmallVec<[DeclarationRef; 1]>>);

/// An entry of a `uses` clause.
#[derive(Clone, Debug)]
pub(super) struct Used {
    pub parts: SmallVec<[Name; 2]>,
    pub unit: Option<UnitKey>,
    pub clause: usize,
    pub index: usize,
}

impl Used {
    pub fn new(used: &ResolvedUse) -> Self {
        Self {
            parts: used.name.split('.').map(Name::new).collect(),
            unit: used.unit,
            clause: used.clause,
            index: used.index,
        }
    }
}

/// Depends on the tokens of the interface section only.
#[derive(Debug, Default)]
pub(super) struct InterfaceNames {
    pub names: NameTable,
    pub helpers: Vec<DeclarationId>,
    /// Ids from here on belong to the implementation section.
    pub declaration_count: usize,
    pub type_count: usize,
}

impl InterfaceNames {
    pub fn new(tree: &ParsedUnit) -> Self {
        let Some(section) = &tree.interface else {
            return Self::default();
        };
        let end = tree
            .implementation
            .as_ref()
            .map(|section| section.span.start);
        let declaration_count = match end {
            Some(end) => tree
                .declarations
                .iter()
                .position(|(_, declaration)| declaration.name_token >= end)
                .unwrap_or(tree.declarations.len()),
            None => tree.declarations.len(),
        };
        let type_count = match end {
            Some(end) => tree
                .types
                .iter()
                .position(|(_, node)| node.span.start >= end)
                .unwrap_or(tree.types.len()),
            None => tree.types.len(),
        };
        let mut names = Vec::new();
        let mut helpers = Vec::new();
        collect_section(tree, &section.declarations, &mut names, &mut helpers);
        Self {
            names: NameTable::new(names),
            helpers,
            declaration_count,
            type_count,
        }
    }
}

/// The interface section as other units see it. Depends on the interfaces of all units.
#[derive(Default)]
pub(super) struct InterfaceData {
    pub names: Arc<InterfaceNames>,
    pub uses: Vec<Used>,
    /// The last one is searched first.
    pub implicit: Arc<[UnitKey]>,
    pub facts: Facts,
    /// The helpers this unit offers to its users.
    pub exported_helpers: OnceLock<Vec<(HelperKey, DeclarationRef)>>,
    pub visible_helpers: OnceLock<VisibleHelpers>,
}

impl InterfaceData {
    pub fn new(names: Arc<InterfaceNames>, uses: Vec<Used>, implicit: Arc<[UnitKey]>) -> Self {
        Self {
            facts: Facts::new(0, names.declaration_count, 0, names.type_count),
            names,
            uses,
            implicit,
            exported_helpers: OnceLock::new(),
            visible_helpers: OnceLock::new(),
        }
    }
}

/// The implementation section, or everything in a program.
#[derive(Default)]
pub(super) struct ImplementationData {
    pub names: NameTable,
    pub helpers: Vec<DeclarationId>,
    pub uses: Vec<Used>,
    pub facts: Facts,
    pub visible_helpers: OnceLock<VisibleHelpers>,
    pub pairs: Pairs,
    /// Of the routines with a body at unit level.
    pub bodies: LazyArray<Arc<Resolution>>,
    /// Uses clause and declarations of the interface section, and of the implementation section
    /// without bodies.
    pub interface: OnceLock<Arc<Resolution>>,
    pub implementation: OnceLock<Arc<Resolution>>,
    pub initialization: OnceLock<Arc<Resolution>>,
}

impl ImplementationData {
    pub fn new(tree: &ParsedUnit, interface: &InterfaceNames, uses: Vec<Used>) -> Self {
        let pairs = Pairs::new(tree);
        let mut names = Vec::new();
        let mut helpers = Vec::new();
        if let Some(section) = &tree.implementation {
            collect_section(tree, &section.declarations, &mut names, &mut helpers);
        }
        // The body of a routine is not a second declaration of it.
        names.retain(|(_, id)| pairs.declaration_of(*id).is_none());
        Self {
            names: NameTable::new(names),
            helpers,
            uses,
            facts: Facts::new(
                interface.declaration_count,
                tree.declarations.len(),
                interface.type_count,
                tree.types.len(),
            ),
            visible_helpers: OnceLock::new(),
            pairs,
            bodies: LazyArray::new(tree.declarations.len()),
            interface: OnceLock::new(),
            implementation: OnceLock::new(),
            initialization: OnceLock::new(),
        }
    }
}

/// The names a list of declarations adds to its scope.
pub(super) fn collect_section(
    tree: &ParsedUnit,
    declarations: &[DeclarationId],
    names: &mut Vec<(Name, DeclarationId)>,
    helpers: &mut Vec<DeclarationId>,
) {
    for &id in declarations {
        let Some(declaration) = tree.declarations.get(id) else {
            continue;
        };
        match &declaration.kind {
            DeclarationKind::Procedure(procedure) => {
                if procedure.qualifier.is_empty() {
                    names.push((declaration.name, id));
                }
                continue;
            }
            DeclarationKind::Type(ty) => {
                if let Some(definition) = ty.definition {
                    let is_helper = tree.types.get(definition).is_some_and(|node| {
                        matches!(&node.kind, TypeKind::Structure(structure)
                            if structure.kind.is_helper())
                    });
                    if is_helper {
                        helpers.push(id);
                    }
                    collect_helpers(tree, definition, helpers, 0);
                    collect_enumeration_values(tree, definition, names, 0);
                }
            }
            DeclarationKind::Variable(variable) => {
                if let Some(ty) = variable.ty {
                    collect_enumeration_values(tree, ty, names, 0);
                }
            }
            DeclarationKind::Constant(constant) => {
                if let Some(ty) = constant.ty {
                    collect_enumeration_values(tree, ty, names, 0);
                }
            }
            _ => {}
        }
        names.push((declaration.name, id));
    }
}

/// Helpers can be nested in classes and are active outside of them all the same.
fn collect_helpers(
    tree: &ParsedUnit,
    definition: TypeId,
    helpers: &mut Vec<DeclarationId>,
    depth: usize,
) {
    let Some(TypeKind::Structure(structure)) = tree.types.get(definition).map(|node| &node.kind)
    else {
        return;
    };
    if depth > 8 {
        return;
    }
    for &member in &structure.members {
        let Some(DeclarationKind::Type(ty)) = tree
            .declarations
            .get(member)
            .map(|declaration| &declaration.kind)
        else {
            continue;
        };
        let Some(definition) = ty.definition else {
            continue;
        };
        if let Some(TypeKind::Structure(nested)) = tree.types.get(definition).map(|node| &node.kind)
        {
            if nested.kind.is_helper() {
                helpers.push(member);
            }
            collect_helpers(tree, definition, helpers, depth + 1);
        }
    }
}

/// The values of enumerations are visible beside the type that contains them.
fn collect_enumeration_values(
    tree: &ParsedUnit,
    ty: TypeId,
    names: &mut Vec<(Name, DeclarationId)>,
    depth: usize,
) {
    let Some(node) = tree.types.get(ty) else {
        return;
    };
    if depth > 16 {
        return;
    }
    match &node.kind {
        TypeKind::Enumeration { values, scoped } if !scoped => {
            names.extend(values.iter().filter_map(|value| {
                let declaration = tree.declarations.get(*value)?;
                Some((declaration.name, *value))
            }));
        }
        TypeKind::Set { element, .. } => {
            collect_enumeration_values(tree, *element, names, depth + 1);
        }
        TypeKind::Array {
            indexes, element, ..
        } => {
            for index in indexes {
                collect_enumeration_values(tree, *index, names, depth + 1);
            }
            collect_enumeration_values(tree, *element, names, depth + 1);
        }
        TypeKind::File {
            element: Some(element),
        } => collect_enumeration_values(tree, *element, names, depth + 1),
        TypeKind::Structure(structure) => {
            for member in &structure.members {
                let ty = match tree
                    .declarations
                    .get(*member)
                    .map(|declaration| &declaration.kind)
                {
                    Some(DeclarationKind::Variable(variable)) => variable.ty,
                    Some(DeclarationKind::Type(ty)) => ty.definition,
                    _ => None,
                };
                if let Some(ty) = ty {
                    collect_enumeration_values(tree, ty, names, depth + 1);
                }
            }
            for selector in &structure.variant_selectors {
                collect_enumeration_values(tree, *selector, names, depth + 1);
            }
        }
        _ => {}
    }
}

pub(super) fn structure_names(tree: &ParsedUnit, structure: &StructureType) -> NameTable {
    let mut names = Vec::new();
    collect_section(tree, &structure.members, &mut names, &mut Vec::new());
    for selector in &structure.variant_selectors {
        collect_enumeration_values(tree, *selector, &mut names, 0);
    }
    NameTable::new(names)
}
