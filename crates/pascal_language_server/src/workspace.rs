//! Everything the semantic engine and the features know about source files: open documents and files
//! on disk, which unit a name in a `uses` clause stands for, parsed units, and caches which stay
//! valid as long as possible while the user types.
//!
//! # Threads
//!
//! The server owns one [`WorkspaceHost`]. Requests run under its read lock and may use as many
//! threads as they like, all of them with the same `&Workspace`. Never call [`WorkspaceHost::read`]
//! again while holding a guard: a waiting writer would block it forever. Edits go through
//! [`WorkspaceHost::update`], which makes [`Workspace::check_cancelled`] fail for all running
//! requests and then waits for them. Call that in every loop which can take longer than some
//! milliseconds, or use [`Workspace::parallel_map`].
//!
//! No method of `Workspace` waits for a result which depends on the caller, so units using each other
//! in circles are fine.
//!
//! # What stays valid
//!
//! * A [`UnitKey`] stands for one file in one [`CompilationContext`] and is never used for something
//!   else. After a change of projects or settings the file can belong to another context: ask
//!   [`Workspace::unit_for_file`] again in every request.
//! * `DeclarationId`s and `TokenIndex`es below the end of the interface section are the same for both
//!   parse depths, and stay the same as long as the interface tokens of the unit do.
//! * Offsets change with every edit. Never keep offsets or ranges of *another* unit in a value of
//!   [`Workspace::memoize`]: keep ids, and get the range from [`Workspace::parsed`] when it is needed.
//! * [`Workspace::interface_revision`] changes when the interface of any unit changes, or when names
//!   of units can resolve differently. Typing inside of a method body does not change it.
//! * All of this only changes in [`WorkspaceHost::update`], never while a request runs.

mod append_vec;
mod cancellation;
mod files;
mod includes;
mod memo;
mod parsing;
mod search;
mod symbols;
#[cfg(test)]
mod tests;
mod units;

use std::{
    any::TypeId,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use lsp_types::TextDocumentContentChangeEvent;
use parking_lot::{RwLock, RwLockReadGuard};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    project::{
        context::{CompilationContext, UnitOrigin},
        files::{WalkOptions, extension, file_stem, normalize_path, path_key, walk_files},
        model::{FileChange, ModelChanges, ProjectModel},
    },
    syntax::{
        ParsedUnit,
        ast::{ParseDepth, Section, SourceFile, UsedUnit, UsesKind},
        token::{FileIndex, FileRange, TokenIndex},
    },
    text::SourceText,
};

use cancellation::PendingWrites;
use files::{FileStore, file_key};
use memo::{Cached, Stamp};
use parsing::ParseCache;
use units::UnitTable;

pub use cancellation::{Cancelled, RequestToken, current_request, with_request};
pub use files::Document;
pub use symbols::{InterfaceSymbol, UnitSymbol, UnitSymbolKind, VisibleSymbol};

pub type Cancellable<T> = Result<T, Cancelled>;

/// One source file compiled in one [`CompilationContext`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UnitKey(u32);

impl UnitKey {
    /// Keys are given out in order, starting with 0, so they can index a vector.
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ContextId(u32);

/// What a value of [`Workspace::memoize`] was computed from. Files that appear or disappear and
/// changed projects invalidate everything except for `OwnInterface` and `OwnContent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dependencies {
    /// Only the tokens of the unit's own interface section. No offsets, no other units.
    OwnInterface,
    /// Everything in the unit and its include files, but no other unit.
    OwnContent,
    /// The interfaces of any units, including the own one. No offsets.
    Interfaces,
    /// The whole unit and the interfaces of any others: resolutions of procedure bodies.
    OwnContentAndInterfaces,
}

/// An entry of a `uses` clause.
#[derive(Clone, Debug)]
pub struct ResolvedUse {
    /// The clause and the entry in [`Section::uses`].
    pub clause: usize,
    pub index: usize,
    /// As written, with dots but without escapes and blanks.
    pub name: Arc<str>,
    /// `None` when the unit was not found.
    pub unit: Option<UnitKey>,
    pub origin: Option<UnitOrigin>,
}

