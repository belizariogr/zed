//! What the preprocessor asks while a unit is parsed, and which units an include file belongs to.

use std::{
    cell::{OnceCell, RefCell},
    cmp::Reverse,
    path::{Path, PathBuf},
    sync::Arc,
};

use rustc_hash::FxHashSet;

use crate::{
    project::{
        context::CompilationContext,
        files::{extension, normalize_path, starts_with, unit_name_of_file},
        fpc_sources::package_of,
        packages::common_components,
    },
    syntax::{
        IncludeResolver, Name, ParsedUnit,
        ast::{
            BinaryOperator, DeclarationId, DeclarationKind, ExpressionId, ExpressionKind,
            ParseDepth, UnaryOperator, UnitKind,
        },
        token::FileIndex,
    },
};

use super::{Cancellable, UnitKey, Workspace, dotted_name, files::file_key};

/// Constants defined by other constants, across units.
const MAXIMUM_CONSTANT_DEPTH: usize = 32;

/// Bounds the search for the includes of a unit without regard to conditionals.
const MAXIMUM_INCLUDES: usize = 1_000;

/// Files such as `defines.inc` belong to every unit of a project. Looking into some of them is
/// enough to understand the file.
const MAXIMUM_INCLUDING_UNITS: usize = 8;

/// How many units are parsed at most to find those which really include a file.
const MAXIMUM_CANDIDATES: usize = 32;

/// How far above an include file outside of all projects its unit is searched.
const PARENT_DIRECTORIES: usize = 3;

pub(super) struct ContextIncludes<'a> {
    workspace: &'a Workspace,
    context: &'a Arc<CompilationContext>,
    unit_file: &'a Path,
    text: Arc<str>,
    /// Longer include files are not kept in memory.
    kept_length: u64,
    used_units: OnceCell<Vec<UnitKey>>,
    consulted_units: RefCell<Vec<UnitKey>>,
}

impl<'a> ContextIncludes<'a> {
    pub fn new(
        workspace: &'a Workspace,
        context: &'a Arc<CompilationContext>,
        unit_file: &'a Path,
        text: Arc<str>,
        kept_length: u64,
    ) -> Self {
        Self {
            workspace,
            context,
            unit_file,
            text,
            kept_length,
            used_units: OnceCell::new(),
            consulted_units: RefCell::default(),
        }
    }

    /// The units whose declarations had an influence on the result.
    pub fn into_consulted_units(self) -> Vec<UnitKey> {
        self.consulted_units.into_inner()
    }

    fn interface_of(&self, unit: UnitKey) -> Arc<ParsedUnit> {
        let mut consulted = self.consulted_units.borrow_mut();
        if !consulted.contains(&unit) {
            consulted.push(unit);
        }
        drop(consulted);
        self.workspace.parsed_now(unit, ParseDepth::Interface)
    }

    /// The units to search for a declaration, in this order. The parser has not seen the clauses yet,
    /// so they come from the text. Those of the implementation count for the whole unit: both parse
    /// depths have to come to the same result.
    fn used_units(&self) -> &[UnitKey] {
        self.used_units.get_or_init(|| {
            let mut names: Vec<(String, Option<String>)> = ["System", "ObjPas"]
                .iter()
                .map(|name| ((*name).to_owned(), None))
                .collect();
            names.extend(used_unit_names(&self.text));
            names
                .into_iter()
                .rev()
                .filter_map(|(name, in_file)| {
                    let resolved =
                        self.context
                            .resolve_unit(self.unit_file, &name, in_file.as_deref())?;
                    let is_itself = file_key(&resolved.file) == file_key(self.unit_file);
                    (!is_itself).then(|| {
                        self.workspace
                            .units
                            .unit_key(&resolved.file, &resolved.context)
                    })
                })
                .collect()
        })
    }

