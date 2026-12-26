//! Names of declarations for searches over many units, small enough to keep them for all units.

use std::{path::Path, sync::Arc};

use crate::{
    project::context::UnitOrigin,
    syntax::{
        Name, ParsedUnit,
        ast::{DeclarationId, DeclarationKind, ParseDepth, TypeKind},
    },
};

use super::{Cancellable, UnitKey, VisibleUnitName, Workspace};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnitSymbolKind {
    Type,
    Constant,
    Variable,
    EnumerationValue,
    Procedure,
    /// Members only take part in [`Workspace::search_symbols`].
    Method,
    Property,
}

/// A declaration at unit level, a value of an enumeration that is visible there, or a member.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitSymbol {
    pub unit: UnitKey,
    pub declaration: DeclarationId,
    pub name: Name,
    /// The name as it is written in the declaration.
    pub spelling: Arc<str>,
    pub kind: UnitSymbolKind,
    /// The type of a member.
    pub container: Option<Arc<str>>,
}

/// A symbol of a unit that can be added to a `uses` clause.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleSymbol {
    pub symbol: UnitSymbol,
    /// What to write into the `uses` clause.
    pub unit_name: Arc<str>,
    pub unit_path: Arc<Path>,
    pub origin: UnitOrigin,
}

/// A name of one interface, see [`Workspace::visit_interface_symbols`].
#[derive(Clone, Copy, Debug)]
pub struct InterfaceSymbol<'a> {
    pub declaration: DeclarationId,
    pub name: Name,
    pub spelling: &'a str,
    pub kind: UnitSymbolKind,
}

/// One bit per letter or digit of a lowercase text. A text which contains the characters of another
/// one in any order has all of its bits, so most names need no closer look in a fuzzy search.
pub fn letters_of(text: &str) -> u32 {
    text.bytes().fold(0, |letters, byte| {
        letters
            | match byte {
                b'a'..=b'z' => 1 << (byte - b'a'),
                b'0'..=b'9' => 1 << 26,
                b'_' => 1 << 27,
                _ => 0,
            }
    })
}

/// A part of [`SymbolTable::spellings`]. There are hundreds of thousands of symbols, so they do not
/// have strings of their own.
#[derive(Clone, Copy, Debug)]
struct Spelling {
    start: u32,
    end: u32,
}

#[derive(Debug)]
struct Entry {
    /// The lowercase name.
    text: &'static str,
    name: Name,
    declaration: DeclarationId,
    spelling: Spelling,
    container: Option<Spelling>,
    kind: UnitSymbolKind,
    letters: u32,
}

#[derive(Debug, Default)]
pub(super) struct SymbolTable {
    /// Sorted by name.
    entries: Box<[Entry]>,
    spellings: Box<str>,
}

impl SymbolTable {
    fn new(collector: Collector) -> Self {
        let Collector {
            mut entries,
            spellings,
            ..
        } = collector;
        entries.sort_by_key(|entry| (entry.text, entry.declaration));
        Self {
            entries: entries.into_boxed_slice(),
            spellings: spellings.into_boxed_str(),
        }
    }

    fn spelling(&self, spelling: Spelling) -> &str {
        self.spellings
            .get(spelling.start as usize..spelling.end as usize)
            .unwrap_or_default()
    }

    fn symbol(&self, entry: &Entry, unit: UnitKey) -> UnitSymbol {
        UnitSymbol {
            unit,
            declaration: entry.declaration,
            name: entry.name,
            spelling: self.spelling(entry.spelling).into(),
            kind: entry.kind,
            container: entry
                .container
                .map(|container| self.spelling(container).into()),
        }
    }

    /// What other units see.
    fn of_interface(parsed: &ParsedUnit) -> Self {
        let mut collector = Collector::new(parsed);
        if let Some(interface) = &parsed.interface {
            for declaration in &interface.declarations {
                collector.add(*declaration, false);
            }
        }
        Self::new(collector)
    }