/// The `uses` clauses of a unit in source order. Names are searched from the last entry to the first.
/// The implicit units are not included.
#[derive(Clone, Debug, Default)]
pub struct ResolvedUses {
    pub interface: Vec<ResolvedUse>,
    /// Empty when asked for with [`ParseDepth::Interface`]. Programs have all their units here.
    pub implementation: Vec<ResolvedUse>,
}

/// A unit that can be written into a `uses` clause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleUnitName {
    pub name: Arc<str>,
    pub path: Arc<Path>,
    pub origin: UnitOrigin,
}

/// Where to look for the users of a declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchScope {
    /// All units below the workspace roots and those listed in its projects.
    Workspace,
    /// The unit with everything it uses directly or indirectly, including libraries.
    Program(UnitKey),
}

/// The workspace behind its lock.
pub struct WorkspaceHost {
    workspace: RwLock<Workspace>,
    pending_writes: PendingWrites,
}

impl WorkspaceHost {
    pub fn new(workspace: Workspace) -> Self {
        Self {
            pending_writes: workspace.pending_writes.clone(),
            workspace: RwLock::new(workspace),
        }
    }

    pub fn read(&self) -> RwLockReadGuard<'_, Workspace> {
        self.workspace.read()
    }

    /// Cancels all readers and changes the workspace. Keep it short.
    pub fn update<Output>(&self, change: impl FnOnce(&mut Workspace) -> Output) -> Output {
        let pending = self.pending_writes.announce();
        let mut workspace = self.workspace.write();
        drop(pending);
        change(&mut workspace)
    }
}

/// What is known about a unit besides its declarations.
struct Header {
    uses: Arc<ResolvedUses>,
    implicit_units: Arc<[UnitKey]>,
    name: Arc<str>,
}

/// Without the clauses of the implementation.
struct InterfaceHeader(Header);

impl std::ops::Deref for InterfaceHeader {
    type Target = Header;

    fn deref(&self) -> &Header {
        &self.0
    }
}

struct FullHeader(Header);

impl std::ops::Deref for FullHeader {
    type Target = Header;

    fn deref(&self) -> &Header {
        &self.0
    }
}

struct VisibleUnits {
    names: Arc<Vec<VisibleUnitName>>,
    /// In the order of `names`.
    units: Vec<Option<UnitKey>>,
}

static NEXT_WORKSPACE_ID: AtomicU64 = AtomicU64::new(1);

/// See the module documentation.
pub struct Workspace {
    id: u64,
    model: ProjectModel,
    files: FileStore,
    units: UnitTable,
    parses: ParseCache,
    /// The source of all revision numbers.
    revisions: AtomicU64,
    interface_revision: AtomicU64,
    /// Changes when names of units and include files can stand for other files.
    resolution_revision: u64,
    /// Changes when an include directive in any file changes.
    include_revision: u64,
    /// The unit of each file in the context the file belongs to.
    root_units: RwLock<FxHashMap<Arc<Path>, UnitKey>>,
    including_units: RwLock<FxHashMap<Arc<Path>, (Stamp, Arc<[UnitKey]>)>>,
    /// By context and directory of the using unit.
    visible_units: RwLock<FxHashMap<(ContextId, Arc<Path>), (u64, Arc<VisibleUnits>)>>,
    workspace_units: Cached<Arc<[UnitKey]>>,
    pending_writes: PendingWrites,
}

/// Changes of the workspace. The server calls these inside of [`WorkspaceHost::update`].
impl Workspace {
    pub fn new(model: ProjectModel) -> Self {
        Self {
            id: NEXT_WORKSPACE_ID.fetch_add(1, Ordering::Relaxed),
            model,
            files: FileStore::default(),
            units: UnitTable::default(),
            parses: ParseCache::default(),
            revisions: AtomicU64::new(1),
            interface_revision: AtomicU64::new(1),
            resolution_revision: 1,
            include_revision: 1,
            root_units: RwLock::default(),
            including_units: RwLock::default(),
            visible_units: RwLock::default(),
            workspace_units: Cached::default(),
            pending_writes: PendingWrites::default(),
        }
    }

