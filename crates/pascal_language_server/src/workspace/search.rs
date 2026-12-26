//! Searches over many units, which run in parallel and can be cancelled.

use std::{
    hash::{Hash, Hasher},
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
};

use parking_lot::Mutex;
use rayon::prelude::*;
use rustc_hash::{FxHashSet, FxHasher};

use crate::{
    project::files::normalize_path,
    syntax::{Name, ast::ParseDepth},
};

use super::{
    Cancellable, SearchScope, UnitKey, Workspace,
    cancellation::{RequestToken, current_request, with_request},
    files::hash_name,
};

struct Closure(Arc<[UnitKey]>);
struct Program(Arc<[UnitKey]>);

struct ClosureSearch<'a> {
    workspace: &'a Workspace,
    request: Option<RequestToken>,
    seen: Mutex<FxHashSet<UnitKey>>,
    root: UnitKey,
    with_implementations: bool,
}

impl ClosureSearch<'_> {
    fn dependencies(&self, unit: UnitKey) -> Vec<UnitKey> {
        let depth = if self.with_implementations || unit == self.root {
            ParseDepth::Full
        } else {
            ParseDepth::Interface
        };
        let uses = self.workspace.used_units(unit, depth);
        uses.interface
            .iter()
            .chain(&uses.implementation)
            .filter_map(|used| used.unit)
            .chain(self.workspace.implicit_units(unit).iter().copied())
            .collect()
    }

    fn visit<'scope>(&'scope self, scope: &rayon::Scope<'scope>, unit: UnitKey) {
        in_request(self.request.as_ref(), || {
            if self.workspace.check_cancelled().is_err() {
                return;
            }
            for used in self.dependencies(unit) {
                if self.seen.lock().insert(used) {
                    scope.spawn(move |scope| self.visit(scope, used));
                }
            }
        });
    }
}

impl Workspace {
    /// Applies the function to all items on the threads of rayon. Stops when the request is
    /// cancelled, for which the function does not have to check for itself.
    pub fn parallel_map<Item: Sync, Output: Send>(
        &self,
        items: &[Item],
        function: impl Fn(&Item) -> Cancellable<Output> + Sync,
    ) -> Cancellable<Vec<Output>> {
        let request = current_request();
        items
            .par_iter()
            .map(|item| {
                in_request(request.as_ref(), || {
                    self.check_cancelled()?;
                    function(item)
                })
            })
            .collect()
    }

    /// The Pascal files below the workspace roots and in the lists of its projects as units, each
    /// file in the context it belongs to and sorted by path. Include files only count through their
    /// units.
    pub fn workspace_units(&self) -> Cancellable<Arc<[UnitKey]>> {
        self.settle();
        let units = self
            .workspace_units
            .get_or_compute((self.resolution_revision, 0), || {
                let mut files: Vec<PathBuf> = self
                    .model
                    .workspace_files()
                    .units
                    .values()
                    .flatten()
                    .cloned()
                    .collect();
                for project in self.model.projects() {
                    files.extend(project.main_source.iter().map(|file| normalize_path(file)));
                    files.extend(
                        project
                            .units
                            .iter()
                            .filter(|unit| unit.exists)
                            .map(|unit| normalize_path(&unit.file)),
                    );
                }
                files.sort();
                files.dedup();
                let units = self.parallel_map(&files, |file| Ok(self.root_unit(file)))?;
                Ok(Arc::<[UnitKey]>::from(units))
            })?;
        Ok(Arc::clone(&units))
    }

    /// The unit with everything it uses, directly or not, in the order of a breadth-first search.
    /// Implementation sections only count for the unit itself, those of others do not matter for the
    /// meaning of its code. Parses the interfaces of all of them, so this is also the way to load a
    /// project in advance.
    pub fn closure(&self, unit: UnitKey) -> Cancellable<Arc<[UnitKey]>> {
        let interfaces = self.interface_revision();
        // Of its own content only the clauses matter, not what is typed into the bodies.
        let mut hasher = FxHasher::default();
        for used in self.search(unit, false).dependencies(unit) {
            used.hash(&mut hasher);
        }
        let closure = self.memoize_with(unit, (hasher.finish(), interfaces), false, || {
            Ok(Closure(self.find_closure(unit, false)?))
        })?;
        Ok(closure.0.clone())
    }