    /// The declaration of a lowercase name which can start with the name of a unit.
    fn find(&self, name: &str) -> Option<(UnitKey, Arc<ParsedUnit>, DeclarationId)> {
        let (unit_name, name) = match name.rsplit_once('.') {
            Some((unit_name, name)) => (Some(unit_name), name),
            None => (None, name),
        };
        let name = Name::new(name);
        self.used_units()
            .iter()
            .filter(|unit| {
                unit_name.is_none_or(|unit_name| {
                    let path = self.workspace.unit_path(**unit);
                    path.file_stem()
                        .is_some_and(|stem| stem.to_string_lossy().eq_ignore_ascii_case(unit_name))
                })
            })
            .find_map(|unit| {
                let parsed = self.interface_of(*unit);
                let declaration = find_in_interface(&parsed, name)?;
                Some((*unit, parsed, declaration))
            })
    }
}

impl IncludeResolver for ContextIncludes<'_> {
    fn resolve_include(&self, including_file: &Path, name: &str) -> Option<(PathBuf, Arc<str>)> {
        let path = self
            .context
            .find_include(self.unit_file, including_file, name)?;
        let source = self
            .workspace
            .files
            .source_and_keep(&path, self.kept_length)?;
        Some((path, source.text.clone()))
    }

    fn resolve_resource(&self, _: &Path, name: &str) -> Option<PathBuf> {
        self.context.find_resource(self.unit_file, name)
    }

    fn is_declared(&self, name: &str) -> bool {
        self.find(name).is_some()
    }

    fn constant_value(&self, name: &str) -> Option<Arc<str>> {
        let (unit, parsed, declaration) = self.find(name)?;
        match self.constant_of(unit, &parsed, declaration, MAXIMUM_CONSTANT_DEPTH)? {
            Constant::Integer(value) => Some(value.to_string().into()),
            Constant::Literal(text) => Some(text),
        }
    }
}

fn find_in_interface(parsed: &ParsedUnit, name: Name) -> Option<DeclarationId> {
    let interface = parsed.interface.as_ref()?;
    interface.declarations.iter().copied().find(|id| {
        parsed
            .declarations
            .get(*id)
            .is_some_and(|declaration| declaration.name == name)
    })
}

enum Constant {
    Integer(i64),
    /// A string, a floating point number, `True` or `False`.
    Literal(Arc<str>),
}

fn integer(text: &str) -> Option<i64> {
    let text = text.replace('_', "");
    let (digits, radix) = match text.split_at_checked(1)? {
        ("$", digits) => (digits, 16),
        ("&", digits) => (digits, 8),
        ("%", digits) => (digits, 2),
        _ => (text.as_str(), 10),
    };
    u64::from_str_radix(digits, radix)
        .ok()
        .map(|value| value as i64)
}