    /// For changed settings and [`ModelChanges::requires_reload`]. Load the model before taking the
    /// lock, which can take seconds, and apply the user's selection to it.
    pub fn replace_model(&mut self, model: ProjectModel) {
        self.model = model;
        self.units.retire_contexts();
        self.contexts_changed();
    }

    /// Selects projects, build modes and targets. `change` returns whether contexts have changed,
    /// like [`ProjectModel::select_project`] and [`ProjectModel::choose`].
    pub fn update_model(&mut self, change: impl FnOnce(&mut ProjectModel) -> bool) -> bool {
        let changed = change(&mut self.model);
        if changed {
            self.contexts_changed();
        }
        changed
    }

    fn contexts_changed(&mut self) {
        self.resolution_changed();
        self.forget_dependents();
    }

    fn resolution_changed(&mut self) {
        self.resolution_revision = self.next_revision();
        self.root_units.get_mut().clear();
        self.including_units.get_mut().clear();
        self.visible_units.get_mut().clear();
        self.bump_interface_revision();
    }

    pub fn open_document(&mut self, path: &Path, version: i32, text: impl Into<Arc<str>>) {
        self.set_document(&normalize_path(path), version, SourceText::new(text));
    }

    /// Applies the changes of `textDocument/didChange` in order. Returns false when the document is
    /// not open.
    pub fn change_document(
        &mut self,
        path: &Path,
        version: i32,
        changes: &[TextDocumentContentChangeEvent],
    ) -> bool {
        let path = normalize_path(path);
        let Some(document) = self.files.document(&path) else {
            return false;
        };
        let mut source = SourceText::clone(&document.source);
        for change in changes {
            source = match change.range {
                Some(range) => {
                    let start = source.offset(range.start);
                    let end = source.offset(range.end).max(start);
                    let mut text = String::with_capacity(source.text.len() + change.text.len());
                    text.push_str(source.text.get(..start).unwrap_or_default());
                    text.push_str(&change.text);
                    text.push_str(source.text.get(end..).unwrap_or_default());
                    SourceText::new(text)
                }
                None => SourceText::new(change.text.as_str()),
            };
        }
        self.set_document(&path, version, source);
        true
    }

    fn set_document(&mut self, path: &Path, version: i32, source: SourceText) {
        if self.files.set_document(path, version, source) {
            self.document_changed(path);
        }
    }

    fn document_changed(&mut self, path: &Path) {
        if self.files.refresh_facts(path) {
            self.include_revision = self.next_revision();
        }
        self.touch_file(path);
    }

    /// The file on disk counts again.
    pub fn close_document(&mut self, path: &Path) {
        let path = normalize_path(path);
        if self.files.close_document(&path) {
            self.document_changed(&path);
        }
    }

    /// For `workspace/didChangeWatchedFiles`. Accepts whole directories, and looks at the disk
    /// instead of relying on the kind of change: saving a file by replacing it is no new file. When
    /// the result has `requires_reload`, the server loads a new model in the background and calls
    /// [`Self::replace_model`].
    pub fn files_changed(&mut self, changes: &[(PathBuf, FileChange)]) -> ModelChanges {
        let changes = self.actual_changes(changes);
        if changes.is_empty() {
            return ModelChanges::default();
        }
        let refreshed: Vec<_> = changes
            .par_iter()
            .map(|(path, _)| self.files.read_again(path))
            .collect();
        for ((path, _), refresh) in changes.iter().zip(refreshed) {
            let effects = self.files.apply(refresh);
            if effects.includes_changed {
                self.include_revision = self.next_revision();
            }
            if effects.text_changed {
                self.touch_file(path);
            }
        }
        let result = self.model.files_changed(&changes);
        let moved: Vec<String> = changes
            .iter()
            .filter(|(_, change)| *change != FileChange::Changed)
            .filter_map(|(path, _)| Some(path.file_name()?.to_string_lossy().to_lowercase()))
            .collect();
        if !moved.is_empty() {
            self.touch_references(&moved);
        }
        let has_moved_source = changes
            .iter()
            .any(|(path, change)| *change != FileChange::Changed && is_source_file(path));
        if result.contexts_changed {
            self.contexts_changed();
        } else if has_moved_source {
            self.resolution_changed();
            self.touch_unit_dependent();
        }
        result
    }