    /// What the user may want to go to.
    fn of_unit(parsed: &ParsedUnit) -> Self {
        let mut collector = Collector::new(parsed);
        let sections = [&parsed.interface, &parsed.implementation];
        for section in sections.into_iter().flatten() {
            for declaration in &section.declarations {
                collector.add(*declaration, true);
            }
        }
        Self::new(collector)
    }

    fn starting_with(&self, prefix: &str) -> impl Iterator<Item = &Entry> {
        let start = self.entries.partition_point(|entry| entry.text < prefix);
        self.entries
            .iter()
            .skip(start)
            .take_while(move |entry| entry.text.starts_with(prefix))
    }
}

struct Collector<'a> {
    parsed: &'a ParsedUnit,
    entries: Vec<Entry>,
    spellings: String,
}

impl<'a> Collector<'a> {
    fn new(parsed: &'a ParsedUnit) -> Self {
        Self {
            parsed,
            entries: Vec::new(),
            spellings: String::new(),
        }
    }

    fn push(
        &mut self,
        id: DeclarationId,
        kind: UnitSymbolKind,
        container: Option<Spelling>,
    ) -> Option<Spelling> {
        let declaration = self.parsed.declarations.get(id)?;
        if declaration.name.is_empty() {
            return None;
        }
        let start = self.spellings.len() as u32;
        self.spellings.push_str(
            self.parsed
                .token_text(declaration.name_token)
                .trim_start_matches('&'),
        );
        let spelling = Spelling {
            start,
            end: self.spellings.len() as u32,
        };
        self.entries.push(Entry {
            text: declaration.name.as_str(),
            name: declaration.name,
            declaration: id,
            kind,
            spelling,
            container,
            letters: letters_of(declaration.name.as_str()),
        });
        Some(spelling)
    }

    fn add(&mut self, id: DeclarationId, with_members: bool) {
        let Some(declaration) = self.parsed.declarations.get(id) else {
            return;
        };
        match &declaration.kind {
            DeclarationKind::Type(ty) => {
                let definition = ty
                    .definition
                    .and_then(|definition| self.parsed.types.get(definition))
                    .map(|definition| &definition.kind);
                if matches!(definition, Some(TypeKind::Structure(structure)) if structure.is_forward)
                {
                    return;
                }
                let name = self.push(id, UnitSymbolKind::Type, None);
                match definition {
                    Some(TypeKind::Enumeration { values, scoped }) if !scoped => {
                        for value in values {
                            self.push(*value, UnitSymbolKind::EnumerationValue, None);
                        }
                    }
                    Some(TypeKind::Structure(structure)) if with_members => {
                        for member in &structure.members {
                            self.add_member(*member, name);
                        }
                    }
                    _ => {}
                }
            }
            DeclarationKind::Constant(_) => {
                self.push(id, UnitSymbolKind::Constant, None);
            }
            DeclarationKind::Variable(_) => {
                self.push(id, UnitSymbolKind::Variable, None);
            }
            // The methods are listed with their type already.
            DeclarationKind::Procedure(procedure) if procedure.qualifier.is_empty() => {
                self.push(id, UnitSymbolKind::Procedure, None);
            }
            _ => {}
        }
    }

    fn add_member(&mut self, id: DeclarationId, container: Option<Spelling>) {
        let kind = match self.parsed.declarations.get(id).map(|member| &member.kind) {
            Some(DeclarationKind::Procedure(_)) => UnitSymbolKind::Method,
            Some(DeclarationKind::Property(_)) => UnitSymbolKind::Property,
            _ => return,
        };
        self.push(id, kind, container);
    }
}

