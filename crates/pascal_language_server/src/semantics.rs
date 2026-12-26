//! Name resolution and type inference.
//!
//! Everything is a query of [`Semantics`], a view of the workspace for one request on one thread.
//! Creating one is cheap. The results are cached in the workspace as long as what they depend on
//! does not change, so asking twice costs nothing.
//!
//! * [`Semantics::resolution_at`], [`Semantics::resolutions`]: what each identifier of a part of a unit
//!   refers to and the types of all expressions. Most features are views of a [`Resolution`].
//! * [`Semantics::reference_at`]: the same for one token.
//! * [`Semantics::position`], [`Semantics::visible_symbols`], [`Semantics::members_of`]: for
//!   completion and signature help.
//! * [`Semantics::render_declaration`], [`Semantics::render_type`], [`Semantics::documentation`]: text.
//! * [`Semantics::counterpart`], [`Semantics::inherited_method`], [`Semantics::descendants`], ...:
//!   declarations which belong together.
//!
//! What can not be resolved has the type [`Type::Unknown`] and no reference.

mod builtins;
mod declarations;
mod documentation;
mod expressions;
mod helpers;
mod lookup;
mod members;
mod overloads;
mod pairs;
mod queries;
mod render;
mod resolution;
mod resolver;
mod scope;
mod search;
mod statements;
#[cfg(test)]
mod tests;
mod types;
mod units;

use std::{
    cell::{Cell, OnceCell, RefCell},
    rc::Rc,
    sync::{Arc, LazyLock},
};

use rustc_hash::{FxHashMap, FxHashSet};

pub use builtins::{Builtin, BuiltinKind, all as all_builtins, builtin};
pub use members::Member;
pub use queries::{Call, ExpressionInfo, Part, Position, Receiver};
pub use render::source_text;
pub use resolution::{Access, Definition, Reference, Resolution, Unresolved};
pub use scope::{Scope, Symbol, SymbolKind, SymbolOrigin};
pub use types::{
    ArrayType, DeclarationRef, Environment, Parameter, Primitive, PrimitiveClass, Signature, Type,
    TypeRef,
};

use crate::{
    syntax::{
        Name, ParsedUnit,
        ast::{Declaration, DeclarationKind, ParseDepth, ProcedureDeclaration, TypeNode},
    },
    workspace::{Cancellable, Cancelled, Dependencies, UnitKey, Workspace},
};
use lookup::Group;
use units::{ImplementationData, InterfaceData, InterfaceNames, Used};

#[derive(Default)]
struct UnitCell {
    interface_tree: OnceCell<Arc<ParsedUnit>>,
    full_tree: OnceCell<Arc<ParsedUnit>>,
    interface: OnceCell<Arc<InterfaceData>>,
    implementation: OnceCell<Arc<ImplementationData>>,
}

const UNITS_PER_CHUNK: usize = 128;
const CHUNKS: usize = 2048;

/// What a computation in progress is about, to notice when it needs itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Task {
    Type(DeclarationRef),
    Signature(DeclarationRef),
    Structure(TypeRef),
    Body(DeclarationRef),
}

type UsedGroups = Rc<[Group]>;

/// See the module documentation.
pub struct Semantics<'w> {
    workspace: &'w Workspace,
    /// References into the cells live as long as the session, so nothing is ever removed.
    units: Box<[OnceCell<Box<[UnitCell]>>]>,
    is_cancelled: Cell<bool>,
    in_progress: RefCell<FxHashSet<Task>>,
    /// A computation needed itself. What was derived from the incomplete result must not be cached.
    met_cycle: Cell<bool>,
    depth: Cell<usize>,
    used_groups: RefCell<FxHashMap<(UnitKey, bool, Name), UsedGroups>>,
    /// Resolving the type a helper extends must not look at helpers of that type.
    is_resolving_helpers: Cell<bool>,
}

/// Nested computations use the stack, and broken code can nest them without end.
const MAX_DEPTH: usize = 200;

impl<'w> Semantics<'w> {
    pub fn new(workspace: &'w Workspace) -> Self {
        Self {
            workspace,
            units: std::iter::repeat_with(OnceCell::new).take(CHUNKS).collect(),
            is_cancelled: Cell::new(false),
            in_progress: RefCell::default(),
            met_cycle: Cell::new(false),
            depth: Cell::new(0),
            used_groups: RefCell::default(),
            is_resolving_helpers: Cell::new(false),
        }
    }