    fn actual_changes(&self, changes: &[(PathBuf, FileChange)]) -> Vec<(PathBuf, FileChange)> {
        let mut seen = FxHashSet::default();
        let mut result = Vec::new();
        let mut pending: Vec<(PathBuf, FileChange)> = changes
            .iter()
            .rev()
            .map(|(path, change)| (normalize_path(path), *change))
            .collect();
        let directories = &self.model.installation().directories;
        while let Some((path, reported)) = pending.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            let was_listed = directories.is_listed(&path);
            if path.is_dir() {
                if was_listed != Some(true)
                    && (reported != FileChange::Changed || was_listed.is_none())
                {
                    let files = walk_files(
                        &path,
                        &WalkOptions {
                            maximum_depth: 24,
                            maximum_directories: 10_000,
                            enter_directory: &|name| !name.starts_with('.'),
                            accept_file: &|name| !name.starts_with('.'),
                        },
                    );
                    pending.extend(
                        files
                            .files
                            .iter()
                            .map(|file| (path.join(file), FileChange::Created)),
                    );
                    result.push((path, FileChange::Created));
                }
                continue;
            }
            let change = match (path.exists(), was_listed) {
                (true, Some(true)) => FileChange::Changed,
                (true, Some(false)) => FileChange::Created,
                (true, None) if reported == FileChange::Changed && !self.knows_file(&path) => {
                    FileChange::Created
                }
                (true, None) => reported,
                (false, _) => {
                    let workspace_files = self.model.workspace_files();
                    let known_files = workspace_files
                        .units
                        .values()
                        .chain(workspace_files.includes.values())
                        .flatten()
                        .filter(|file| file.starts_with(&path) && **file != path)
                        .cloned();
                    pending.extend(
                        known_files
                            .chain(self.files.known_files_below(&path))
                            .map(|file| (file, FileChange::Deleted)),
                    );
                    FileChange::Deleted
                }
            };
            result.push((path, change));
        }
        result
    }

    fn knows_file(&self, path: &Path) -> bool {
        if self.files.is_known(path) {
            return true;
        }
        let workspace_files = self.model.workspace_files();
        workspace_files
            .units
            .values()
            .chain(workspace_files.includes.values())
            .flatten()
            .any(|file| file.as_path() == path || path_key(file) == path_key(path))
    }

    /// Compares all files in memory with the disk. The server can call this under the read lock from
    /// time to time (when the window becomes active) and pass the result to [`Self::files_changed`],
    /// as nobody watches the files of libraries.
    pub fn outdated_files(&self) -> Vec<(PathBuf, FileChange)> {
        self.files.outdated()
    }
}

/// Files a unit or include directive can refer to.
fn is_source_file(path: &Path) -> bool {
    matches!(
        extension(path).as_str(),
        "" | "pas" | "pp" | "p" | "inc" | "lpr" | "dpr" | "dpk"
    )
}

/// Files.
impl Workspace {
    pub fn model(&self) -> &ProjectModel {
        &self.model
    }

    /// Fails when a change is waiting or the request of this thread has been cancelled.
    pub fn check_cancelled(&self) -> Cancellable<()> {
        self.pending_writes.check()
    }

    pub fn document(&self, path: &Path) -> Option<&Document> {
        self.files.document(&normalize_path(path))
    }

