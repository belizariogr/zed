//! The table of all units, contexts and parse results. It only ever grows, so keys stay valid.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
};

use arc_swap::{ArcSwap, ArcSwapOption};
use parking_lot::{Mutex, RwLock};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::{
    project::context::{CompilationContext, ContextKey, ContextSettings, Installation},
    syntax::{ParsedUnit, ast::ParseDepth},
};

use super::{
    ContextId, UnitKey, append_vec::AppendVec, files::file_key, memo::Memos,
    parsing::approximate_size, symbols::SymbolTable,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct SlotId(pub u32);

struct ContextRecord {
    context: ArcSwap<CompilationContext>,
    is_retired: AtomicBool,
}

pub(super) struct UnitRecord {
    pub path: Arc<Path>,
    pub context: ContextId,
    pub slot: SlotId,
    pub memos: Memos,
}

/// What is known about the text of a unit parsed with certain options. Contexts which only differ
/// in where they find other units share it.
pub(super) struct ParseSlot {
    pub path: Arc<Path>,
    /// One of the contexts the slot is for.
    context: AtomicU32,
    /// At most one of the trees is set.
    interface: ArcSwapOption<ParsedUnit>,
    full: ArcSwapOption<ParsedUnit>,
    /// Held while parsing, so that nobody else does the same work.
    pub computing: Mutex<()>,
    pub last_used: AtomicU64,
    /// Whether something may have been computed from the interface since contexts have changed the
    /// last time. Only then others have to be told when it changes.
    pub is_tracked: AtomicBool,
    pub content_revision: AtomicU64,
    pub state: Mutex<SlotState>,
}

#[derive(Default)]
pub(super) struct SlotState {
    pub units: SmallVec<[UnitKey; 1]>,
    /// Survives the tree, to notice whether the next one differs.
    pub interface_fingerprint: Option<u64>,
    /// The depth of the tree which has been dropped because of an edit.
    pub dropped_depth: Option<ParseDepth>,
    /// Lowercase file names in include and resource directives.
    pub referenced_files: Box<[Box<str>]>,
    pub interface_symbols: Option<Arc<SymbolTable>>,
    pub workspace_symbols: Option<Arc<SymbolTable>>,
}

impl ParseSlot {
    fn new(path: Arc<Path>, context: ContextId) -> Self {
        Self {
            path,
            context: AtomicU32::new(context.0),
            interface: ArcSwapOption::empty(),
            full: ArcSwapOption::empty(),
            computing: Mutex::new(()),
            last_used: AtomicU64::new(0),
            is_tracked: AtomicBool::new(false),
            content_revision: AtomicU64::new(1),
            state: Mutex::default(),
        }
    }

    pub fn context(&self) -> ContextId {
        ContextId(self.context.load(Ordering::Relaxed))
    }

    /// The context of the last user, as others may be out of use.
    pub fn set_context(&self, context: ContextId) {
        if self.context.load(Ordering::Relaxed) != context.0 {
            self.context.store(context.0, Ordering::Relaxed);
        }
    }

    pub fn tree(&self, depth: ParseDepth) -> Option<Arc<ParsedUnit>> {
        let full = self.full.load();
        if full.is_some() {
            return arc_swap::Guard::into_inner(full);
        }
        match depth {
            ParseDepth::Interface => self.interface.load_full(),
            ParseDepth::Full => None,
        }
    }

    pub fn full_tree_size(&self) -> Option<usize> {
        self.full.load().as_deref().map(approximate_size)
    }

    pub fn set_tree(&self, tree: Arc<ParsedUnit>, full_size: &AtomicUsize) {
        match tree.depth {
            ParseDepth::Interface => self.interface.store(Some(tree)),
            ParseDepth::Full => {
                full_size.fetch_add(approximate_size(&tree), Ordering::Relaxed);
                self.subtract(self.full.swap(Some(tree)), full_size);
                self.interface.store(None);
            }
        }
    }

    /// Returns the depth of the tree there was.
    pub fn drop_trees(&self, full_size: &AtomicUsize) -> Option<ParseDepth> {
        let had_interface = self.interface.swap(None).is_some();
        if self.drop_full_tree(full_size) {
            Some(ParseDepth::Full)
        } else {
            had_interface.then_some(ParseDepth::Interface)
        }
    }

    pub fn drop_full_tree(&self, full_size: &AtomicUsize) -> bool {
        let tree = self.full.swap(None);
        let had_tree = tree.is_some();
        self.subtract(tree, full_size);
        had_tree
    }

    fn subtract(&self, tree: Option<Arc<ParsedUnit>>, full_size: &AtomicUsize) {
        if let Some(tree) = tree {
            full_size.fetch_sub(approximate_size(&tree), Ordering::Relaxed);
        }
    }
}

#[derive(Default)]
struct PathEntry {
    units: SmallVec<[(ContextId, UnitKey); 1]>,
    /// By the fingerprint of the parse options.
    slots: SmallVec<[(u64, SlotId); 1]>,
}

#[derive(Default)]
struct KnownContexts {
    by_value: FxHashMap<(ContextKey, u64), ContextId>,
    /// A shortcut, valid as the table keeps the contexts alive.
    by_address: FxHashMap<usize, ContextId>,
}

#[derive(Default)]
pub(super) struct UnitTable {
    contexts: AppendVec<ContextRecord>,
    known_contexts: RwLock<KnownContexts>,
    pub units: AppendVec<UnitRecord>,
    pub slots: AppendVec<ParseSlot>,
    by_path: RwLock<FxHashMap<Arc<Path>, PathEntry>>,
    /// Which slots have to be parsed again when a file changes.
    slots_by_file: RwLock<FxHashMap<Arc<Path>, SmallVec<[SlotId; 1]>>>,
}

impl UnitTable {
    pub fn intern_context(&self, context: &Arc<CompilationContext>) -> ContextId {
        let address = Arc::as_ptr(context) as usize;
        if let Some(id) = self.known_contexts.read().by_address.get(&address) {
            return *id;
        }
        let mut known = self.known_contexts.write();
        let value = (context.key.clone(), context.fingerprint);
        if let Some(id) = known.by_value.get(&value).copied() {
            // The same options as before, but resolving names against the current files.
            if let Some(record) = self.contexts.get(id.0) {
                record.is_retired.store(false, Ordering::Release);
                let old = record.context.swap(context.clone());
                known.by_address.remove(&(Arc::as_ptr(&old) as usize));
            }
            known.by_address.insert(address, id);
            return id;
        }
        let id = ContextId(self.contexts.push(ContextRecord {
            context: ArcSwap::new(context.clone()),
            is_retired: AtomicBool::new(false),
        }));
        known.by_value.insert(value, id);
        known.by_address.insert(address, id);
        id
    }

    /// Lets go of an installation that is no longer used. Contexts which exist in the new one too
    /// come back with the next [`Self::intern_context`].
    pub fn retire_contexts(&mut self) {
        let installation = Arc::new(Installation::default());
        self.known_contexts.get_mut().by_address.clear();
        for record in self.contexts.iter() {
            record.is_retired.store(true, Ordering::Release);
            let key = record.context.load().key.clone();
            record.context.store(CompilationContext::new(
                installation.clone(),
                key,
                ContextSettings::default(),
            ));
        }
    }

    pub fn context(&self, id: ContextId) -> Option<Arc<CompilationContext>> {
        self.contexts
            .get(id.0)
            .map(|record| record.context.load_full())
    }

    pub fn current_context(&self, id: ContextId) -> Option<Arc<CompilationContext>> {
        self.contexts
            .get(id.0)
            .filter(|record| !record.is_retired.load(Ordering::Acquire))
            .map(|record| record.context.load_full())
    }

    pub fn unit_key(&self, path: &Path, context: &Arc<CompilationContext>) -> UnitKey {
        let context_id = self.intern_context(context);
        let key = file_key(path);
        let find = |entry: &PathEntry| {
            entry
                .units
                .iter()
                .find(|(known, _)| *known == context_id)
                .map(|(_, unit)| *unit)
        };
        if let Some(unit) = self.by_path.read().get(&*key).and_then(find) {
            return unit;
        }
        let fingerprint = context.parse_fingerprint();
        let mut by_path = self.by_path.write();
        let entry = by_path.entry(Arc::from(&*key)).or_default();
        if let Some(unit) = find(entry) {
            return unit;
        }
        let path: Arc<Path> = path.into();
        let known_slot = entry
            .slots
            .iter()
            .find(|(known, _)| *known == fingerprint)
            .map(|(_, slot)| *slot);
        let slot = known_slot.unwrap_or_else(|| {
            let slot = SlotId(self.slots.push(ParseSlot::new(path.clone(), context_id)));
            entry.slots.push((fingerprint, slot));
            slot
        });
        let unit = UnitKey(self.units.push(UnitRecord {
            path: path.clone(),
            context: context_id,
            slot,
            memos: Memos::default(),
        }));
        entry.units.push((context_id, unit));
        drop(by_path);
        if let Some(slot) = self.slots.get(slot.0) {
            slot.state.lock().units.push(unit);
        }
        self.register_files(slot, [&*path]);
        unit
    }

    pub fn register_files<'a>(&self, slot: SlotId, files: impl IntoIterator<Item = &'a Path>) {
        for file in files {
            let key = file_key(file);
            let is_known = self
                .slots_by_file
                .read()
                .get(&*key)
                .is_some_and(|slots| slots.contains(&slot));
            if !is_known {
                let mut slots_by_file = self.slots_by_file.write();
                let slots = slots_by_file.entry(Arc::from(&*key)).or_default();
                if !slots.contains(&slot) {
                    slots.push(slot);
                }
            }
        }
    }

    pub fn slots_of_file(&self, path: &Path) -> SmallVec<[SlotId; 1]> {
        self.slots_by_file
            .read()
            .get(&*file_key(path))
            .cloned()
            .unwrap_or_default()
    }

    pub fn unit(&self, unit: UnitKey) -> Option<&UnitRecord> {
        self.units.get(unit.0)
    }

    pub fn slot(&self, slot: SlotId) -> Option<&ParseSlot> {
        self.slots.get(slot.0)
    }

    pub fn slot_of(&self, unit: UnitKey) -> Option<(SlotId, &ParseSlot)> {
        let id = self.unit(unit)?.slot;
        Some((id, self.slot(id)?))
    }
}