    pub fn workspace(&self) -> &'w Workspace {
        self.workspace
    }

    /// Results are incomplete after a cancellation, so every public query ends with this.
    fn finish<T>(&self, value: T) -> Cancellable<T> {
        if self.is_cancelled.get() {
            Err(Cancelled)
        } else {
            Ok(value)
        }
    }

    fn check_cancelled(&self) -> bool {
        if !self.is_cancelled.get() && self.workspace.check_cancelled().is_err() {
            self.is_cancelled.set(true);
        }
        self.is_cancelled.get()
    }

    fn cell(&self, unit: UnitKey) -> &UnitCell {
        static MISSING: LazyLock<()> = LazyLock::new(|| {
            log::error!(
                "the session is limited to {} units",
                CHUNKS * UNITS_PER_CHUNK
            );
        });
        let index = unit.index();
        let chunk = match self.units.get(index / UNITS_PER_CHUNK) {
            Some(chunk) => chunk,
            None => {
                LazyLock::force(&MISSING);
                &self.units[0]
            }
        };
        let chunk = chunk.get_or_init(|| {
            std::iter::repeat_with(UnitCell::default)
                .take(UNITS_PER_CHUNK)
                .collect()
        });
        &chunk[index % UNITS_PER_CHUNK]
    }

    /// The syntax tree of a unit, at least of its interface.
    pub fn interface_tree(&self, unit: UnitKey) -> &ParsedUnit {
        let cell = self.cell(unit);
        if let Some(tree) = cell.full_tree.get() {
            return tree;
        }
        cell.interface_tree
            .get_or_init(|| self.workspace.parsed(unit, ParseDepth::Interface))
    }

    /// The syntax tree of a whole unit.
    pub fn tree(&self, unit: UnitKey) -> &ParsedUnit {
        self.cell(unit)
            .full_tree
            .get_or_init(|| self.workspace.parsed(unit, ParseDepth::Full))
    }

    fn interface(&self, unit: UnitKey) -> &InterfaceData {
        self.cell(unit).interface.get_or_init(|| {
            self.workspace
                .memoize(unit, Dependencies::Interfaces, || {
                    let names = self
                        .workspace
                        .memoize(unit, Dependencies::OwnInterface, || {
                            Ok(InterfaceNames::new(self.interface_tree(unit)))
                        })?;
                    let uses = self.workspace.used_units(unit, ParseDepth::Interface);
                    Ok(InterfaceData::new(
                        names,
                        uses.interface.iter().map(Used::new).collect(),
                        self.workspace.implicit_units(unit),
                    ))
                })
                .unwrap_or_else(|_| {
                    self.is_cancelled.set(true);
                    Arc::default()
                })
        })
    }

    fn implementation(&self, unit: UnitKey) -> &ImplementationData {
        self.cell(unit).implementation.get_or_init(|| {
            let interface = self.interface(unit).names.clone();
            self.workspace
                .memoize(unit, Dependencies::OwnContentAndInterfaces, || {
                    let uses = self.workspace.used_units(unit, ParseDepth::Full);
                    Ok(ImplementationData::new(
                        self.tree(unit),
                        &interface,
                        uses.implementation.iter().map(Used::new).collect(),
                    ))
                })
                .unwrap_or_else(|_| {
                    self.is_cancelled.set(true);
                    Arc::default()
                })
        })
    }

    /// Whether a declaration is in the implementation section or in a program.
    fn is_in_implementation(&self, declaration: DeclarationRef) -> bool {
        declaration.id.0 as usize >= self.interface(declaration.unit).names.declaration_count
    }

    /// The tree with a declaration.
    pub fn tree_of(&self, declaration: DeclarationRef) -> &ParsedUnit {
        if self.is_in_implementation(declaration) {
            self.tree(declaration.unit)
        } else {
            self.interface_tree(declaration.unit)
        }
    }

    /// `None` only for references from an older version of the unit.
    pub fn declaration(&self, declaration: DeclarationRef) -> Option<&Declaration> {
        self.tree_of(declaration).declarations.get(declaration.id)
    }

    fn type_node(&self, ty: TypeRef) -> Option<&TypeNode> {
        let is_implementation = ty.id.0 as usize >= self.interface(ty.unit).names.type_count;
        let tree = if is_implementation {
            self.tree(ty.unit)
        } else {
            self.interface_tree(ty.unit)
        };
        tree.types.get(ty.id)
    }

    pub fn routine(&self, declaration: DeclarationRef) -> Option<&ProcedureDeclaration> {
        match &self.declaration(declaration)?.kind {
            DeclarationKind::Procedure(procedure) => Some(procedure),
            _ => None,
        }
    }

    pub fn parent(&self, declaration: DeclarationRef) -> Option<DeclarationRef> {
        let parent = self.declaration(declaration)?.parent?;
        Some(DeclarationRef::new(declaration.unit, parent))
    }

    /// Runs a computation unless it is in progress already or nested too deeply. The flag tells
    /// whether the result may be cached.
    fn guarded<T>(&self, task: Task, compute: impl FnOnce() -> T) -> Option<(T, bool)> {
        if self.is_cancelled.get()
            || self.depth.get() >= MAX_DEPTH
            || !self.in_progress.borrow_mut().insert(task)
        {
            self.met_cycle.set(true);
            return None;
        }
        self.depth.set(self.depth.get() + 1);
        let result = compute();
        self.depth.set(self.depth.get() - 1);
        let mut in_progress = self.in_progress.borrow_mut();
        in_progress.remove(&task);
        let is_outermost = in_progress.is_empty();
        let is_reliable = !self.met_cycle.get() || is_outermost;
        if is_outermost {
            self.met_cycle.set(false);
        }
        Some((result, is_reliable && !self.is_cancelled.get()))
    }
}