/// How well a lowercase name fits what the user has typed, higher is better.
fn score(name: &str, spelling: &str, query: &str) -> Option<u32> {
    if query.is_empty() {
        return Some(0);
    }
    let shortness = 100 - name.len().min(100) as u32;
    if name == query {
        return Some(4_000);
    }
    if name.starts_with(query) {
        return Some(3_000 + shortness);
    }
    // `TFoo` is what everybody calls `Foo`.
    if name.get(1..).is_some_and(|rest| rest.starts_with(query)) {
        return Some(2_500 + shortness);
    }
    if name.contains(query) {
        return Some(2_000 + shortness);
    }
    let mut characters = query.chars().peekable();
    let mut word_starts = 0;
    let mut previous_is_letter = false;
    // The spelling only differs in case, except for rare characters.
    for character in spelling.chars() {
        let Some(wanted) = characters.peek() else {
            break;
        };
        if character.to_lowercase().next() == Some(*wanted) {
            characters.next();
            if character.is_uppercase() || !previous_is_letter {
                word_starts += 1;
            }
        }
        previous_is_letter = character.is_alphabetic();
    }
    characters
        .peek()
        .is_none()
        .then_some(500 + word_starts * 50 + shortness)
}

impl Workspace {
    fn interface_symbols(&self, unit: UnitKey) -> Arc<SymbolTable> {
        let Some((_, slot)) = self.units.slot_of(unit) else {
            return Arc::default();
        };
        if let Some(symbols) = &slot.state.lock().interface_symbols {
            return symbols.clone();
        }
        let parsed = self.parsed_for_index(unit, ParseDepth::Interface);
        let symbols = Arc::new(SymbolTable::of_interface(&parsed));
        slot.state.lock().interface_symbols = Some(symbols.clone());
        symbols
    }

    fn all_symbols(&self, unit: UnitKey) -> Arc<SymbolTable> {
        let Some((_, slot)) = self.units.slot_of(unit) else {
            return Arc::default();
        };
        if let Some(symbols) = &slot.state.lock().workspace_symbols {
            return symbols.clone();
        }
        let parsed = self.parsed_for_index(unit, ParseDepth::Full);
        let symbols = Arc::new(SymbolTable::of_unit(&parsed));
        slot.state.lock().workspace_symbols = Some(symbols.clone());
        symbols
    }

    /// The symbols called `name` in the interfaces of all units that `from` could use, for "add unit
    /// to uses". The first call for a project indexes all visible units, which takes long enough to
    /// do it in advance with [`Self::index_visible_symbols`].
    pub fn visible_symbols(&self, from: UnitKey, name: Name) -> Cancellable<Vec<VisibleSymbol>> {
        self.find_visible_symbols(from, |symbols| {
            symbols
                .starting_with(name.as_str())
                .take_while(|entry| entry.name == name)
                .collect()
        })
    }

    /// Like [`Self::visible_symbols`] for all names with a prefix, to complete identifiers whose unit
    /// is not used yet. Not sorted.
    pub fn visible_symbols_with_prefix(
        &self,
        from: UnitKey,
        prefix: &str,
    ) -> Cancellable<Vec<VisibleSymbol>> {
        let prefix = prefix.to_lowercase();
        self.find_visible_symbols(from, |symbols| symbols.starting_with(&prefix).collect())
    }

    /// Calls `visit` with the declarations at unit level in the interface of a unit whose names contain
    /// all characters of `query`, which has to be lowercase, sorted by name.
    pub fn visit_interface_symbols(
        &self,
        unit: UnitKey,
        query: &str,
        mut visit: impl FnMut(InterfaceSymbol),
    ) {
        let letters = letters_of(query);
        let symbols = self.interface_symbols(unit);
        for entry in &symbols.entries {
            if entry.letters & letters == letters {
                visit(InterfaceSymbol {
                    declaration: entry.declaration,
                    name: entry.name,
                    spelling: symbols.spelling(entry.spelling),
                    kind: entry.kind,
                });
            }
        }
    }

    /// Whether [`Self::visible_symbols`] answers without indexing many units first.
    pub fn is_symbol_index_ready(&self, from: UnitKey) -> bool {
        self.known_visible_units(from).is_some_and(|visible| {
            visible.units.iter().flatten().all(|unit| {
                self.units
                    .slot_of(*unit)
                    .is_none_or(|(_, slot)| slot.state.lock().interface_symbols.is_some())
            })
        })
    }

