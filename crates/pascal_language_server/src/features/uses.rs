//! `uses` clauses: adding and removing units, and which of them are needed.

use std::{ops::Range, path::Path};

use rustc_hash::{FxHashMap, FxHashSet};

use super::source_edit::{self, Gap, MAX_LINE_LENGTH};
use crate::{
    project::context::UnitOrigin,
    semantics::{Access, Definition, Semantics},
    syntax::{
        Name, ParsedUnit,
        ast::{
            DeclarationKind, ParseDepth, ProcedureKind, Section, SyntaxErrorKind, TypeKind,
            UnitKind, UsedUnit, UsesClause, UsesKind,
        },
        token::{FileIndex, Keyword, TokenIndex, TokenKind, TokenSpan},
    },
    workspace::{Cancellable, ResolvedUse, UnitKey, Workspace},
};

/// These have to be initialized before all others, in this order.
const FIRST_UNITS: &[&str] = &["cmem", "sharedmem", "lineinfo", "heaptrc", "cthreads"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UsesSection {
    /// In a program the only one.
    Main,
    Implementation,
}

/// A change of one of the files a unit consists of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsesEdit {
    pub file: FileIndex,
    pub range: Range<u32>,
    pub before: Gap,
    pub text: String,
    pub after: Gap,
}

/// The section whose clause has to name a unit so that it can be used at a token.
pub fn section_at(parsed: &ParsedUnit, token: TokenIndex) -> UsesSection {
    match (&parsed.interface, &parsed.implementation) {
        (Some(_), Some(implementation)) if token >= implementation.span.start => {
            UsesSection::Implementation
        }
        _ => UsesSection::Main,
    }
}

fn section(parsed: &ParsedUnit, section: UsesSection) -> Option<&Section> {
    match section {
        UsesSection::Main => parsed.interface.as_ref().or(parsed.implementation.as_ref()),
        UsesSection::Implementation => parsed.implementation.as_ref(),
    }
}

fn clause_of(section: &Section) -> Option<&UsesClause> {
    section
        .uses
        .iter()
        .find(|clause| clause.kind != UsesKind::Requires)
}

fn text_of(parsed: &ParsedUnit, file: FileIndex) -> &str {
    parsed
        .files
        .get(file.0 as usize)
        .map_or("", |file| &*file.text)
}

/// The changes which make a unit available in a section. `path` is where the unit is, to put it
/// beside its relatives. Empty when it is available already.
pub fn add_unit(
    workspace: &Workspace,
    unit: UnitKey,
    parsed: &ParsedUnit,
    name: &str,
    path: &Path,
    target: UsesSection,
) -> Vec<UsesEdit> {
    let uses = workspace.used_units(unit, ParseDepth::Full);
    let is_named = |used: &&ResolvedUse| used.name.eq_ignore_ascii_case(name);
    let main = if parsed.interface.is_some() {
        &uses.interface
    } else {
        &uses.implementation
    };
    if main.iter().any(|used| is_named(&used)) {
        return Vec::new();
    }
    let mut edits = Vec::new();
    if parsed.interface.is_some()
        && let Some(used) = uses.implementation.iter().find(is_named)
    {
        if target == UsesSection::Implementation {
            return Vec::new();
        }
        edits.extend(remove_unit(parsed, UsesSection::Implementation, used));
    }
    let Some(section) = section(parsed, target) else {
        return edits;
    };
    let siblings = match target {
        UsesSection::Main => main,
        UsesSection::Implementation => &uses.implementation,
    };
    let edit = match clause_of(section).filter(|clause| !clause.units.is_empty()) {
        Some(clause) => {
            let paths: Vec<Option<std::sync::Arc<Path>>> = (0..clause.units.len())
                .map(|index| {
                    siblings
                        .iter()
                        .find(|used| used.index == index)
                        .and_then(|used| used.unit)
                        .map(|unit| workspace.unit_path(unit))
                })
                .collect();
            extend_clause(parsed, clause, &paths, name, path)
        }
        None => new_clause(parsed, section, name),
    };
    edits.extend(edit);
    edits
}