/// The values of constants in other units, as in `{$IF LCL_FullVersion >= 2000000}`. Only what
/// version checks need: this runs while a unit is parsed, when the semantic engine is not available.
impl ContextIncludes<'_> {
    fn constant_of(
        &self,
        unit: UnitKey,
        parsed: &ParsedUnit,
        declaration: DeclarationId,
        depth: usize,
    ) -> Option<Constant> {
        let DeclarationKind::Constant(constant) = &parsed.declarations.get(declaration)?.kind
        else {
            return None;
        };
        self.constant_expression(unit, parsed, constant.value?, depth)
    }

    fn constant_expression(
        &self,
        unit: UnitKey,
        parsed: &ParsedUnit,
        expression: ExpressionId,
        depth: usize,
    ) -> Option<Constant> {
        let depth = depth.checked_sub(1)?;
        let node = parsed.expressions.get(expression)?;
        let evaluate_integer = |expression: ExpressionId| match self
            .constant_expression(unit, parsed, expression, depth)?
        {
            Constant::Integer(value) => Some(value),
            Constant::Literal(_) => None,
        };
        match &node.kind {
            ExpressionKind::Integer => {
                integer(parsed.token_text(node.span.start)).map(Constant::Integer)
            }
            ExpressionKind::Float | ExpressionKind::String => {
                Some(Constant::Literal(parsed.token_text(node.span.start).into()))
            }
            ExpressionKind::Parenthesized(inner) => {
                self.constant_expression(unit, parsed, *inner, depth)
            }
            ExpressionKind::Unary { operator, operand } => {
                let value = evaluate_integer(*operand)?;
                match operator {
                    UnaryOperator::Plus => Some(Constant::Integer(value)),
                    UnaryOperator::Minus => Some(Constant::Integer(value.wrapping_neg())),
                    UnaryOperator::Not => Some(Constant::Integer(!value)),
                    _ => None,
                }
            }
            ExpressionKind::Binary {
                operator,
                left,
                right,
            } => {
                let (left, right) = (evaluate_integer(*left)?, evaluate_integer(*right)?);
                let value = match operator {
                    BinaryOperator::Add => left.wrapping_add(right),
                    BinaryOperator::Subtract => left.wrapping_sub(right),
                    BinaryOperator::Multiply => left.wrapping_mul(right),
                    BinaryOperator::IntegerDivide => left.checked_div(right)?,
                    BinaryOperator::Modulo => left.checked_rem(right)?,
                    BinaryOperator::ShiftLeft => left.wrapping_shl(right as u32),
                    BinaryOperator::ShiftRight => ((left as u64).wrapping_shr(right as u32)) as i64,
                    BinaryOperator::And => left & right,
                    BinaryOperator::Or => left | right,
                    BinaryOperator::Xor => left ^ right,
                    _ => return None,
                };
                Some(Constant::Integer(value))
            }
            ExpressionKind::Name(name) => {
                if matches!(name.as_str(), "true" | "false") {
                    return Some(Constant::Literal(name.as_str().into()));
                }
                if let Some(declaration) = find_in_interface(parsed, *name) {
                    return self.constant_of(unit, parsed, declaration, depth);
                }
                let uses = parsed.interface.iter().flat_map(|section| &section.uses);
                let used: Vec<_> = uses.flat_map(|clause| &clause.units).collect();
                used.iter().rev().find_map(|used| {
                    let unit_name = dotted_name(parsed, &used.name.parts);
                    let used = self.workspace.resolve_unit(unit, &unit_name, None)?;
                    let parsed = self.interface_of(used);
                    let declaration = find_in_interface(&parsed, *name)?;
                    self.constant_of(used, &parsed, declaration, depth)
                })
            }
            _ => None,
        }
    }
}

/// The units in all `uses` clauses of a text, whatever conditionals they are in.
fn used_unit_names(text: &str) -> Vec<(String, Option<String>)> {
    let mut result = Vec::new();
    let mut words = Words { text, position: 0 };
    while let Some(word) = words.next() {
        if !word.eq_ignore_ascii_case("uses") {
            continue;
        }
        let mut name = String::new();
        let mut in_file = None;
        while let Some(word) = words.next() {
            match word {
                "," | ";" => {
                    if !name.is_empty() {
                        result.push((std::mem::take(&mut name), in_file.take()));
                    }
                    if word == ";" {
                        break;
                    }
                }
                _ if word.eq_ignore_ascii_case("in") => {}
                _ => match word.strip_prefix('\'') {
                    Some(file) => in_file = Some(file.trim_end_matches('\'').to_owned()),
                    None => name.push_str(word),
                },
            }
        }
    }
    result
}

/// Splits a text into identifiers, strings and single characters, without comments and blanks.
struct Words<'a> {
    text: &'a str,
    position: usize,
}

impl<'a> Iterator for Words<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        loop {
            let rest = self.text.get(self.position..)?;
            let first = rest.chars().next()?;
            let until = |end: &str, from: usize| {
                rest.get(from..)
                    .and_then(|rest| rest.find(end))
                    .map_or(rest.len(), |position| from + position + end.len())
            };
            let (length, is_word) = if first.is_whitespace() {
                (first.len_utf8(), false)
            } else if first == '{' {
                (until("}", 1), false)
            } else if rest.starts_with("(*") {
                (until("*)", 2), false)
            } else if rest.starts_with("//") {
                (until("\n", 2), false)
            } else if first == '\'' {
                let line = rest.lines().next().map_or(rest.len(), str::len);
                (until("'", 1).min(line.max(1)), true)
            } else if first.is_alphanumeric() || first == '_' {
                let length = rest
                    .find(|character: char| !character.is_alphanumeric() && character != '_')
                    .unwrap_or(rest.len());
                (length, true)
            } else {
                (first.len_utf8(), true)
            };
            self.position += length;
            if is_word {
                return rest.get(..length);
            }
        }
    }
}