    pub fn index_visible_symbols(&self, from: UnitKey) -> Cancellable<()> {
        self.find_visible_symbols(from, |_| Vec::new()).map(|_| ())
    }

    fn find_visible_symbols(
        &self,
        from: UnitKey,
        select: impl Fn(&SymbolTable) -> Vec<&Entry> + Sync,
    ) -> Cancellable<Vec<VisibleSymbol>> {
        self.settle();
        let visible = self.visible_units(from)?;
        let units: Vec<(&VisibleUnitName, UnitKey)> = visible
            .names
            .iter()
            .zip(visible.units.iter())
            .filter_map(|(name, unit)| Some((name, (*unit)?)))
            .collect();
        let found = self.parallel_map(&units, |(visible, unit)| {
            let symbols = self.interface_symbols(*unit);
            Ok(select(&symbols)
                .into_iter()
                .map(|entry| VisibleSymbol {
                    symbol: symbols.symbol(entry, *unit),
                    unit_name: visible.name.clone(),
                    unit_path: visible.path.clone(),
                    origin: visible.origin,
                })
                .collect::<Vec<_>>())
        })?;
        Ok(found.into_iter().flatten().collect())
    }

    /// For `workspace/symbol`: declarations of all units of the workspace whose name contains the
    /// characters of `query` in this order. `TFoo.Bar` finds members of matching types only. The best
    /// matches come first.
    pub fn search_symbols(&self, query: &str, limit: usize) -> Cancellable<Vec<UnitSymbol>> {
        self.settle();
        let query = query.trim().to_lowercase();
        let (container, query) = match query.rsplit_once('.') {
            Some((container, name)) => (Some(container), name),
            None => (None, query.as_str()),
        };
        let units = self.workspace_units()?;
        let found = self.parallel_map(&units, |unit| {
            let symbols = self.all_symbols(*unit);
            let mut found: Vec<(u32, UnitSymbol)> = symbols
                .entries
                .iter()
                .filter(|entry| match (container, entry.container) {
                    (Some(container), Some(name)) => {
                        let name = symbols.spelling(name);
                        score(&name.to_lowercase(), name, container).is_some()
                    }
                    (Some(_), None) => false,
                    (None, _) => true,
                })
                .filter_map(|entry| {
                    let spelling = symbols.spelling(entry.spelling);
                    Some((score(entry.text, spelling, query)?, entry))
                })
                .map(|(score, entry)| {
                    // Of equal names the types are more interesting than their members.
                    let score = score * 2 + u32::from(entry.container.is_none());
                    (score, symbols.symbol(entry, *unit))
                })
                .collect();
            sort_matches(&mut found);
            found.truncate(limit);
            Ok(found)
        })?;
        let mut found: Vec<_> = found.into_iter().flatten().collect();
        sort_matches(&mut found);
        found.truncate(limit);
        Ok(found.into_iter().map(|(_, symbol)| symbol).collect())
    }
}

fn sort_matches(matches: &mut [(u32, UnitSymbol)]) {
    matches.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .cmp(left_score)
            .then_with(|| left.spelling.cmp(&right.spelling))
            .then_with(|| left.unit.cmp(&right.unit))
            .then_with(|| left.declaration.cmp(&right.declaration))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn better_matches_score_higher() {
        let score = |spelling: &str, query: &str| score(&spelling.to_lowercase(), spelling, query);
        let ordered = ["Edit", "EditForm", "TEditForm", "MyEdit", "ExtraDIgiT"];
        let scores: Vec<_> = ordered.iter().map(|name| score(name, "edit")).collect();
        assert!(
            scores.is_sorted_by(|left, right| left > right),
            "{scores:?}"
        );
        assert_eq!(score("Exit", "edit"), None);
        assert!(score("TFormMain", "fm") > score("Affirm", "fm"));
    }
}