fn extend_clause(
    parsed: &ParsedUnit,
    clause: &UsesClause,
    paths: &[Option<std::sync::Arc<Path>>],
    name: &str,
    path: &Path,
) -> Option<UsesEdit> {
    let rank = |name: &str| {
        FIRST_UNITS
            .iter()
            .position(|first| first.eq_ignore_ascii_case(name))
    };
    let unit_name = |used: &UsedUnit| dotted_name(parsed, used);
    let anchor = if let Some(own) = rank(name) {
        let before = clause
            .units
            .iter()
            .take_while(|used| rank(&unit_name(used)).is_some_and(|other| other < own))
            .count();
        match before.checked_sub(1) {
            Some(index) => clause.units.get(index)?,
            None => {
                let first = parsed.token(clause.units.first()?.span.start)?;
                return Some(UsesEdit {
                    file: first.file,
                    range: first.start..first.start,
                    before: Gap::None,
                    text: format!("{name}, "),
                    after: Gap::None,
                });
            }
        }
    } else {
        let keyword = parsed.token(clause.span.start)?;
        // Behind a unit in a conditional part the new one would be in it too.
        let is_unconditional = |used: &UsedUnit| {
            parsed.token(used.span.start).is_some_and(|token| {
                token.file == keyword.file
                    && condition_depth(parsed, keyword.file, keyword.end..token.start) == 0
            })
        };
        clause
            .units
            .iter()
            .enumerate()
            .filter(|(_, used)| is_unconditional(used))
            .min_by_key(|(index, _)| {
                let distance = paths
                    .get(*index)
                    .and_then(|sibling| sibling.as_deref())
                    .map_or(usize::MAX, |sibling| path_distance(sibling, path));
                (distance, std::cmp::Reverse(*index))
            })
            .map(|(_, used)| used)
            .or(clause.units.last())?
    };

    let index = clause
        .units
        .iter()
        .position(|used| used.span == anchor.span)?;
    let last = parsed.token(TokenIndex(anchor.span.end.0.checked_sub(1)?))?;
    let file = last.file;
    let text = text_of(parsed, file);
    let start_of = |used: &UsedUnit| {
        parsed
            .token(used.span.start)
            .filter(|token| token.file == file)
            .map(|token| token.start)
    };
    let anchor_start = start_of(anchor)?;
    let neighbor = clause
        .units
        .get(index + 1)
        .or_else(|| clause.units.get(index.checked_sub(1)?))
        .and_then(start_of);
    let starts_line = |start: u32| source_edit::is_first_in_line(text, start);
    let is_one_per_line = starts_line(anchor_start) && neighbor.is_some_and(starts_line);
    let line = source_edit::line_start(text, last.end)..source_edit::line_end(text, last.end);
    let is_too_long = (line.end - line.start) as usize + name.len() + 2 > MAX_LINE_LENGTH;
    let separator = if is_one_per_line || is_too_long {
        let indentation = if starts_line(anchor_start) {
            source_edit::line_indentation(text, anchor_start).to_owned()
        } else {
            format!("{}  ", source_edit::line_indentation(text, anchor_start))
        };
        format!(",\n{indentation}")
    } else {
        ", ".to_owned()
    };
    Some(UsesEdit {
        file,
        range: last.end..last.end,
        before: Gap::None,
        text: format!("{separator}{name}"),
        after: Gap::None,
    })
}

/// How many conditional directives are open at the end of a range.
fn condition_depth(parsed: &ParsedUnit, file: FileIndex, range: Range<u32>) -> i32 {
    parsed
        .directives
        .iter()
        .filter(|directive| {
            directive.range.file == file
                && range.start <= directive.range.start
                && directive.range.end <= range.end
        })
        .map(|directive| match directive.name.as_str() {
            "ifdef" | "ifndef" | "if" | "ifopt" | "ifc" => 1,
            "endif" | "ifend" | "endc" => -1,
            _ => 0,
        })
        .sum()
}

/// The number of directories between two files.
fn path_distance(left: &Path, right: &Path) -> usize {
    let (left, right) = (left.parent(), right.parent());
    let (Some(left), Some(right)) = (left, right) else {
        return usize::MAX;
    };
    let common = left
        .components()
        .zip(right.components())
        .take_while(|(left, right)| left == right)
        .count();
    left.components().count() + right.components().count() - 2 * common
}