    pub fn documents(&self) -> impl Iterator<Item = &Document> {
        self.files.documents()
    }

    /// The text of an open document or else of the file, `None` when it can not be read.
    pub fn source(&self, path: &Path) -> Option<Arc<SourceText>> {
        self.files.source(path)
    }

    /// The text a parsed unit was made from, with its line index. Unlike [`Self::source`] this fits
    /// the ranges of the unit in any case.
    pub fn source_of(&self, file: &SourceFile) -> Arc<SourceText> {
        match self.source(&file.path) {
            Some(source) if Arc::ptr_eq(&source.text, &file.text) => source,
            _ => Arc::new(SourceText::new(file.text.clone())),
        }
    }

    /// The file and the range in positions of the protocol.
    pub fn locate(
        &self,
        parsed: &ParsedUnit,
        range: FileRange,
    ) -> Option<(PathBuf, lsp_types::Range)> {
        let file = parsed.files.get(range.file.0 as usize)?;
        let source = self.source_of(file);
        Some((
            file.path.clone(),
            source.range(range.start as usize, range.end as usize),
        ))
    }
}

/// Units and how they find each other.
impl Workspace {
    /// The key of a file in a context. Does not check whether the file exists.
    pub fn unit_key(&self, path: &Path, context: &Arc<CompilationContext>) -> UnitKey {
        self.units.unit_key(path, context)
    }

    pub fn unit_path(&self, unit: UnitKey) -> Arc<Path> {
        self.units
            .unit(unit)
            .map_or_else(|| Path::new("").into(), |record| record.path.clone())
    }

    /// The opposite of [`UnitKey::index`], for keys which went through the editor and back.
    pub fn unit_with_index(&self, index: usize) -> Option<UnitKey> {
        let unit = UnitKey(u32::try_from(index).ok()?);
        self.units.unit(unit).map(|_| unit)
    }

    pub fn context_id(&self, unit: UnitKey) -> ContextId {
        self.units
            .unit(unit)
            .map_or(ContextId(u32::MAX), |record| record.context)
    }

    /// How the unit is compiled.
    pub fn context(&self, unit: UnitKey) -> Arc<CompilationContext> {
        self.units
            .context(self.context_id(unit))
            .unwrap_or_else(|| self.model.associate(&self.unit_path(unit)).context)
    }

    /// Whether both keys stand for the same file, possibly in different contexts.
    pub fn is_same_file(&self, left: UnitKey, right: UnitKey) -> bool {
        left == right || file_key(&self.unit_path(left)) == file_key(&self.unit_path(right))
    }

    /// The unit a file is analyzed in, and the index of the file in [`ParsedUnit::files`].
    ///
    /// An include file belongs to the units which include it (the index is the first of several
    /// inclusions). The most likely one comes first: open units, then those of the project the file
    /// belongs to. The list is limited to some units, see [`Self::units_including`] for all. If there
    /// is none, the file is a unit of its own with the kind `Fragment`. Never empty.
    ///
    /// Only the first of several units has to be looked at to answer questions about one position.
    pub fn unit_for_file(&self, path: &Path) -> Vec<(UnitKey, FileIndex)> {
        self.settle();
        self.units_with_file(path)
    }

    /// The file as a unit of its own in the context it belongs to.
    fn root_unit(&self, path: &Path) -> UnitKey {
        let key = file_key(path);
        if let Some(unit) = self.root_units.read().get(&*key) {
            return *unit;
        }
        let context = self.model.associate(path).context;
        let unit = self.unit_key(path, &context);
        self.root_units.write().insert(Arc::from(&*key), unit);
        unit
    }

    /// The unit `name`, possibly with dots, used by `from`. `in_file` is the text of the `in` clause
    /// without quotes.
    pub fn resolve_unit(
        &self,
        from: UnitKey,
        name: &str,
        in_file: Option<&str>,
    ) -> Option<UnitKey> {
        self.resolve_unit_with_origin(from, name, in_file)
            .map(|(unit, _)| unit)
    }

