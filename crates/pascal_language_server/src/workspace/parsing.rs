//! Parses units on demand, keeps the results, and finds out what an edit affects.

use std::{
    cell::{Cell, RefCell},
    hash::{Hash, Hasher},
    mem::size_of,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use parking_lot::Mutex;
use rustc_hash::{FxHashMap, FxHasher};

use crate::{
    project::files::map_in_parallel,
    syntax::{
        Dialect, NoIncludes, ParseOptions, ParsedUnit,
        ast::{
            Comment, CompilerMode, Declaration, Directive, Expression, ModeSwitches, ParseDepth,
            Statement, SwitchChange, TypeNode,
        },
        parse_unit,
        token::{Token, TokenIndex, TokenKind},
    },
};

use super::{
    UnitKey, Workspace,
    includes::ContextIncludes,
    units::{ParseSlot, SlotId, SlotState},
};

/// How many bytes the trees of whole units may take which are not open in the editor. They are
/// needed for searches and for looking into the bodies of other units.
const FULL_TREE_BUDGET: usize = 48 << 20;

/// How often the units are parsed again whose conditionals depend on units which have changed. Those
/// can depend on each other in circles.
const MAXIMUM_ROUNDS: usize = 4;

/// Bounds the stack for units whose conditionals ask for units whose conditionals ask ...
const MAXIMUM_NESTING: usize = 16;

/// Include files up to this length are often shared by many units, so they are kept in memory also
/// when nothing else of a unit is.
const SHARED_INCLUDE_LENGTH: u64 = 32 << 10;

pub(super) struct ParseCache {
    /// Advances with every parse, to know what has not been used for long.
    clock: AtomicU64,
    full_size: AtomicUsize,
    pub(super) full_tree_budget: usize,
    eviction: Mutex<()>,
    has_dirty: AtomicBool,
    /// Slots with an unknown interface which others may depend on.
    dirty: Mutex<Vec<SlotId>>,
    /// Slots whose interface has turned out to be different while settling.
    changed: Mutex<Vec<SlotId>>,
    /// Slots with conditionals that ask for declarations of other units, and the slots of these.
    unit_dependent: Mutex<FxHashMap<SlotId, Vec<SlotId>>>,
}

impl Default for ParseCache {
    fn default() -> Self {
        Self {
            clock: AtomicU64::default(),
            full_size: AtomicUsize::default(),
            full_tree_budget: FULL_TREE_BUDGET,
            eviction: Mutex::default(),
            has_dirty: AtomicBool::default(),
            dirty: Mutex::default(),
            changed: Mutex::default(),
            unit_dependent: Mutex::default(),
        }
    }
}

thread_local! {
    /// What this thread is parsing. A conditional can ask for a declaration of another unit, which
    /// has to be parsed first.
    static PARSING: RefCell<Vec<SlotId>> = const { RefCell::new(Vec::new()) };
    /// Whether such a question could not be answered because of units using each other.
    static MET_CYCLE: Cell<bool> = const { Cell::new(false) };
}

struct ParsingGuard;

impl ParsingGuard {
    fn new(slot: SlotId) -> Self {
        PARSING.with(|parsing| parsing.borrow_mut().push(slot));
        Self
    }
}

impl Drop for ParsingGuard {
    fn drop(&mut self) {
        PARSING.with(|parsing| parsing.borrow_mut().pop());
    }
}

/// Memory of a tree without the lists in its nodes, which are a small part.
pub(super) fn approximate_size(parsed: &ParsedUnit) -> usize {
    parsed.tokens.len() * size_of::<Token>()
        + parsed.comments.len() * size_of::<Comment>()
        + parsed.directives.len() * size_of::<Directive>()
        + parsed.declarations.len() * size_of::<Declaration>()
        + parsed.types.len() * size_of::<TypeNode>()
        + parsed.expressions.len() * size_of::<Expression>()
        + parsed.statements.len() * size_of::<Statement>()
}

fn empty_unit() -> Arc<ParsedUnit> {
    Arc::new(parse_unit(
        Path::new(""),
        "".into(),
        &ParseOptions::new(Dialect::default(), CompilerMode::default(), Arc::default()),
        &NoIncludes,
    ))
}

/// Covers everything in the interface section that can have a meaning for other units: the tokens
/// without their positions, and the compiler modes. The same for both depths.
pub(super) fn interface_fingerprint(parsed: &ParsedUnit) -> u64 {
    let mut hasher = FxHasher::default();
    parsed.kind.hash(&mut hasher);
    let Some(interface) = &parsed.interface else {
        return hasher.finish();
    };
    let end = interface.span.end;
    let tokens = parsed
        .tokens
        .get(..end.0 as usize)
        .unwrap_or(&parsed.tokens);
    for token in tokens {
        token.kind.hash(&mut hasher);
        token.name.hash(&mut hasher);
        let is_literal = matches!(
            token.kind,
            TokenKind::Integer | TokenKind::Float | TokenKind::String
        );
        if is_literal {
            let text = parsed.text(token.range());
            text.hash(&mut hasher);
            if token.from_macro {
                hash_macro(parsed, end, text, &mut hasher);
            }
        }
    }
    for SwitchChange {
        token,
        mode,
        switches,
    } in &parsed.switch_changes
    {
        if *token < end {
            token.hash(&mut hasher);
            CompilerMode::hash(mode, &mut hasher);
            ModeSwitches::hash(switches, &mut hasher);
        }
    }
    hasher.finish()
}

/// The text of a token from a macro is the name of the macro. Its value is in the definition.
fn hash_macro(parsed: &ParsedUnit, end: TokenIndex, name: &str, hasher: &mut FxHasher) {
    // Only a tree of the whole unit knows what is defined behind the interface.
    let end = parsed.token(end).map(|token| (token.file, token.start));
    let of_interface = parsed.directives.iter().take_while(|directive| {
        end.is_none_or(|(file, start)| {
            directive.range.file != file || directive.range.start < start
        })
    });
    for directive in of_interface.filter(|directive| directive.active) {
        let argument = parsed.text(directive.argument);
        let defines_macro = argument
            .get(..name.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(name));
        if defines_macro {
            argument.hash(hasher);
        }
    }
}

/// Lowercase names of the files which directives refer to, found or not.
fn referenced_files(parsed: &ParsedUnit, others: Box<[Box<str>]>) -> Box<[Box<str>]> {
    let mut names: Vec<Box<str>> = parsed
        .directives
        .iter()
        .filter(|directive| {
            matches!(
                directive.name.as_str(),
                "i" | "include" | "r" | "resource" | "if" | "elseif"
            )
        })
        .filter_map(|directive| {
            let argument = parsed.text(directive.argument);
            let argument = if directive.name.as_str().contains("if") {
                // `{$IF FileExists('name')}`
                argument.split('\'').nth(1)?
            } else {
                argument.trim_matches('\'')
            };
            let name = argument.rsplit(['/', '\\']).next()?.to_lowercase();
            (!name.is_empty() && !name.starts_with('%')).then(|| name.into_boxed_str())
        })
        .chain(others)
        .collect();
    names.sort_unstable();
    names.dedup();
    names.into_boxed_slice()
}

/// Whether a directive with one of the `names` could refer to the file.
fn refers_to(names: &[Box<str>], slot_path: &Path, file_name: &str) -> bool {
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(stem, _)| stem);
    names.iter().any(|name| {
        **name == *file_name
            || **name == *stem
            || name.strip_prefix('*').is_some_and(|rest| {
                file_name.ends_with(rest)
                    && slot_path
                        .file_stem()
                        .is_some_and(|unit| unit.to_string_lossy().to_lowercase() == stem)
            })
    })
}