fn new_clause(parsed: &ParsedUnit, section: &Section, name: &str) -> Option<UsesEdit> {
    let first = parsed.token(section.span.start)?;
    let is_unit = matches!(
        first.kind,
        TokenKind::Keyword(Keyword::Interface | Keyword::Implementation)
    );
    let (file, offset) = if is_unit {
        (first.file, first.end)
    } else {
        behind_header(parsed)
    };
    let has_own_lines = [&parsed.interface, &parsed.implementation]
        .into_iter()
        .flatten()
        .filter_map(clause_of)
        .any(|clause| {
            clause
                .units
                .first()
                .and_then(|used| parsed.token(used.span.start))
                .is_some_and(|token| {
                    source_edit::is_first_in_line(text_of(parsed, token.file), token.start)
                })
        });
    let text = if has_own_lines {
        format!("uses\n  {name};")
    } else {
        format!("uses {name};")
    };
    Some(UsesEdit {
        file,
        range: offset..offset,
        before: Gap::EmptyLine,
        text,
        after: Gap::EmptyLine,
    })
}

/// Behind `program Foo;` and the directives which follow it.
fn behind_header(parsed: &ParsedUnit) -> (FileIndex, u32) {
    let header_end = parsed.name.as_ref().and_then(|_| {
        parsed
            .tokens
            .iter()
            .take(64)
            .find(|token| token.kind == TokenKind::Semicolon)
            .filter(|token| token.file == FileIndex::ROOT)
            .map(|token| token.end)
    });
    let mut offset = header_end.unwrap_or(0);
    let text = text_of(parsed, FileIndex::ROOT);
    for directive in &parsed.directives {
        if directive.range.file != FileIndex::ROOT || directive.range.start < offset {
            continue;
        }
        let is_adjacent = text
            .get(offset as usize..directive.range.start as usize)
            .is_some_and(|between| between.trim().is_empty());
        if !is_adjacent || matches!(directive.name.as_str(), "ifdef" | "ifndef" | "if" | "r") {
            break;
        }
        offset = directive.range.end;
    }
    (FileIndex::ROOT, offset)
}

pub fn dotted_name(parsed: &ParsedUnit, used: &UsedUnit) -> String {
    let parts: Vec<&str> = used
        .name
        .parts
        .iter()
        .map(|part| parsed.token_text(*part).trim_start_matches('&'))
        .collect();
    parts.join(".")
}

/// The change that takes a unit out of its clause.
pub fn remove_unit(
    parsed: &ParsedUnit,
    target: UsesSection,
    used: &ResolvedUse,
) -> Option<UsesEdit> {
    let clause = section(parsed, target)?.uses.get(used.clause)?;
    remove_entry(parsed, clause, used.index)
}

/// The changes that take every unused unit out, without overlapping edits.
pub fn remove_unused_units(parsed: &ParsedUnit, unused: &[UnusedUnit]) -> Vec<UsesEdit> {
    let mut by_clause: FxHashMap<(UsesSection, usize), Vec<usize>> = FxHashMap::default();
    for entry in unused {
        by_clause
            .entry((entry.section, entry.used.clause))
            .or_default()
            .push(entry.used.index);
    }
    let mut edits = Vec::new();
    for ((section_kind, clause_index), mut indices) in by_clause {
        let Some(clause) =
            section(parsed, section_kind).and_then(|section| section.uses.get(clause_index))
        else {
            continue;
        };
        indices.sort_unstable();
        indices.dedup();
        if indices.len() == clause.units.len() {
            if let Some(first) = unused
                .iter()
                .find(|entry| entry.section == section_kind && entry.used.clause == clause_index)
                && let Some(edit) = remove_unit(parsed, section_kind, &first.used)
            {
                // Removing every unit of a plain clause takes the clause with it.
                if clause.units.len() == 1 {
                    edits.push(edit);
                    continue;
                }
                let range_of = |span: TokenSpan| {
                    let first = parsed.token(span.start)?;
                    let last = parsed.token(TokenIndex(span.end.0.checked_sub(1)?))?;
                    (first.file == last.file).then_some((first.file, first.start..last.end))
                };
                if let Some((file, whole)) = range_of(clause.span) {
                    let text = text_of(parsed, file);
                    let clause_text = text
                        .get(whole.start as usize..whole.end as usize)
                        .unwrap_or_default();
                    if !clause_text.contains("{$") {
                        let start = source_edit::line_start(text, whole.start);
                        let end = source_edit::line_end(text, whole.end);
                        let behind = text.get(end as usize..).unwrap_or_default();
                        let blank = behind.len() - behind.trim_start_matches(['\r', '\n']).len();
                        edits.push(UsesEdit {
                            file,
                            range: start..end + blank as u32,
                            before: Gap::None,
                            text: String::new(),
                            after: Gap::None,
                        });
                        continue;
                    }
                }
            }
        }
        let mut ranges = Vec::new();
        let mut file = None;
        for index in indices {
            let Some(unit) = unused.iter().find(|entry| {
                entry.section == section_kind
                    && entry.used.clause == clause_index
                    && entry.used.index == index
            }) else {
                continue;
            };
            if let Some(edit) = remove_unit(parsed, section_kind, &unit.used) {
                file = Some(edit.file);
                ranges.push(edit.range);
            }
        }
        let Some(file) = file else {
            continue;
        };
        ranges.sort_by_key(|range| range.start);
        let mut merged: Vec<Range<u32>> = Vec::new();
        for range in ranges {
            if let Some(last) = merged.last_mut()
                && range.start <= last.end
            {
                last.end = last.end.max(range.end);
            } else {
                merged.push(range);
            }
        }
        for range in merged {
            edits.push(UsesEdit {
                file,
                range,
                before: Gap::None,
                text: String::new(),
                after: Gap::None,
            });
        }
    }
    edits
}