    /// Like [`Self::resolve_unit`], and tells whether the compiler finds the unit too.
    pub fn resolve_unit_with_origin(
        &self,
        from: UnitKey,
        name: &str,
        in_file: Option<&str>,
    ) -> Option<(UnitKey, UnitOrigin)> {
        let resolved = self
            .context(from)
            .resolve_unit(&self.unit_path(from), name, in_file)?;
        Some((
            self.unit_key(&resolved.file, &resolved.context),
            resolved.origin,
        ))
    }

    /// The units in all `uses` clauses, resolved.
    pub fn used_units(&self, unit: UnitKey, depth: ParseDepth) -> Arc<ResolvedUses> {
        self.settle();
        match depth {
            ParseDepth::Interface => self.interface_header(unit).uses.clone(),
            ParseDepth::Full => self.full_header(unit).uses.clone(),
        }
    }

    /// The units every unit uses without naming them: `System`, `ObjPas`, ... The last one is
    /// searched first, after all units of the `uses` clauses.
    pub fn implicit_units(&self, unit: UnitKey) -> Arc<[UnitKey]> {
        self.settle();
        self.header(unit, |header| header.implicit_units.clone())
    }

    /// The name in the header of the unit, or else the one of the file. For display.
    pub fn unit_name(&self, unit: UnitKey) -> Arc<str> {
        self.settle();
        self.header(unit, |header| header.name.clone())
    }

    /// What both parse depths know, without parsing if one of them is there.
    fn header<Output>(&self, unit: UnitKey, get: impl FnOnce(&Header) -> Output) -> Output {
        let stamp = (self.content_revision(unit), self.resolution_revision);
        let known = self
            .units
            .unit(unit)
            .and_then(|record| record.memos.get::<FullHeader>(stamp));
        match known {
            Some(header) => get(&header.0),
            None => get(&self.interface_header(unit)),
        }
    }

    fn interface_header(&self, unit: UnitKey) -> Arc<InterfaceHeader> {
        let stamp = (self.interface_fingerprint(unit), self.resolution_revision);
        self.memoize_always(unit, stamp, false, || {
            let parsed = self.parsed_now(unit, ParseDepth::Interface);
            InterfaceHeader(self.read_header(unit, &parsed, ParseDepth::Interface))
        })
    }

    fn full_header(&self, unit: UnitKey) -> Arc<FullHeader> {
        let stamp = (self.content_revision(unit), self.resolution_revision);
        self.memoize_always(unit, stamp, false, || {
            let parsed = self.parsed_for_index(unit, ParseDepth::Full);
            FullHeader(self.read_header(unit, &parsed, ParseDepth::Full))
        })
    }

    fn read_header(&self, unit: UnitKey, parsed: &ParsedUnit, depth: ParseDepth) -> Header {
        let resolve = |clause: usize, index: usize, used: &UsedUnit| {
            let name = dotted_name(parsed, &used.name.parts);
            let in_file = used
                .in_file
                .map(|token| parsed.token_text(token).trim_matches('\'').to_owned());
            let resolved = self.resolve_unit_with_origin(unit, &name, in_file.as_deref());
            ResolvedUse {
                clause,
                index,
                name: name.into(),
                unit: resolved.map(|(unit, _)| unit),
                origin: resolved.map(|(_, origin)| origin),
            }
        };
        let of_section = |section: &Option<Section>| {
            section
                .iter()
                .flat_map(|section| section.uses.iter().enumerate())
                .filter(|(_, clause)| clause.kind != UsesKind::Requires)
                .flat_map(|(position, clause)| {
                    clause
                        .units
                        .iter()
                        .enumerate()
                        .map(move |(index, used)| (position, index, used))
                })
                .map(|(clause, index, used)| resolve(clause, index, used))
                .collect()
        };
        let uses = ResolvedUses {
            interface: of_section(&parsed.interface),
            implementation: match depth {
                ParseDepth::Interface => Vec::new(),
                ParseDepth::Full => of_section(&parsed.implementation),
            },
        };
        // The compiler loads them after it has read the token behind `interface`, so a mode that is
        // selected there still counts.
        let start = match (&parsed.interface, &parsed.implementation) {
            (Some(interface), _) => TokenIndex(interface.span.start.0 + 1),
            (None, Some(implementation)) => implementation.span.start,
            (None, None) => TokenIndex(0),
        };
        let switches = parsed.switches_at(start);
        let file_name = file_stem(&self.unit_path(unit));
        let implicit_units = self
            .context(unit)
            .implicit_units(&file_name, switches.mode, switches.switches)
            .into_iter()
            .filter_map(|name| self.resolve_unit(unit, name, None))
            .collect();
        let name = match &parsed.name {
            Some(name) if !name.parts.is_empty() => dotted_name(parsed, &name.parts),
            _ => file_name,
        };
        Header {
            uses: Arc::new(uses),
            implicit_units,
            name: name.into(),
        }
    }