/// The files a unit includes, whatever conditionals the directives are in.
struct TextualIncludes(Arc<[Arc<Path>]>);

impl Workspace {
    pub(super) fn textual_includes(&self, unit: UnitKey) -> Arc<[Arc<Path>]> {
        let stamp = (self.include_revision, self.resolution_revision);
        self.memoize_always(unit, stamp, false, || {
            TextualIncludes(self.find_textual_includes(unit))
        })
        .0
        .clone()
    }

    fn find_textual_includes(&self, unit: UnitKey) -> Arc<[Arc<Path>]> {
        let (Some(record), context) = (self.units.unit(unit), self.context(unit)) else {
            return Default::default();
        };
        let mut seen: FxHashSet<Arc<Path>> = FxHashSet::from_iter([record.path.clone()]);
        let mut result = Vec::new();
        let mut pending = vec![record.path.clone()];
        while let Some(file) = pending.pop() {
            for name in &self.files.facts(&file).includes {
                let Some(path) = find_include(&context, &record.path, &file, name) else {
                    continue;
                };
                let path: Arc<Path> = path.into();
                if result.len() < MAXIMUM_INCLUDES && seen.insert(path.clone()) {
                    result.push(path.clone());
                    pending.push(path);
                }
            }
        }
        result.into()
    }

    /// Whether a file can only be understood as a part of some unit.
    fn is_include_file(&self, path: &Path, root: UnitKey) -> bool {
        match extension(path).as_str() {
            "inc" => true,
            "lpr" | "dpr" | "dpk" => false,
            _ => self.parsed_now(root, ParseDepth::Interface).kind == UnitKind::Fragment,
        }
    }

    pub(super) fn units_with_file(&self, path: &Path) -> Vec<(UnitKey, FileIndex)> {
        let path = normalize_path(path);
        let root = self.root_unit(&path);
        if self.is_include_file(&path, root) {
            let key = file_key(&path);
            let mut candidates = self.units_including(&path).unwrap_or_default().to_vec();
            // Stable, so the others stay in order.
            candidates.sort_by_key(|unit| self.files.document(&self.unit_path(*unit)).is_none());
            let units: Vec<(UnitKey, FileIndex)> = candidates
                .iter()
                .take(MAXIMUM_CANDIDATES)
                .filter_map(|unit| {
                    let parsed = self.parsed_now(*unit, ParseDepth::Full);
                    let index = parsed
                        .files
                        .iter()
                        .position(|file| file_key(&file.path) == key)?;
                    Some((*unit, FileIndex(index as u16)))
                })
                .take(MAXIMUM_INCLUDING_UNITS)
                .collect();
            if !units.is_empty() {
                return units;
            }
        }
        vec![(root, FileIndex::ROOT)]
    }

    /// All units with an include directive for the file, also in inactive code or through other
    /// include files. The most likely ones come first.
    pub fn units_including(&self, path: &Path) -> Cancellable<Arc<[UnitKey]>> {
        self.settle();
        let path = normalize_path(path);
        let key = file_key(&path);
        let stamp = (self.include_revision, self.resolution_revision);
        if let Some((known, units)) = self.including_units.read().get(&*key)
            && *known == stamp
        {
            return Ok(units.clone());
        }
        let own_context = self.context_id(self.root_unit(&path));
        let candidates = self.include_candidates(&path)?;
        let is_including = self.parallel_map(&candidates, |unit| {
            Ok(self
                .textual_includes(*unit)
                .iter()
                .any(|include| file_key(include) == key))
        })?;
        let mut units: Vec<UnitKey> = candidates
            .into_iter()
            .zip(is_including)
            .filter_map(|(unit, is_including)| is_including.then_some(unit))
            .collect();
        units.sort_by_cached_key(|unit| {
            let unit_path = self.unit_path(*unit);
            (
                self.context_id(*unit) != own_context,
                Reverse(common_components(&unit_path, &path)),
                unit_path,
            )
        });
        let units: Arc<[UnitKey]> = units.into();
        self.including_units
            .write()
            .insert(Arc::from(&*key), (stamp, units.clone()));
        Ok(units)
    }