fn remove_entry(parsed: &ParsedUnit, clause: &UsesClause, index: usize) -> Option<UsesEdit> {
    let entry = clause.units.get(index)?;
    let range_of = |span: TokenSpan| {
        let first = parsed.token(span.start)?;
        let last = parsed.token(TokenIndex(span.end.0.checked_sub(1)?))?;
        (first.file == last.file).then_some((first.file, first.start..last.end))
    };
    let (file, own) = range_of(entry.span)?;
    let text = text_of(parsed, file);
    let removal = |range: Range<u32>| UsesEdit {
        file,
        range,
        before: Gap::None,
        text: String::new(),
        after: Gap::None,
    };
    let neighbor = |index: Option<usize>| {
        index
            .and_then(|index| clause.units.get(index))
            .and_then(|unit| range_of(unit.span))
            .filter(|(other, _)| *other == file)
            .map(|(_, range)| range)
    };
    let previous = neighbor(index.checked_sub(1));
    let next = neighbor(Some(index + 1));
    // Comments and directives between two units stay.
    let is_plain = |range: Range<u32>| {
        text.get(range.start as usize..range.end as usize)
            .is_some_and(|between| {
                between
                    .chars()
                    .all(|character| character.is_whitespace() || character == ',')
            })
    };
    let adjacent_comma_after = text
        .get(own.end as usize..)
        .map(|behind| behind.trim_start())
        .is_some_and(|behind| behind.starts_with(','));
    let adjacent_comma_before = text
        .get(..own.start as usize)
        .map(|before| before.trim_end())
        .is_some_and(|before| before.ends_with(','));
    if !adjacent_comma_after && !adjacent_comma_before && clause.units.len() > 1 {
        return Some(removal(own));
    }
    if clause.units.len() == 1 {
        let (_, whole) = range_of(clause.span)?;
        let clause_text = text
            .get(whole.start as usize..whole.end as usize)
            .unwrap_or_default();
        let keeps_directives = clause_text.contains("{$")
            || parsed.inactive_ranges.iter().any(|range| {
                range.file == file && range.start < whole.end && whole.start < range.end
            });
        if keeps_directives {
            return Some(removal(own));
        }
        let start = source_edit::line_start(text, whole.start);
        let is_alone = is_plain(start..whole.start)
            && is_plain(whole.end..source_edit::line_end(text, whole.end));
        if !is_alone {
            return Some(removal(whole));
        }
        let end = source_edit::line_end(text, whole.end);
        let behind = text.get(end as usize..).unwrap_or_default();
        let blank = behind.len() - behind.trim_start_matches(['\r', '\n']).len();
        return Some(removal(start..end + blank as u32));
    }
    let shares_line_with_next = next.as_ref().is_some_and(|next| {
        !text
            .get(own.end as usize..next.start as usize)
            .is_some_and(|between| between.contains('\n'))
    });
    if let Some(next) = &next
        && is_plain(own.end..next.start)
        && (previous.is_none()
            || shares_line_with_next && source_edit::is_first_in_line(text, own.start))
    {
        return Some(removal(own.start..next.start));
    }
    if let Some(previous) = &previous
        && is_plain(previous.end..own.start)
    {
        return Some(removal(previous.end..own.end));
    }
    // With the comma behind it, or the one in front of the last unit.
    let comma_behind = parsed
        .token(entry.span.end)
        .filter(|token| token.kind == TokenKind::Comma && token.file == file);
    if let Some(comma) = comma_behind {
        return Some(removal(own.start..comma.end));
    }
    let comma = parsed
        .token(TokenIndex(entry.span.start.0.checked_sub(1)?))
        .filter(|token| token.kind == TokenKind::Comma && token.file == file)?;
    is_plain(comma.start..own.start).then(|| removal(comma.start..own.end))
}