    /// Every unit that `from` could use, each name once and not sorted. For completion in `uses`
    /// clauses.
    pub fn visible_unit_names(&self, from: UnitKey) -> Cancellable<Arc<Vec<VisibleUnitName>>> {
        Ok(self.visible_units(from)?.names.clone())
    }

    fn visible_units_key(&self, from: UnitKey) -> (ContextId, Arc<Path>) {
        let path = self.unit_path(from);
        let directory = path.parent().unwrap_or(Path::new("")).into();
        (self.context_id(from), directory)
    }

    fn known_visible_units(&self, from: UnitKey) -> Option<Arc<VisibleUnits>> {
        let known = self.visible_units.read();
        let (revision, units) = known.get(&self.visible_units_key(from))?;
        (*revision == self.resolution_revision).then(|| units.clone())
    }

    fn visible_units(&self, from: UnitKey) -> Cancellable<Arc<VisibleUnits>> {
        if let Some(units) = self.known_visible_units(from) {
            return Ok(units);
        }
        let key = self.visible_units_key(from);
        let context = self.context(from);
        let mut names: Vec<VisibleUnitName> = context
            .visible_units()
            .into_iter()
            .map(|unit| VisibleUnitName {
                name: unit.name.into(),
                path: unit.file.into(),
                origin: unit.origin,
            })
            .collect();
        // Free Pascal also finds the units beside the one it compiles, wherever that is.
        let known: FxHashSet<String> = names.iter().map(|unit| unit.name.to_lowercase()).collect();
        let listing = context.installation().directories.listing(&key.1);
        for file in listing.unit_files() {
            let name = file_stem(Path::new(file));
            if !known.contains(&name.to_lowercase())
                && let Some((unit, origin)) = self.resolve_unit_with_origin(from, &name, None)
            {
                names.push(VisibleUnitName {
                    name: name.into(),
                    path: self.unit_path(unit),
                    origin,
                });
            }
        }
        let units =
            self.parallel_map(&names, |unit| Ok(self.resolve_unit(from, &unit.name, None)))?;
        let units = Arc::new(VisibleUnits {
            names: Arc::new(names),
            units,
        });
        self.visible_units
            .write()
            .insert(key, (self.resolution_revision, units.clone()));
        Ok(units)
    }
}

/// Parsed units and caches.
impl Workspace {
    /// The syntax tree of a unit. The result for `Interface` can have the depth `Full`. A file which
    /// can not be read is empty.
    ///
    /// Trees of whole units which are not open are dropped when they take too much memory, so do not
    /// expect the same `Arc` every time. Ids and tokens are the same.
    pub fn parsed(&self, unit: UnitKey, depth: ParseDepth) -> Arc<ParsedUnit> {
        self.settle();
        self.parsed_now(unit, depth)
    }

    /// Unique identifier for this workspace instance.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Changes whenever any document, file on disk, or project setting changes.
    pub fn revision(&self) -> u64 {
        self.revisions.load(Ordering::Acquire)
    }