impl Workspace {
    pub(super) fn next_revision(&self) -> u64 {
        self.revisions.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(super) fn bump_interface_revision(&self) {
        let revision = self.next_revision();
        self.interface_revision.store(revision, Ordering::Release);
    }

    /// Makes [`Self::interface_revision`] reflect the edits since the last request. All requests
    /// start with this, so nothing changes any more while one runs.
    pub(super) fn settle(&self) {
        if self.parses.has_dirty.load(Ordering::Acquire) {
            self.settle_dirty();
        }
    }

    #[cold]
    fn settle_dirty(&self) {
        // Everybody else has to wait for the outcome, so holding the lock while parsing is fine.
        // The threads of rayon must not be used here: one that waits runs other tasks, which could
        // come here again.
        let mut dirty = self.parses.dirty.lock();
        let mut round = 0;
        while !dirty.is_empty() {
            let mut slots = std::mem::take(&mut *dirty);
            slots.sort_unstable_by_key(|slot| slot.0);
            slots.dedup();
            map_in_parallel(&slots, |slot| {
                let Some(record) = self.units.slot(*slot) else {
                    return;
                };
                let depth = record.state.lock().dropped_depth;
                self.parse_slot(*slot, record, depth.unwrap_or(ParseDepth::Interface), true);
            });
            let changed = std::mem::take(&mut *self.parses.changed.lock());
            round += 1;
            if changed.is_empty() || round > MAXIMUM_ROUNDS {
                continue;
            }
            let dependent: Vec<SlotId> = self
                .parses
                .unit_dependent
                .lock()
                .iter()
                .filter(|(_, others)| others.iter().any(|other| changed.contains(other)))
                .map(|(slot, _)| *slot)
                .collect();
            for slot in dependent {
                if self.invalidate_slot(slot) {
                    dirty.push(slot);
                }
            }
        }
        self.parses.has_dirty.store(false, Ordering::Release);
    }

    /// Drops what was computed from the text. Returns whether others may depend on the interface.
    fn invalidate_slot(&self, id: SlotId) -> bool {
        let Some(slot) = self.units.slot(id) else {
            return false;
        };
        slot.content_revision
            .store(self.next_revision(), Ordering::Release);
        let dropped = slot.drop_trees(&self.parses.full_size);
        let mut state = slot.state.lock();
        state.dropped_depth = dropped.or(state.dropped_depth);
        state.interface_symbols = None;
        state.workspace_symbols = None;
        let is_tracked = slot.is_tracked.load(Ordering::Acquire);
        if !is_tracked {
            state.interface_fingerprint = None;
        }
        is_tracked && state.interface_fingerprint.is_some()
    }

    /// The text of a file has changed.
    pub(super) fn touch_file(&mut self, path: &Path) {
        let slots = self.units.slots_of_file(path);
        self.touch_slots(slots);
    }

    /// Declarations of other units which conditionals ask for can be found somewhere else now.
    pub(super) fn touch_unit_dependent(&mut self) {
        let slots: Vec<SlotId> = self
            .parses
            .unit_dependent
            .get_mut()
            .keys()
            .copied()
            .collect();
        self.touch_slots(slots);
    }

    fn touch_slots(&mut self, slots: impl IntoIterator<Item = SlotId>) {
        for slot in slots {
            if self.invalidate_slot(slot) {
                self.parses.dirty.get_mut().push(slot);
                self.parses.has_dirty.store(true, Ordering::Release);
            }
        }
    }

    /// Files have appeared or disappeared. Directives can refer to other files now.
    pub(super) fn touch_references(&mut self, file_names: &[String]) {
        let mut slots = Vec::new();
        for id in 0.. {
            let id = SlotId(id);
            let Some(slot) = self.units.slot(id) else {
                break;
            };
            let state = slot.state.lock();
            if file_names
                .iter()
                .any(|name| refers_to(&state.referenced_files, &slot.path, name))
            {
                slots.push(id);
            }
        }
        self.touch_slots(slots);
    }

    /// After a change of contexts most units belong to other ones. Forgets the interfaces, so that
    /// later edits do not parse units which are out of use, and drops what was not used since the
    /// last time.
    pub(super) fn forget_dependents(&mut self) {
        for unit in self.units.units.iter() {
            unit.memos.clear();
        }
        self.parses.dirty.get_mut().clear();
        self.parses.has_dirty.store(false, Ordering::Release);
        for slot in self.units.slots.iter() {
            if !slot.is_tracked.swap(false, Ordering::AcqRel) {
                slot.drop_trees(&self.parses.full_size);
                let mut state = slot.state.lock();
                let units = std::mem::take(&mut state.units);
                *state = SlotState {
                    units,
                    ..SlotState::default()
                };
            }
        }
        self.files.unload_unused();
        self.parses.unit_dependent.get_mut().clear();
        self.bump_interface_revision();
    }

    /// The tree without settling first.
    pub(super) fn parsed_now(&self, unit: UnitKey, depth: ParseDepth) -> Arc<ParsedUnit> {
        self.parsed_with(unit, depth, true)
    }

    /// For indexes over many units: does not keep a tree which nobody else needs.
    pub(super) fn parsed_for_index(&self, unit: UnitKey, depth: ParseDepth) -> Arc<ParsedUnit> {
        self.parsed_with(unit, depth, false)
    }

    fn parsed_with(&self, unit: UnitKey, depth: ParseDepth, keep: bool) -> Arc<ParsedUnit> {
        let Some(record) = self.units.unit(unit) else {
            return empty_unit();
        };
        let Some(slot) = self.units.slot(record.slot) else {
            return empty_unit();
        };
        slot.set_context(record.context);
        self.parse_slot(record.slot, slot, depth, keep)
            .unwrap_or_else(empty_unit)
    }

    /// `None` when this thread is already parsing the unit.
    fn parse_slot(
        &self,
        id: SlotId,
        slot: &ParseSlot,
        depth: ParseDepth,
        keep: bool,
    ) -> Option<Arc<ParsedUnit>> {
        if let Some(tree) = slot.tree(depth) {
            if !slot.is_tracked.load(Ordering::Relaxed) {
                slot.is_tracked.store(true, Ordering::Release);
            }
            let clock = self.parses.clock.load(Ordering::Relaxed);
            if slot.last_used.load(Ordering::Relaxed) != clock {
                slot.last_used.store(clock, Ordering::Relaxed);
            }
            return Some(tree);
        }
        let is_nested = PARSING.with(|parsing| !parsing.borrow().is_empty());
        if !is_nested {
            let _computing = slot.computing.lock();
            if let Some(tree) = slot.tree(depth) {
                return Some(tree);
            }
            MET_CYCLE.set(false);
            let (parsed, consulted) = self.parse(id, slot, depth, keep)?;
            self.store(id, slot, &parsed, consulted, keep);
            return Some(parsed);
        }
        let is_circular = PARSING.with(|parsing| {
            let parsing = parsing.borrow();
            parsing.contains(&id) || parsing.len() >= MAXIMUM_NESTING
        });
        if is_circular {
            MET_CYCLE.set(true);
            return None;
        }
        // Another thread may wait for what this one is parsing further up, so never wait here.
        let computing = slot.computing.try_lock();
        let outer_cycle = MET_CYCLE.replace(false);
        let result = self.parse(id, slot, depth, true);
        let is_complete = !MET_CYCLE.get();
        MET_CYCLE.set(outer_cycle || !is_complete);
        let (parsed, consulted) = result?;
        if computing.is_some() && is_complete && slot.tree(depth).is_none() {
            self.store(id, slot, &parsed, consulted, true);
        }
        Some(parsed)
    }

    /// Also returns the units whose declarations have been looked at.
    fn parse(
        &self,
        id: SlotId,
        slot: &ParseSlot,
        depth: ParseDepth,
        keep: bool,
    ) -> Option<(Arc<ParsedUnit>, Vec<UnitKey>)> {
        let _parsing = ParsingGuard::new(id);
        // Nobody should ask for units of a context which is gone. Their trees must not end up with
        // units of other contexts.
        let context = self.units.current_context(slot.context())?;
        let (unit_length, include_length) = if keep {
            (u64::MAX, u64::MAX)
        } else {
            (0, SHARED_INCLUDE_LENGTH)
        };
        let source = self.files.source_and_keep(&slot.path, unit_length);
        let text = source.map_or_else(|| "".into(), |source| source.text.clone());
        let includes =
            ContextIncludes::new(self, &context, &slot.path, text.clone(), include_length);
        let parsed = parse_unit(&slot.path, text, &context.parse_options(depth), &includes);
        Some((Arc::new(parsed), includes.into_consulted_units()))
    }

    /// The caller holds the lock `computing` of the slot.
    fn store(
        &self,
        id: SlotId,
        slot: &ParseSlot,
        parsed: &Arc<ParsedUnit>,
        consulted: Vec<UnitKey>,
        keep: bool,
    ) {
        self.units
            .register_files(id, parsed.files.iter().map(|file| file.path.as_path()));
        let fingerprint = interface_fingerprint(parsed);
        // An index does not look at the interface, so it does not have to be told about changes.
        let was_tracked = if keep {
            slot.is_tracked.swap(true, Ordering::AcqRel)
        } else {
            slot.is_tracked.load(Ordering::Acquire)
        };
        let is_changed = {
            let mut state = slot.state.lock();
            let known = state.interface_fingerprint.replace(fingerprint);
            // An interface tree does not know the directives behind it.
            let behind_interface = match parsed.depth {
                ParseDepth::Interface => std::mem::take(&mut state.referenced_files),
                ParseDepth::Full => Default::default(),
            };
            state.referenced_files = referenced_files(parsed, behind_interface);
            state.dropped_depth = None;
            was_tracked && known.is_some_and(|known| known != fingerprint)
        };
        if !consulted.is_empty() {
            let slots = consulted
                .into_iter()
                .filter_map(|unit| self.units.unit(unit).map(|record| record.slot));
            let mut dependent = self.parses.unit_dependent.lock();
            let known = dependent.entry(id).or_default();
            for slot in slots {
                if !known.contains(&slot) {
                    known.push(slot);
                }
            }
        }
        if is_changed {
            self.parses.changed.lock().push(id);
            self.bump_interface_revision();
        }
        let clock = self.parses.clock.fetch_add(1, Ordering::Relaxed) + 1;
        slot.last_used.store(clock, Ordering::Relaxed);
        if keep {
            slot.set_tree(parsed.clone(), &self.parses.full_size);
            self.enforce_budget();
        }
    }

    fn enforce_budget(&self) {
        let full_size = &self.parses.full_size;
        if full_size.load(Ordering::Relaxed) <= self.parses.full_tree_budget {
            return;
        }
        let Some(_eviction) = self.parses.eviction.try_lock() else {
            return;
        };
        let mut candidates: Vec<(u64, usize, &ParseSlot)> = self
            .units
            .slots
            .iter()
            .filter(|slot| self.files.document(&slot.path).is_none())
            .filter_map(|slot| {
                let size = slot.full_tree_size()?;
                Some((slot.last_used.load(Ordering::Relaxed), size, slot))
            })
            .collect();
        let mut size: usize = candidates.iter().map(|(_, size, _)| size).sum();
        if size <= self.parses.full_tree_budget {
            return;
        }
        candidates.sort_unstable_by_key(|(last_used, ..)| *last_used);
        // Even if it is too large on its own, somebody is about to use the last one several times.
        candidates.pop();
        for (_, slot_size, slot) in candidates {
            if size <= self.parses.full_tree_budget / 4 * 3 {
                break;
            }
            slot.drop_full_tree(full_size);
            size = size.saturating_sub(slot_size);
            let units = slot.state.lock().units.clone();
            for unit in units.iter().filter_map(|unit| self.units.unit(*unit)) {
                unit.memos.drop_details();
            }
        }
        self.files.unload_unused();
    }

    /// The fingerprint of the interface, which needs the unit to have been parsed at least once.
    pub(super) fn interface_fingerprint(&self, unit: UnitKey) -> u64 {
        let known = |unit: UnitKey| {
            let (_, slot) = self.units.slot_of(unit)?;
            slot.state
                .lock()
                .interface_fingerprint
                .filter(|_| slot.is_tracked.load(Ordering::Acquire))
        };
        known(unit)
            .or_else(|| {
                self.parsed_now(unit, ParseDepth::Interface);
                known(unit)
            })
            .unwrap_or(0)
    }

    /// The memory taken by the trees of whole units, for tests and diagnostics.
    pub fn full_tree_size(&self) -> usize {
        self.parses.full_size.load(Ordering::Relaxed)
    }
}