    fn include_candidates(&self, path: &Path) -> Cancellable<Vec<UnitKey>> {
        let context = self.context(self.root_unit(path));
        let settings = &context.settings;
        let directories = &context.installation().directories;
        let mut files: Vec<PathBuf> = Vec::new();
        let mut add_directory = |directory: &Path| {
            let listing = directories.listing(directory);
            files.extend(listing.unit_files().map(|file| directory.join(file)));
        };
        for directory in &settings.unit_directories {
            add_directory(directory);
        }
        for directory in path.ancestors().skip(1).take(PARENT_DIRECTORIES + 1) {
            add_directory(directory);
        }
        if let Some(package) = &settings.own_package {
            files.extend(package.units.values().map(|unit| unit.file.clone()));
        }
        files.extend(settings.listed_units.values().cloned());
        if let Some(sources) = &settings.free_pascal
            && let Some(relative) = sources.files.relative(path)
        {
            let package = package_of(&relative);
            files.extend(
                sources
                    .available_units()
                    .map(|(_, file)| file)
                    .filter(|file| {
                        sources
                            .files
                            .relative(file)
                            .is_some_and(|file| package_of(&file) == package)
                    }),
            );
        }
        let mut units = Vec::new();
        let is_in_workspace = self.model.roots.iter().any(|root| starts_with(path, root));
        if is_in_workspace {
            units.extend(self.workspace_units()?.iter().copied());
        }
        units.extend(self.parallel_map(&files, |file| Ok(self.root_unit(file)))?);
        let mut seen = FxHashSet::default();
        units.retain(|unit| seen.insert(*unit));
        Ok(units)
    }
}

/// Finds an include file like the preprocessor does, which tries some extensions.
fn find_include(
    context: &CompilationContext,
    unit_file: &Path,
    including_file: &Path,
    name: &str,
) -> Option<PathBuf> {
    let name = match name.strip_prefix('*') {
        Some(rest) => format!("{}{rest}", including_file.file_stem()?.to_string_lossy()),
        None => name.to_owned(),
    };
    context
        .find_include(unit_file, including_file, &name)
        .or_else(|| {
            let has_extension = name.ends_with(".inc") || unit_name_of_file(&name).is_some();
            (!has_extension).then_some(())?;
            ["inc", "pp", "pas"].iter().find_map(|extension| {
                context.find_include(unit_file, including_file, &format!("{name}.{extension}"))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_clauses_are_found_in_text() {
        let text = "unit a; // uses x;
            interface { uses y; }
            uses SysUtils, {$IFDEF X} LCLVersion, {$ENDIF} System.Classes, b in '..\\b.pas';
            const Text = 'uses z;';
            implementation uses c";
        let names: Vec<_> = used_unit_names(text)
            .into_iter()
            .map(|(name, file)| format!("{name}:{}", file.unwrap_or_default()))
            .collect();
        assert_eq!(
            names,
            ["SysUtils:", "LCLVersion:", "System.Classes:", "b:..\\b.pas"]
        );
        assert!(used_unit_names("uses 'x\n;uses ('").is_empty());
    }

    #[test]
    fn integers_of_all_notations() {
        for (text, value) in [
            ("12", 12),
            ("$FF", 255),
            ("%101", 5),
            ("&17", 15),
            ("1_000", 1000),
        ] {
            assert_eq!(integer(text), Some(value), "{text}");
        }
        assert_eq!(integer(""), None);
        assert_eq!(integer("$"), None);
    }
}