// ---------------------------------------------------------------------------------------------
// Findings
// ---------------------------------------------------------------------------------------------

/// An identifier nothing is known about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnresolvedIdentifier {
    pub token: TokenIndex,
    /// False when a unit, an include file or an ancestor is missing which may declare it.
    pub is_certain: bool,
}

/// The identifiers which are not declared anywhere, in source order. Those near syntax errors are
/// left out, because they may only look like names.
pub fn unresolved_identifiers(
    semantics: &Semantics,
    unit: UnitKey,
) -> Cancellable<Vec<UnresolvedIdentifier>> {
    let parsed = semantics.tree(unit);
    let is_incomplete = parsed
        .errors
        .iter()
        .any(|error| error.kind == SyntaxErrorKind::MissingInclude);
    let mut broken_lines = FxHashSet::default();
    for error in &parsed.errors {
        let text = text_of(parsed, error.range.file);
        broken_lines.insert((
            error.range.file,
            source_edit::line_start(text, error.range.start),
        ));
    }
    let mut result = Vec::new();
    for resolution in semantics.resolutions(unit)? {
        for unresolved in &resolution.unresolved {
            let Some(token) = parsed.token(unresolved.token) else {
                continue;
            };
            let line = source_edit::line_start(text_of(parsed, token.file), token.start);
            if token.kind != TokenKind::Identifier
                || token.from_macro
                || broken_lines.contains(&(token.file, line))
            {
                continue;
            }
            result.push(UnresolvedIdentifier {
                token: unresolved.token,
                is_certain: unresolved.is_certain && !is_incomplete,
            });
        }
    }
    result.sort_by_key(|unresolved| unresolved.token);
    result.dedup_by_key(|unresolved| unresolved.token);
    Ok(result)
}

/// A unit in a `uses` clause without which the code means the same.
#[derive(Clone, Debug)]
pub struct UnusedUnit {
    pub section: UsesSection,
    pub used: ResolvedUse,
    /// The name with the `in` clause.
    pub span: TokenSpan,
}

/// The units nothing refers to. Left out are those which do something without being named: they have
/// code that runs at the start, or declare operators or helpers.
pub fn unused_units(semantics: &Semantics, unit: UnitKey) -> Cancellable<Vec<UnusedUnit>> {
    let workspace = semantics.workspace();
    let parsed = semantics.tree(unit);
    let uses = workspace.used_units(unit, ParseDepth::Full);
    let sections = [
        (UsesSection::Main, &parsed.interface, &uses.interface),
        (
            if parsed.interface.is_some() {
                UsesSection::Implementation
            } else {
                UsesSection::Main
            },
            &parsed.implementation,
            &uses.implementation,
        ),
    ];
    let has_missing_include = parsed
        .errors
        .iter()
        .any(|error| error.kind == SyntaxErrorKind::MissingInclude);
    if has_missing_include || parsed.kind == UnitKind::Fragment || parsed.kind == UnitKind::Package
    {
        return Ok(Vec::new());
    }

    let mut candidates = Vec::new();
    for (section, tree, uses) in sections {
        let Some(tree) = tree else { continue };
        for used in uses {
            let Some(entry) = tree
                .uses
                .get(used.clause)
                .and_then(|clause| clause.units.get(used.index))
            else {
                continue;
            };
            candidates.push(UnusedUnit {
                section,
                used: used.clone(),
                span: entry.span,
            });
        }
    }
    let clauses: Vec<TokenSpan> = [&parsed.interface, &parsed.implementation]
        .into_iter()
        .flatten()
        .flat_map(|section| section.uses.iter().map(|clause| clause.span))
        .collect();
    let mut referenced: FxHashSet<UnitKey> = FxHashSet::default();
    for resolution in semantics.resolutions(unit)? {
        for (token, reference) in &resolution.references {
            if clauses.iter().any(|clause| clause.contains(*token)) {
                continue;
            }
            match reference.definition {
                Definition::Declaration(declaration) => {
                    referenced.insert(declaration.unit);
                }
                Definition::Unit(used) if reference.access != Access::Declaration => {
                    referenced.insert(used);
                }
                _ => {}
            }
        }
    }
    candidates.retain(|candidate| {
        let inactive = parsed.token(candidate.span.start).is_some_and(|token| {
            parsed.inactive_ranges.iter().any(|range| {
                range.file == token.file && range.start <= token.start && token.start < range.end
            })
        });
        !inactive
            && candidate.used.unit.is_some_and(|used| {
                !referenced.contains(&used)
                    && !referenced
                        .iter()
                        .any(|other| workspace.is_same_file(*other, used))
            })
    });
    if candidates.is_empty() {
        return Ok(candidates);
    }
    let hidden_words = unresolved_words(parsed);
    let mut result = Vec::new();
    for candidate in candidates {
        workspace.check_cancelled()?;
        let is_suppressed = parsed
            .token(candidate.span.start)
            .and_then(|token| text_of(parsed, token.file).get(..token.start as usize))
            .is_some_and(|before| before.ends_with("{%H-}"));
        let is_unsafe = match (candidate.used.unit, candidate.used.origin) {
            (_, Some(UnitOrigin::StandIn | UnitOrigin::ApproximateStandIn)) | (None, _) => true,
            // The units of a project are listed in its main file, needed there or not.
            (_, Some(UnitOrigin::ProjectUnit | UnitOrigin::SameDirectory))
                if parsed.kind != UnitKind::Unit =>
            {
                true
            }
            (Some(used), _) => {
                has_side_effects(semantics, used) || mentions(workspace, used, &hidden_words)
            }
        };
        if !is_suppressed && !is_unsafe {
            result.push(candidate);
        }
    }
    Ok(result)
}