    fn search(&self, root: UnitKey, with_implementations: bool) -> ClosureSearch<'_> {
        ClosureSearch {
            workspace: self,
            request: current_request(),
            seen: Mutex::new(FxHashSet::from_iter([root])),
            root,
            with_implementations,
        }
    }

    /// Everything that is compiled when the unit, for example the main program of a project, is
    /// compiled. Unlike [`Self::closure`] this parses all units completely the first time.
    pub fn program_units(&self, unit: UnitKey) -> Cancellable<Arc<[UnitKey]>> {
        self.settle();
        // Every edit counts, as it can add a unit to the clause of an implementation.
        let stamp = (self.revisions.load(Ordering::Acquire), 0);
        let program = self.memoize_with(unit, stamp, false, || {
            Ok(Program(self.find_closure(unit, true)?))
        })?;
        Ok(program.0.clone())
    }

    fn find_closure(
        &self,
        root: UnitKey,
        with_implementations: bool,
    ) -> Cancellable<Arc<[UnitKey]>> {
        let search = self.search(root, with_implementations);
        rayon::scope(|scope| search.visit(scope, root));
        self.check_cancelled()?;
        // The results are cached now. Threads finish in any order, but the result has to be the same
        // every time.
        let mut seen = FxHashSet::from_iter([root]);
        let mut result = vec![root];
        let mut position = 0;
        while let Some(next) = result.get(position).copied() {
            for used in search.dependencies(next) {
                if seen.insert(used) {
                    result.push(used);
                }
            }
            position += 1;
        }
        Ok(result.into())
    }

    /// The units whose text, including their include files, contains one of the identifiers. Comments,
    /// strings and inactive code count too, so this only narrows down where to look. For references
    /// and rename: resolve the units in the result and look for the declaration.
    pub fn units_containing(
        &self,
        names: &[Name],
        scope: SearchScope,
    ) -> Cancellable<Vec<UnitKey>> {
        let units = self.units_in_scope(scope)?;
        let words: Vec<u32> = names.iter().map(|name| hash_name(*name)).collect();
        let contains = self.parallel_map(&units, |unit| {
            Ok(self.files.contains_word(&self.unit_path(*unit), &words)
                || self
                    .textual_includes(*unit)
                    .iter()
                    .any(|include| self.files.contains_word(include, &words)))
        })?;
        Ok(units
            .iter()
            .zip(contains)
            .filter_map(|(unit, contains)| contains.then_some(*unit))
            .collect())
    }

    fn units_in_scope(&self, scope: SearchScope) -> Cancellable<Arc<[UnitKey]>> {
        match scope {
            SearchScope::Workspace => self.workspace_units(),
            SearchScope::Program(unit) => self.program_units(unit),
        }
    }

    /// The units which name `unit` in one of their `uses` clauses.
    pub fn units_using(&self, unit: UnitKey, scope: SearchScope) -> Cancellable<Vec<UnitKey>> {
        self.settle();
        let last_part = |name: &str| Name::new(name.rsplit('.').next().unwrap_or(name));
        let name = last_part(&self.unit_name(unit));
        let mut names = vec![name];
        for project in self.model.projects() {
            for (alias, target) in &project.context.settings.unit_aliases {
                if last_part(target) == name {
                    names.push(last_part(alias));
                }
            }
        }
        let candidates = self.units_containing(&names, scope)?;
        let uses_unit = self.parallel_map(&candidates, |candidate| {
            let uses = self.used_units(*candidate, ParseDepth::Full);
            Ok(uses
                .interface
                .iter()
                .chain(&uses.implementation)
                .filter_map(|used| used.unit)
                .any(|used| self.is_same_file(used, unit)))
        })?;
        Ok(candidates
            .into_iter()
            .zip(uses_unit)
            .filter_map(|(candidate, uses_unit)| uses_unit.then_some(candidate))
            .collect())
    }
}

fn in_request<Output>(request: Option<&RequestToken>, function: impl FnOnce() -> Output) -> Output {
    match request {
        Some(request) => with_request(request, function),
        None => function(),
    }
}