    /// Changes when the interface of any unit changes, or when a name could stand for another unit.
    pub fn interface_revision(&self) -> u64 {
        self.settle();
        self.interface_revision.load(Ordering::Acquire)
    }

    /// Changes with every change of the unit's file or one of its include files.
    pub fn content_revision(&self, unit: UnitKey) -> u64 {
        self.settle();
        self.units
            .slot_of(unit)
            .map_or(0, |(_, slot)| slot.content_revision.load(Ordering::Acquire))
    }

    /// Returns the value of type `T` for the unit, computed at most once as long as the
    /// `dependencies` do not change. `T` is the key, so every query needs a type of its own:
    ///
    /// ```ignore
    /// struct InterfaceScope { ... }
    /// workspace.memoize(unit, Dependencies::Interfaces, || InterfaceScope::new(workspace, unit))
    /// ```
    ///
    /// `compute` may ask for memoized values of other units, also in circles as long as it breaks
    /// them itself; [`Self::is_computing`] tells when to. No lock is held meanwhile. In rare cases two
    /// threads compute the same value; both get the same `Arc` in the end. Do not hold locks which
    /// `compute` needs too when calling this. Values which depend on the content are dropped together
    /// with the syntax trees of units which have not been used for long.
    ///
    /// The results of [`Self::program_units`] and of the searches depend on more than what
    /// [`Dependencies`] can tell, so do not memoize them.
    pub fn memoize<T: Send + Sync + 'static>(
        &self,
        unit: UnitKey,
        dependencies: Dependencies,
        compute: impl FnOnce() -> Cancellable<T>,
    ) -> Cancellable<Arc<T>> {
        let interfaces = self.interface_revision();
        let (stamp, is_detail) = match dependencies {
            Dependencies::OwnInterface => ((self.interface_fingerprint(unit), 0), false),
            Dependencies::OwnContent => ((self.content_revision(unit), 0), true),
            Dependencies::Interfaces => ((0, interfaces), false),
            Dependencies::OwnContentAndInterfaces => {
                ((self.content_revision(unit), interfaces), true)
            }
        };
        self.memoize_with(unit, stamp, is_detail, compute)
    }

    fn memoize_with<T: Send + Sync + 'static>(
        &self,
        unit: UnitKey,
        stamp: Stamp,
        is_detail: bool,
        compute: impl FnOnce() -> Cancellable<T>,
    ) -> Cancellable<Arc<T>> {
        match self.units.unit(unit) {
            Some(record) => record.memos.get_or_compute(
                unit,
                stamp,
                is_detail,
                || self.check_cancelled(),
                compute,
            ),
            None => compute().map(Arc::new),
        }
    }

    /// For values which are computed quickly enough to do it in a cancelled request too.
    fn memoize_always<T: Send + Sync + 'static>(
        &self,
        unit: UnitKey,
        stamp: Stamp,
        is_detail: bool,
        compute: impl Fn() -> T,
    ) -> Arc<T> {
        let memoized = self.units.unit(unit).and_then(|record| {
            record
                .memos
                .get_or_compute(unit, stamp, is_detail, || Ok(()), || Ok(compute()))
                .ok()
        });
        memoized.unwrap_or_else(|| Arc::new(compute()))
    }

    /// Whether the caller is a part of computing the memoized `T` of the unit, so asking for it would
    /// never end. This looks at the stack of the thread. A thread of rayon that waits for others runs
    /// unrelated tasks meanwhile, so who uses this must not do anything in parallel (which includes
    /// [`Self::closure`] and the searches) while computing `T`.
    pub fn is_computing<T: 'static>(&self, unit: UnitKey) -> bool {
        memo::is_computing(unit, TypeId::of::<T>())
    }
}

fn dotted_name(parsed: &ParsedUnit, parts: &[TokenIndex]) -> String {
    let parts: Vec<&str> = parts
        .iter()
        .map(|part| parsed.token_text(*part).trim_start_matches('&'))
        .collect();
    parts.join(".")
}