/// The words in inactive code and assembler, which may refer to anything.
fn unresolved_words(parsed: &ParsedUnit) -> FxHashSet<Name> {
    let ranges = parsed.inactive_ranges.iter().copied().chain(
        parsed
            .tokens
            .iter()
            .filter(|token| token.kind == TokenKind::AsmText)
            .map(|token| token.range()),
    );
    let mut words = FxHashSet::default();
    for range in ranges {
        words.extend(
            parsed
                .text(range)
                .split(|character: char| character != '_' && !character.is_alphanumeric())
                .filter(|word| {
                    word.starts_with(|first: char| first == '_' || first.is_alphabetic())
                })
                .map(Name::new),
        );
    }
    words
}

fn mentions(workspace: &Workspace, unit: UnitKey, words: &FxHashSet<Name>) -> bool {
    if words.is_empty() {
        return false;
    }
    let unit_name = workspace.unit_name(unit);
    if unit_name
        .rsplit('.')
        .next()
        .is_some_and(|name| words.contains(&Name::new(name)))
    {
        return true;
    }
    let mut is_mentioned = false;
    workspace.visit_interface_symbols(unit, "", |symbol| {
        is_mentioned |= words.contains(&symbol.name);
    });
    is_mentioned
}

fn has_side_effects(semantics: &Semantics, unit: UnitKey) -> bool {
    struct HasSideEffects(bool);
    semantics
        .workspace()
        .memoize(unit, crate::workspace::Dependencies::OwnContent, || {
            let parsed = semantics.workspace().parsed(unit, ParseDepth::Full);
            let has_code = [parsed.initialization, parsed.finalization]
                .into_iter()
                .flatten()
                .filter_map(|statement| parsed.statements.get(statement))
                .any(|statement| {
                    !matches!(&statement.kind,
                        crate::syntax::ast::StatementKind::Compound(children)
                            if children.is_empty())
                });
            let has_hidden_names = parsed
                .interface
                .iter()
                .flat_map(|section| &section.declarations)
                .filter_map(|id| parsed.declarations.get(*id))
                .any(|declaration| match &declaration.kind {
                    DeclarationKind::Procedure(routine) => routine.kind == ProcedureKind::Operator,
                    DeclarationKind::Type(ty) => ty
                        .definition
                        .and_then(|definition| parsed.types.get(definition))
                        .is_some_and(|node| {
                            matches!(&node.kind, TypeKind::Structure(structure)
                                if structure.kind.is_helper())
                        }),
                    _ => false,
                });
            Ok(HasSideEffects(has_code || has_hidden_names))
        })
        .is_ok_and(|effects| effects.0)
}

/// Groups changes by file.
pub fn edits_by_file(edits: Vec<UsesEdit>) -> FxHashMap<FileIndex, Vec<UsesEdit>> {
    let mut files: FxHashMap<FileIndex, Vec<UsesEdit>> = FxHashMap::default();
    for edit in edits {
        files.entry(edit.file).or_default().push(edit);
    }
    files
}
