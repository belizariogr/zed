//! Completion of identifiers, units, keywords and directives.
//!
//! [`context`] tells what can be written at the position. [`Completer`] collects the names which match
//! what has been typed there, from the nearest scope to units which are not used yet, orders them and
//! turns the best ones into items. The order is given by `sortText`: a name with the expected type
//! comes before others, otherwise the nearest one is first.

mod candidates;
mod context;
mod directives;
mod items;
mod keywords;
mod routines;
#[cfg(test)]
mod tests;

use lsp_types::{CompletionItem, CompletionList, CompletionParams};

use super::{
    FeatureResult,
    cursor::Cursor,
    uses::{self, UsesSection},
};
use crate::{
    semantics::{
        BuiltinKind, DeclarationRef, Environment, Position, PrimitiveClass, Receiver, Scope,
        Semantics, Symbol, SymbolKind, SymbolOrigin, Type, all_builtins,
    },
    syntax::{
        Name,
        ast::{
            DeclarationKind, ProcedureKind, StatementKind, StructureKind, TypeKind, VariableKind,
        },
        names,
        token::{Keyword, TokenIndex, TokenKind},
    },
    workspace::{Cancellable, UnitSymbolKind, Workspace},
};
use candidates::{Candidate, Candidates, Quality, Query, Source, rank};
use context::{Context, ContextKind, Place, TypeUse};
use keywords::KeywordCase;

/// Characters after which the editor asks for completions, besides those of identifiers.
pub const TRIGGER_CHARACTERS: &[&str] = &[".", "$"];

/// The editor asks again while the user types when there are more.
const MAX_ITEMS: usize = 250;
/// How many of the matches are compared with the expected type.
const MAX_COMPARED: usize = 600;
const MAX_IMPORTS: usize = 40;
/// Symbols of units which are not used only appear for a word of this length.
const MIN_IMPORT_PREFIX: usize = 3;

/// What the editor can do with an item.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompletionSupport {
    pub snippets: bool,
}

pub fn completion(
    workspace: &Workspace,
    parameters: &CompletionParams,
    support: CompletionSupport,
) -> FeatureResult<CompletionList> {
    let Some(cursor) = Cursor::new(workspace, &parameters.text_document_position)? else {
        return Ok(CompletionList::default());
    };
    let trigger = parameters
        .context
        .as_ref()
        .and_then(|context| context.trigger_character.as_deref());
    let context = Context::new(&cursor.view, cursor.offset);
    let is_wanted = match trigger {
        Some(".") => {
            matches!(
                context.kind,
                ContextKind::Member { .. }
                    | ContextKind::MethodOfClass(_)
                    | ContextKind::UsedUnit(_)
            )
        }
        Some("$") => matches!(context.kind, ContextKind::Directive(_)),
        _ => true,
    };
    if !is_wanted {
        return Ok(CompletionList::default());
    }
    let mut completer = Completer::new(&cursor, context, support)?;
    completer.collect()?;
    completer.finish()
}

/// Adds what is too expensive to compute for every item: documentation and edits of the `uses`
/// clause. The document may have changed since the item was made.
pub fn resolve_completion(
    workspace: &Workspace,
    item: CompletionItem,
) -> FeatureResult<CompletionItem> {
    items::resolve(workspace, item)
}

/// Which names can stand at a position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wanted {
    Any,
    Type(TypeUse),
}

struct Completer<'c, 'w> {
    cursor: &'c Cursor<'w>,
    semantics: &'c Semantics<'w>,
    context: Context<'c>,
    support: CompletionSupport,
    /// `None` where names have no meaning.
    position: Option<Position>,
    expected: Vec<Type>,
    query: Query,
    candidates: Candidates,
    keyword_case: KeywordCase,
    is_incomplete: bool,
}

impl<'c, 'w> Completer<'c, 'w> {
    fn new(
        cursor: &'c Cursor<'w>,
        context: Context<'c>,
        support: CompletionSupport,
    ) -> FeatureResult<Self> {
        let needs_scope = !matches!(
            context.kind,
            ContextKind::Nothing
                | ContextKind::Directive(_)
                | ContextKind::SourceName
                | ContextKind::UsedUnit(_)
                | ContextKind::UsedFile
                | ContextKind::Words(_)
                | ContextKind::StrictVisibility
                | ContextKind::ParameterStart
                | ContextKind::PropertySpecifier(_)
                | ContextKind::Label
        );
        let position = if needs_scope {
            Some(cursor.semantics.position(cursor.unit(), context.next)?)
        } else {
            None
        };
        let query = Query::new(context.prefix());
        let mut completer = Self {
            keyword_case: KeywordCase::of(&context),
            cursor,
            semantics: &cursor.semantics,
            context,
            support,
            position,
            expected: Vec::new(),
            query,
            candidates: Candidates::default(),
            is_incomplete: false,
        };
        completer.expected = completer.expected_types()?;
        Ok(completer)
    }

    fn scope(&self) -> Option<&Scope> {
        self.position.as_ref().map(|position| &position.scope)
    }

    // -----------------------------------------------------------------------------------------
    // Expected types
    // -----------------------------------------------------------------------------------------

    fn expected_types(&self) -> Cancellable<Vec<Type>> {
        let Some(position) = &self.position else {
            return Ok(Vec::new());
        };
        match self.context.kind {
            ContextKind::CaseLabel(statement) => {
                let selector = match self
                    .context
                    .tree
                    .statements
                    .get(statement)
                    .map(|statement| &statement.kind)
                {
                    Some(StatementKind::Case { selector, .. }) => *selector,
                    _ => return Ok(Vec::new()),
                };
                let token = self
                    .context
                    .tree
                    .expressions
                    .get(selector)
                    .map_or(self.context.next, |selector| selector.span.start);
                let resolution = self.semantics.resolution_at(self.cursor.unit(), token)?;
                Ok(resolution
                    .and_then(|resolution| {
                        resolution
                            .expression(selector)
                            .map(|selector| selector.ty.clone())
                    })
                    .into_iter()
                    .collect())
            }
            ContextKind::Expression
            | ContextKind::FieldOrValue
            | ContextKind::Address
            | ContextKind::Member { is_type: false } => {
                if !position.expected_types.is_empty() {
                    return Ok(position.expected_types.clone());
                }
                Ok(if self.is_condition() {
                    vec![Type::Primitive(crate::semantics::Primitive::Boolean)]
                } else {
                    Vec::new()
                })
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Whether the position is directly behind `if`, `while`, `not`, ...
    fn is_condition(&self) -> bool {
        self.context.kind == ContextKind::Expression
            && self.context.previous.is_some_and(|previous| {
                matches!(
                    self.context.kind_of(previous),
                    TokenKind::Keyword(
                        Keyword::If
                            | Keyword::While
                            | Keyword::Until
                            | Keyword::Not
                            | Keyword::And
                            | Keyword::Or
                    )
                )
            })
    }

    /// How much an expected type moves a name in front of others.
    fn fit(&self, ty: &Type) -> i32 {
        if ty.is_unknown() || matches!(ty, Type::Nothing | Type::Untyped) {
            return 0;
        }
        let mut best = 0;
        for expected in &self.expected {
            if matches!(expected, Type::Untyped | Type::Unknown) {
                continue;
            }
            let is_exact = self.semantics.is_same_type(ty, expected)
                || self.semantics.is_same_type(
                    &self.semantics.base_type(ty),
                    &self.semantics.base_type(expected),
                )
                || is_same_text(ty, expected)
                || self.semantics.is_class_like(expected)
                    && self.semantics.inheritance_distance(ty, expected).is_some();
            if is_exact {
                return rank::EXPECTED;
            }
            if self.semantics.is_assignable(ty, expected) {
                best = rank::ASSIGNABLE;
            }
        }
        best
    }

    /// Like [`Self::fit`] for a routine that can be called or be a value itself.
    fn fit_routine(&self, routine: DeclarationRef, environment: &Environment) -> i32 {
        let signature = self.semantics.signature(routine).substitute(environment);
        for expected in &self.expected {
            let Type::Procedure(wanted) = self.semantics.resolve_alias(expected) else {
                continue;
            };
            let is_same = wanted.parameters.len() == signature.parameters.len()
                && wanted.result.is_some() == signature.result.is_some()
                && !signature.is_constructor
                && (wanted.is_reference || wanted.is_method == signature.is_method)
                && wanted
                    .parameters
                    .iter()
                    .zip(&signature.parameters)
                    .all(|(left, right)| {
                        left.modifier == right.modifier
                            && self.semantics.is_same_type(&left.ty, &right.ty)
                    });
            if is_same {
                return rank::EXPECTED;
            }
        }
        match &signature.result {
            Some(result) => self.fit(result),
            // A procedure has no value.
            None if self.context.kind == ContextKind::Statement => 0,
            None => rank::UNLIKELY,
        }
    }

    fn expects_routine(&self) -> bool {
        self.expected
            .iter()
            .any(|expected| matches!(self.semantics.resolve_alias(expected), Type::Procedure(_)))
    }

    // -----------------------------------------------------------------------------------------
    // Collecting
    // -----------------------------------------------------------------------------------------

    fn collect(&mut self) -> FeatureResult<()> {
        match self.context.kind {
            ContextKind::Nothing => return Ok(()),
            ContextKind::Directive(start) => self.collect_directives(start)?,
            ContextKind::SourceName => self.add_source_name(),
            ContextKind::UsedUnit(first_part) => self.collect_units(first_part)?,
            ContextKind::Member { is_type } => self.collect_members(is_type)?,
            ContextKind::Statement | ContextKind::Address => {
                self.collect_names(Wanted::Any)?;
            }
            ContextKind::Expression => {
                self.collect_expected_values()?;
                self.collect_new_handler()?;
                self.collect_names(Wanted::Any)?;
            }
            ContextKind::FieldOrValue => {
                self.collect_constant_fields()?;
                self.collect_names(Wanted::Any)?;
            }
            ContextKind::CaseLabel(statement) => {
                self.collect_case_labels(statement)?;
                self.collect_names(Wanted::Any)?;
            }
            ContextKind::Operator { is_new_line: true }
                if matches!(self.context.place, Place::Statements(_)) =>
            {
                self.collect_names(Wanted::Any)?;
            }
            ContextKind::Type(usage) => self.collect_names(Wanted::Type(usage))?,
            ContextKind::Inherited => self.collect_inherited()?,
            ContextKind::Label => self.collect_labels(),
            ContextKind::MemberStart => self.collect_overridable(None)?,
            ContextKind::RoutineName(keyword) => match self.context.place {
                Place::Structure(_) => self.collect_overridable(Some(keyword))?,
                Place::Header(_) if self.is_in_class() => {
                    self.collect_overridable(Some(keyword))?;
                }
                _ => self.collect_missing_bodies(keyword)?,
            },
            ContextKind::MethodOfClass(keyword) => self.collect_missing_bodies(keyword)?,
            ContextKind::PropertyName => self.collect_inherited_properties()?,
            ContextKind::Accessor(property, accessor) => {
                self.collect_accessors(property, accessor)?;
            }
            ContextKind::ResolutionTarget => self.collect_own_methods()?,
            ContextKind::RoutineDirective(_) if self.is_in_class() => {
                self.collect_overridable(None)?;
            }
            _ => {}
        }
        for word in self.context.keywords() {
            self.add_keyword(word);
        }
        Ok(())
    }

    /// Whether the position is directly in a class, also in the header of one of its methods.
    fn is_in_class(&self) -> bool {
        self.position
            .as_ref()
            .is_some_and(|position| position.scope.enclosing_types().next().is_some())
            && matches!(self.context.place, Place::Structure(_) | Place::Header(_))
            && !self.is_in_implementation_body()
    }

    fn is_in_implementation_body(&self) -> bool {
        let Place::Header(routine) = self.context.place else {
            return false;
        };
        self.context
            .tree
            .declarations
            .get(routine)
            .is_some_and(|routine| match &routine.kind {
                DeclarationKind::Procedure(procedure) => {
                    !procedure.qualifier.is_empty() || routine.parent.is_none()
                }
                _ => false,
            })
    }

    fn quality(&self, name: &str, spelling: &str) -> Option<Quality> {
        self.query.quality(name, spelling)
    }

    fn add(&mut self, candidate: Candidate) {
        self.candidates.add(candidate);
    }

    fn add_keyword(&mut self, word: &'static str) {
        let Some(quality) = self.quality(word, word) else {
            return;
        };
        if quality > Quality::Prefix {
            return;
        }
        let label = self.keyword_case.apply(word);
        let is_directive = matches!(self.context.kind, ContextKind::RoutineDirective(_))
            && !is_declaration_word(word);
        self.add(Candidate {
            name: Name::new(word),
            insertion: (is_directive && !self.is_followed_by(";") && !has_argument(word))
                .then(|| format!("{label};")),
            label: Some(label),
            quality,
            rank: if is_directive {
                rank::KEYWORD - 1
            } else {
                rank::KEYWORD
            },
            overloads: 0,
            source: Source::Keyword,
        });
    }

    fn is_followed_by(&self, text: &str) -> bool {
        self.context
            .text
            .get(self.context.word.end as usize..)
            .is_some_and(|rest| rest.trim_start_matches([' ', '\t']).starts_with(text))
    }

    fn add_declaration(
        &mut self,
        declaration: DeclarationRef,
        environment: &Environment,
        rank: i32,
    ) {
        let Some(found) = self.semantics.declaration(declaration) else {
            return;
        };
        let name = found.name;
        let is_routine = matches!(found.kind, DeclarationKind::Procedure(_));
        let spelling = self
            .semantics
            .tree_of(declaration)
            .token_text(found.name_token)
            .trim_start_matches('&');
        let Some(quality) = self.quality(name.as_str(), spelling) else {
            return;
        };
        let added = self.candidates.add(Candidate {
            name,
            label: None,
            insertion: None,
            quality,
            rank,
            overloads: 0,
            source: Source::Declaration(declaration, environment.clone()),
        });
        if let Some((candidate, false)) = added
            && is_routine
            && let Source::Declaration(known, _) = candidate.source
            && known != declaration
            && self.semantics.routine(known).is_some()
            && (known.unit == declaration.unit
                || self
                    .semantics
                    .routine(declaration)
                    .is_some_and(|routine| routine.has_directive("overload")))
        {
            candidate.overloads += 1;
        }
    }

    // -----------------------------------------------------------------------------------------
    // Names in scope
    // -----------------------------------------------------------------------------------------

    fn collect_names(&mut self, wanted: Wanted) -> FeatureResult<()> {
        let Some(scope) = self.scope().cloned() else {
            return Ok(());
        };
        let is_type_wanted = matches!(wanted, Wanted::Type(_));
        if is_type_wanted {
            self.add_common_types(wanted);
        }
        for symbol in self.semantics.near_symbols(&scope)? {
            self.add_symbol(&symbol, wanted);
        }
        self.add_far_symbols(&scope, wanted)?;
        self.add_used_unit_names(&scope);
        if !is_type_wanted
            || matches!(
                wanted,
                Wanted::Type(
                    TypeUse::Any | TypeUse::Definition | TypeUse::Extended | TypeUse::Index
                )
            )
        {
            self.add_builtins(wanted);
        }
        self.add_imports(&scope, wanted)?;
        Ok(())
    }

    /// The simple types come before those of units, since they are needed most often.
    fn add_common_types(&mut self, wanted: Wanted) {
        if !matches!(
            wanted,
            Wanted::Type(TypeUse::Any | TypeUse::Definition | TypeUse::Extended)
        ) {
            return;
        }
        const COMMON: &[&str] = &[
            "Integer", "Boolean", "Double", "Byte", "Char", "Cardinal", "Int64", "Word", "Pointer",
            "Single", "Currency", "Extended", "LongInt", "Variant", "SmallInt", "ShortInt",
        ];
        for builtin in all_builtins().filter(|builtin| COMMON.contains(&builtin.name)) {
            self.add_builtin(builtin, rank::COMMON_TYPE);
        }
    }

    fn add_builtin(&mut self, builtin: &'static crate::semantics::Builtin, rank: i32) {
        let name = Name::new(builtin.name);
        if let Some(quality) = self.quality(name.as_str(), builtin.name) {
            self.add(Candidate {
                name,
                label: None,
                insertion: None,
                quality,
                rank,
                overloads: 0,
                source: Source::Builtin(builtin),
            });
        }
    }

    fn add_builtins(&mut self, wanted: Wanted) {
        for builtin in all_builtins() {
            let is_wanted = match wanted {
                Wanted::Any => true,
                Wanted::Type(TypeUse::Index) => !builtin.is_routine(),
                Wanted::Type(_) => builtin.is_type(),
            };
            if !is_wanted {
                continue;
            }
            let penalty = match (&builtin.kind, self.context.kind) {
                (BuiltinKind::Routine { .. }, _) => 0,
                (BuiltinKind::Constant { .. }, ContextKind::Statement) => rank::UNLIKELY,
                (BuiltinKind::Constant { .. }, _) => -rank::STEP,
                (_, _) if wanted == Wanted::Any => rank::UNLIKELY,
                _ => 0,
            };
            self.add_builtin(builtin, rank::SYSTEM + penalty);
        }
    }

    fn add_symbol(&mut self, symbol: &Symbol, wanted: Wanted) {
        let base = match symbol.origin {
            SymbolOrigin::Local => rank::LOCAL,
            SymbolOrigin::With => rank::WITH,
            SymbolOrigin::Member => rank::MEMBER,
            SymbolOrigin::OwnUnit => rank::OWN_UNIT,
            SymbolOrigin::UsedUnit => rank::USED_UNIT,
            SymbolOrigin::Unit => rank::UNIT_NAME,
            SymbolOrigin::System => rank::SYSTEM,
        };
        let rank = base + (symbol.distance as i32).min(rank::STEP - 1);
        match symbol.kind {
            SymbolKind::Declaration(declaration) => {
                let Some(found) = self.semantics.declaration(declaration) else {
                    return;
                };
                if !accepts_kind(&found.kind, wanted) || self.is_hidden_member(declaration) {
                    return;
                }
                let penalty = self.kind_penalty(&found.kind, wanted);
                self.add_declaration(declaration, &symbol.environment, rank + penalty);
            }
            SymbolKind::Result(routine) if wanted == Wanted::Any => {
                self.add_word(names::RESULT, "Result", rank, Source::Result(routine));
            }
            SymbolKind::SelfInstance if wanted == Wanted::Any => {
                self.add_word(names::SELF, "Self", rank, Source::SelfInstance);
            }
            _ => {}
        }
    }

    fn add_word(&mut self, name: Name, label: &str, rank: i32, source: Source) {
        if let Some(quality) = self.quality(name.as_str(), label) {
            self.add(Candidate {
                name,
                label: Some(label.to_owned()),
                insertion: None,
                quality,
                rank,
                overloads: 0,
                source,
            });
        }
    }

    /// Names which do nothing at the beginning of a statement come later there.
    fn kind_penalty(&self, kind: &DeclarationKind, wanted: Wanted) -> i32 {
        if wanted != Wanted::Any {
            return 0;
        }
        let is_statement = matches!(
            self.context.kind,
            ContextKind::Statement | ContextKind::Operator { .. }
        );
        match kind {
            DeclarationKind::Constant(_) | DeclarationKind::EnumerationValue { .. }
                if is_statement =>
            {
                rank::UNLIKELY
            }
            DeclarationKind::Type(_) | DeclarationKind::TypeParameter(_) => rank::STEP + 20,
            DeclarationKind::Label => rank::UNLIKELY,
            _ => 0,
        }
    }

    /// `class constructor` and `class destructor` are only called by the compiler.
    fn is_hidden_member(&self, declaration: DeclarationRef) -> bool {
        self.semantics.routine(declaration).is_some_and(|routine| {
            routine.kind == ProcedureKind::Operator
                || routine.is_class_member
                    && matches!(
                        routine.kind,
                        ProcedureKind::Constructor | ProcedureKind::Destructor
                    )
        })
    }

    fn add_far_symbols(&mut self, scope: &Scope, wanted: Wanted) -> FeatureResult<()> {
        let is_exception = wanted == Wanted::Type(TypeUse::Exception);
        if self.query.text.is_empty() && !is_exception {
            self.is_incomplete = true;
            return Ok(());
        }
        if self.query.text.chars().count() < MIN_IMPORT_PREFIX {
            self.is_incomplete = true;
        }
        // Loose matches among thousands of names are noise while only one or two letters are known.
        let worst = match self.query.text.len() {
            0 | 1 => Quality::Prefix,
            2 => Quality::Initials,
            _ => Quality::Substring,
        };
        let workspace = self.cursor.workspace;
        let mut found = Vec::new();
        for (distance, (unit, origin)) in
            self.semantics.searched_units(scope).into_iter().enumerate()
        {
            workspace.check_cancelled()?;
            let base = match origin {
                SymbolOrigin::System => rank::SYSTEM,
                _ => rank::USED_UNIT + (distance as i32).min(rank::STEP - 1),
            };
            workspace.visit_interface_symbols(unit, &self.query.text, |symbol| {
                let kind_penalty = match (symbol.kind, wanted) {
                    (UnitSymbolKind::Type, Wanted::Type(_)) => 0,
                    (UnitSymbolKind::Constant, Wanted::Type(TypeUse::Index)) => 0,
                    (_, Wanted::Type(_)) => return,
                    (UnitSymbolKind::Type, Wanted::Any) => rank::STEP + 20,
                    (UnitSymbolKind::Constant | UnitSymbolKind::EnumerationValue, Wanted::Any)
                        if self.context.kind == ContextKind::Statement =>
                    {
                        rank::UNLIKELY
                    }
                    _ => 0,
                };
                let name = symbol.name.as_str();
                if is_exception && self.query.text.is_empty() && !name.starts_with('e') {
                    return;
                }
                if let Some(quality) = self.query.quality(name, symbol.spelling)
                    && quality <= worst
                {
                    found.push(Candidate {
                        name: symbol.name,
                        label: None,
                        insertion: None,
                        quality,
                        rank: base + kind_penalty,
                        overloads: 0,
                        source: Source::Declaration(
                            DeclarationRef::new(unit, symbol.declaration),
                            Environment::EMPTY,
                        ),
                    });
                }
            });
        }
        for candidate in found {
            let Source::Declaration(declaration, _) = candidate.source else {
                continue;
            };
            if let Some((known, false)) = self.candidates.add(candidate)
                && let Source::Declaration(first, _) = known.source
                && first.unit == declaration.unit
                && first != declaration
            {
                known.overloads += 1;
            }
        }
        Ok(())
    }

    fn add_used_unit_names(&mut self, scope: &Scope) {
        let uses = self
            .cursor
            .workspace
            .used_units(scope.unit(), crate::syntax::ast::ParseDepth::Full);
        let in_implementation = uses::section_at(self.context.tree, self.context.next)
            == UsesSection::Implementation
            || self.context.tree.interface.is_none();
        let own_name = self.cursor.workspace.unit_name(scope.unit()).to_string();
        let mut units = vec![(own_name, Some(scope.unit()))];
        units.extend(
            uses.interface
                .iter()
                .chain(uses.implementation.iter().filter(|_| in_implementation))
                .map(|used| (used.name.to_string(), used.unit)),
        );
        for (name, unit) in units {
            if let Some(quality) = self.quality(&name.to_lowercase(), &name) {
                self.add(Candidate {
                    name: Name::new(&name),
                    label: Some(name),
                    insertion: None,
                    quality,
                    rank: rank::UNIT_NAME,
                    overloads: 0,
                    source: Source::Unit(unit),
                });
            }
        }
    }

    /// Symbols of units which are not used yet.
    fn add_imports(&mut self, scope: &Scope, wanted: Wanted) -> FeatureResult<()> {
        let workspace = self.cursor.workspace;
        if self.query.text.chars().count() < MIN_IMPORT_PREFIX
            || !workspace.is_symbol_index_ready(scope.unit())
        {
            return Ok(());
        }
        let searched: rustc_hash::FxHashSet<_> = self
            .semantics
            .searched_units(scope)
            .into_iter()
            .map(|(unit, _)| unit)
            .chain([scope.unit()])
            .collect();
        let mut found = workspace.visible_symbols_with_prefix(scope.unit(), &self.query.text)?;
        found.retain(|symbol| {
            let is_wanted = match wanted {
                Wanted::Any => true,
                Wanted::Type(TypeUse::Index) => matches!(
                    symbol.symbol.kind,
                    UnitSymbolKind::Type | UnitSymbolKind::Constant
                ),
                Wanted::Type(_) => symbol.symbol.kind == UnitSymbolKind::Type,
            };
            is_wanted
                && symbol.origin.is_found_by_compiler()
                && !searched.contains(&symbol.symbol.unit)
                && self.candidates.known(symbol.symbol.name).is_none()
        });
        // The shortest names are the closest to what has been typed.
        let order = |symbol: &crate::workspace::VisibleSymbol| {
            (
                symbol.symbol.spelling.len(),
                import_rank(symbol.origin),
                symbol.symbol.name.as_str(),
                symbol.unit_name.clone(),
                symbol.symbol.declaration,
            )
        };
        found.sort_by_cached_key(order);
        found.dedup_by(|right, left| {
            right.symbol.name == left.symbol.name && right.symbol.unit == left.symbol.unit
        });
        if found.len() > MAX_IMPORTS {
            self.is_incomplete = true;
            found.truncate(MAX_IMPORTS);
        }
        for (index, symbol) in found.into_iter().enumerate() {
            let quality = if symbol.symbol.name.as_str().len() == self.query.text.len() {
                Quality::Exact
            } else {
                Quality::Prefix
            };
            // Several units can declare the same name, and all of them are offered.
            self.candidates.list.push(Candidate {
                name: symbol.symbol.name,
                label: Some(symbol.symbol.spelling.to_string()),
                insertion: None,
                quality,
                rank: rank::IMPORT + index as i32,
                overloads: 0,
                source: Source::Import(Box::new(symbol)),
            });
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Members
    // -----------------------------------------------------------------------------------------

    fn collect_members(&mut self, is_type: bool) -> FeatureResult<()> {
        let Some(position) = self.position.clone() else {
            return Ok(());
        };
        let wanted = if is_type {
            Wanted::Type(TypeUse::Any)
        } else {
            Wanted::Any
        };
        match position.receiver {
            Some(Receiver::Unit(Some(unit))) => {
                for declaration in self.semantics.unit_members(unit)? {
                    if let Some(found) = self.semantics.declaration(declaration)
                        && accepts_kind(&found.kind, wanted)
                        && !self.is_hidden_member(declaration)
                    {
                        self.add_declaration(declaration, &Environment::EMPTY, 0);
                    }
                }
            }
            Some(Receiver::Namespace(parts)) => self.add_namespace(&parts),
            Some(Receiver::Value(ty)) => {
                let is_class = matches!(self.semantics.resolve_alias(&ty), Type::ClassReference(_));
                self.add_members(&ty, &position.scope, is_class, wanted)?;
            }
            Some(Receiver::Type(ty)) => {
                self.add_members(&ty, &position.scope, true, wanted)?;
            }
            Some(Receiver::Unit(None)) | None => {}
        }
        Ok(())
    }

    /// The next parts of the names of used units which begin with some parts.
    fn add_namespace(&mut self, parts: &[Name]) {
        let uses = self
            .cursor
            .workspace
            .used_units(self.cursor.unit(), crate::syntax::ast::ParseDepth::Full);
        for used in uses.interface.iter().chain(&uses.implementation) {
            let mut names = used.name.split('.');
            let is_inside = parts
                .iter()
                .all(|part| names.next().is_some_and(|name| Name::new(name) == *part));
            let Some(next) = names.next().filter(|_| is_inside) else {
                continue;
            };
            let unit = if names.next().is_none() {
                used.unit
            } else {
                None
            };
            if let Some(quality) = self.quality(&next.to_lowercase(), next) {
                self.add(Candidate {
                    name: Name::new(next),
                    label: Some(next.to_owned()),
                    insertion: None,
                    quality,
                    rank: 0,
                    overloads: 0,
                    source: Source::Unit(unit),
                });
            }
        }
    }

    fn add_members(
        &mut self,
        ty: &Type,
        scope: &Scope,
        is_class: bool,
        wanted: Wanted,
    ) -> FeatureResult<()> {
        let all = !is_class || self.can_name_instance_members(ty, scope);
        for member in self.semantics.members_of(ty, scope)? {
            let Some(found) = self.semantics.declaration(member.declaration) else {
                continue;
            };
            if !accepts_kind(&found.kind, wanted) || self.is_hidden_member(member.declaration) {
                continue;
            }
            let is_static = is_static_member(&found.kind);
            if !is_static && !all {
                continue;
            }
            let penalty = match &found.kind {
                DeclarationKind::Procedure(routine) => match routine.kind {
                    ProcedureKind::Constructor if is_class => -rank::STEP,
                    ProcedureKind::Constructor | ProcedureKind::Destructor => rank::UNLIKELY,
                    _ => 0,
                },
                DeclarationKind::Type(_) if !is_class => rank::UNLIKELY,
                _ => 0,
            };
            let rank = (member.distance as i32 * 4).min(3 * rank::STEP) + penalty;
            self.add_declaration(member.declaration, &member.environment, rank);
        }
        Ok(())
    }

    /// `@TFoo.Bar`, and `TParent.Init` in a method of a descendant of an old style object.
    fn can_name_instance_members(&self, ty: &Type, scope: &Scope) -> bool {
        let mut token = self.context.previous;
        while let Some(index) = token {
            match self.context.kind_of(index) {
                TokenKind::Dot | TokenKind::Identifier => {}
                TokenKind::At => return true,
                _ => break,
            }
            token = index.0.checked_sub(1).map(TokenIndex);
        }
        self.semantics.structure_kind(ty) == Some(StructureKind::Object)
            && scope
                .enclosing_types()
                .any(|inner| self.semantics.inheritance_distance(inner, ty).is_some())
    }

    // -----------------------------------------------------------------------------------------
    // Values of the expected type
    // -----------------------------------------------------------------------------------------

    /// The values of an expected enumeration, also when it is declared in a unit that is not used.
    fn collect_expected_values(&mut self) -> FeatureResult<()> {
        let Some(scope) = self.scope().cloned() else {
            return Ok(());
        };
        for expected in self.expected.clone() {
            let (ty, is_set) = match self.semantics.base_type(&expected) {
                Type::Set(element) => ((*element).clone(), true),
                _ => (expected, false),
            };
            let is_in_set = self.context.previous.is_some_and(|previous| {
                matches!(
                    self.context.kind_of(previous),
                    TokenKind::LeftBracket | TokenKind::Comma
                )
            });
            // `[]` is needed at the start of a value, but not behind an operator like `in`.
            let needs_brackets = is_set
                && !is_in_set
                && self.context.previous.is_some_and(|previous| {
                    !matches!(self.context.kind_of(previous), TokenKind::DotDot)
                });
            self.add_enumeration_values(&ty, &scope, needs_brackets, &[])?;
        }
        Ok(())
    }

    /// Adds the values of an enumeration as they have to be written at the position.
    fn add_enumeration_values(
        &mut self,
        ty: &Type,
        scope: &Scope,
        needs_brackets: bool,
        excluded: &[Name],
    ) -> FeatureResult<()> {
        let base = self.semantics.base_type(ty);
        if !self.semantics.is_enumeration(&base) {
            return Ok(());
        }
        let declaration = base.declaration();
        let qualifier = declaration.and_then(|declaration| self.value_qualifier(declaration));
        let is_available = declaration.is_none_or(|declaration| {
            declaration.unit == scope.unit()
                || self
                    .semantics
                    .searched_units(scope)
                    .iter()
                    .any(|(unit, _)| *unit == declaration.unit)
        });
        for (index, member) in self
            .semantics
            .members_of(&base, scope)?
            .into_iter()
            .enumerate()
        {
            let is_value = self
                .semantics
                .declaration(member.declaration)
                .is_some_and(|found| {
                    matches!(found.kind, DeclarationKind::EnumerationValue { .. })
                });
            if !is_value || excluded.contains(&member.name) {
                continue;
            }
            let spelling = self.semantics.spelled_name(member.declaration);
            let label = match &qualifier {
                Some(qualifier) => format!("{qualifier}.{spelling}"),
                None => spelling.clone(),
            };
            let Some(quality) = self
                .quality(&label.to_lowercase(), &label)
                .or_else(|| self.quality(member.name.as_str(), &spelling))
            else {
                continue;
            };
            let insertion = needs_brackets.then(|| format!("[{label}]"));
            let source = if is_available {
                Source::Declaration(member.declaration, Environment::EMPTY)
            } else {
                match self.import_of(member.declaration) {
                    Some(symbol) => Source::Import(Box::new(symbol)),
                    None => continue,
                }
            };
            self.add(Candidate {
                name: Name::new(&label),
                label: Some(label),
                insertion,
                quality,
                // In the order of their declaration, before variables of the type.
                rank: rank::EXPECTED * 2 + index as i32,
                overloads: 0,
                source,
            });
        }
        Ok(())
    }

    /// The type name that has to stand in front of the values of an enumeration.
    fn value_qualifier(&self, declaration: DeclarationRef) -> Option<String> {
        let found = self.semantics.declaration(declaration)?;
        let DeclarationKind::Type(ty) = &found.kind else {
            return None;
        };
        let node = self
            .semantics
            .tree_of(declaration)
            .types
            .get(ty.definition?)?;
        matches!(node.kind, TypeKind::Enumeration { scoped: true, .. })
            .then(|| self.semantics.qualified_name(declaration))
    }

    fn import_of(&self, declaration: DeclarationRef) -> Option<crate::workspace::VisibleSymbol> {
        let workspace = self.cursor.workspace;
        let found = self.semantics.declaration(declaration)?;
        let path = workspace.unit_path(declaration.unit);
        let unit_name = workspace.unit_name(declaration.unit);
        // The unit must be found by its name from here, and be the same one.
        let (resolved, origin) =
            workspace.resolve_unit_with_origin(self.cursor.unit(), &unit_name, None)?;
        (workspace.is_same_file(resolved, declaration.unit) && origin.is_found_by_compiler()).then(
            || crate::workspace::VisibleSymbol {
                symbol: crate::workspace::UnitSymbol {
                    unit: declaration.unit,
                    declaration: declaration.id,
                    name: found.name,
                    spelling: self.semantics.spelled_name(declaration).into(),
                    kind: UnitSymbolKind::EnumerationValue,
                    container: None,
                },
                unit_name,
                unit_path: path,
                origin,
            },
        )
    }

    fn collect_case_labels(
        &mut self,
        statement: crate::syntax::ast::StatementId,
    ) -> FeatureResult<()> {
        let tree = self.context.tree;
        let Some(StatementKind::Case { arms, .. }) =
            tree.statements.get(statement).map(|found| &found.kind)
        else {
            return Ok(());
        };
        let Some(scope) = self.scope().cloned() else {
            return Ok(());
        };
        let mut used = Vec::new();
        for label in arms.iter().flat_map(|arm| &arm.labels) {
            let Some(label) = tree.expressions.get(*label) else {
                continue;
            };
            if Some(label.span.start) == self.context.current {
                continue;
            }
            used.extend(
                (label.span.start.0..label.span.end.0)
                    .map(|token| self.context.name_of(TokenIndex(token)))
                    .filter(|name| !name.is_empty()),
            );
        }
        for expected in self.expected.clone() {
            self.add_enumeration_values(&expected, &scope, false, &used)?;
        }
        Ok(())
    }

    /// `(X: 1; |` in a typed constant.
    fn collect_constant_fields(&mut self) -> FeatureResult<()> {
        let (Some(id), Some(previous), Some(scope)) = (
            self.context.unfinished_declaration(),
            self.context.previous,
            self.scope().cloned(),
        ) else {
            return Ok(());
        };
        let declaration = DeclarationRef::new(self.cursor.unit(), id);
        let Some(found) = self.context.tree.declarations.get(id) else {
            return Ok(());
        };
        let mut ty = self.semantics.declared_type(declaration);
        let mut brackets = Vec::new();
        let mut used = Vec::new();
        for index in found.span.start.0..=previous.0 {
            let token = TokenIndex(index);
            match self.context.kind_of(token) {
                TokenKind::LeftParen => {
                    let field = index
                        .checked_sub(2)
                        .map(|name| self.context.name_of(TokenIndex(name)))
                        .filter(|_| {
                            self.context.kind_of(TokenIndex(index - 1)) == TokenKind::Colon
                        });
                    brackets.push(field);
                    used.push(Vec::new());
                }
                TokenKind::RightParen => {
                    brackets.pop();
                    used.pop();
                }
                TokenKind::Colon => {
                    if let Some(used) = used.last_mut() {
                        used.push(self.context.name_of(TokenIndex(index.saturating_sub(1))));
                    }
                }
                _ => {}
            }
        }
        for field in brackets.into_iter().skip(1) {
            ty = match (field, self.semantics.resolve_alias(&ty)) {
                (Some(field), base) => self
                    .semantics
                    .members_of(&base, &scope)?
                    .into_iter()
                    .find(|member| member.name == field)
                    .map(|member| {
                        self.semantics
                            .declared_type(member.declaration)
                            .substitute(&member.environment)
                    })
                    .unwrap_or_default(),
                (None, Type::Array(array)) => array.element.clone(),
                (None, other) => other,
            };
        }
        let used = used.pop().unwrap_or_default();
        if !matches!(
            self.semantics.structure_kind(&ty),
            Some(StructureKind::Record | StructureKind::Object)
        ) {
            return Ok(());
        }
        for (index, member) in self
            .semantics
            .members_of(&ty, &scope)?
            .into_iter()
            .enumerate()
        {
            let Some(found) = self.semantics.declaration(member.declaration) else {
                continue;
            };
            let is_field = matches!(&found.kind, DeclarationKind::Variable(variable)
                if variable.kind == VariableKind::Field);
            let spelling = self.semantics.spelled_name(member.declaration);
            if !is_field || used.contains(&member.name) {
                continue;
            }
            if let Some(quality) = self.quality(member.name.as_str(), &spelling) {
                let insertion = (!self.is_followed_by(":")).then(|| format!("{spelling}: "));
                self.add(Candidate {
                    name: member.name,
                    label: Some(spelling),
                    insertion,
                    quality,
                    rank: rank::EXPECTED * 2
                        + (found.name_token.0 as i32).min(rank::STEP * 5)
                        + index as i32 % 2,
                    overloads: 0,
                    source: Source::Declaration(member.declaration, member.environment),
                });
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Other names
    // -----------------------------------------------------------------------------------------

    /// The labels of the routine.
    fn collect_labels(&mut self) {
        let Place::Statements(block) = self.context.place else {
            return;
        };
        let tree = self.context.tree;
        let labels: Vec<TokenIndex> = tree
            .declarations
            .iter()
            .filter(|(_, declaration)| matches!(declaration.kind, DeclarationKind::Label))
            .filter(|(_, declaration)| match declaration.parent {
                Some(parent) => match tree.declarations.get(parent).map(|parent| &parent.kind) {
                    Some(DeclarationKind::Procedure(routine)) => routine
                        .body
                        .as_ref()
                        .is_some_and(|body| body.block == block),
                    _ => false,
                },
                None => tree.initialization == Some(block),
            })
            .map(|(_, declaration)| declaration.name_token)
            .collect();
        for label in labels {
            let spelling = tree.token_text(label).to_owned();
            if let Some(quality) = self.quality(&spelling.to_lowercase(), &spelling) {
                self.add(Candidate {
                    name: Name::new(&spelling),
                    label: Some(spelling),
                    insertion: None,
                    quality,
                    rank: 0,
                    overloads: 0,
                    source: Source::Keyword,
                });
            }
        }
    }

    /// `unit |`: the name of the file.
    fn add_source_name(&mut self) {
        let Some(name) = self
            .cursor
            .view
            .path
            .file_stem()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            return;
        };
        if let Some(quality) = self.quality(&name.to_lowercase(), &name) {
            self.add(Candidate {
                name: Name::new(&name),
                insertion: (!self.is_followed_by(";")).then(|| format!("{name};")),
                label: Some(name),
                quality,
                rank: 0,
                overloads: 0,
                source: Source::Unit(Some(self.cursor.unit())),
            });
        }
    }

    /// The names of units, without those which are used already. Behind a dot only the rest of the
    /// name is offered.
    fn collect_units(&mut self, first_part: TokenIndex) -> FeatureResult<()> {
        let workspace = self.cursor.workspace;
        let unit = self.cursor.unit();
        let typed: Vec<Name> = (first_part.0..self.context.next.0)
            .map(|token| self.context.name_of(TokenIndex(token)))
            .filter(|name| !name.is_empty())
            .collect();
        let used = workspace.used_units(unit, crate::syntax::ast::ParseDepth::Full);
        let current = self
            .context
            .current
            .map(|_| self.context.word.start..self.context.word.end);
        let mut known: rustc_hash::FxHashSet<String> = used
            .interface
            .iter()
            .chain(&used.implementation)
            .map(|used| used.name.to_lowercase())
            .collect();
        // The word at the position is itself a part of the clause.
        if current.is_some() && typed.is_empty() {
            known.remove(&self.context.name_of(self.context.next).to_string());
        } else if current.is_some() {
            let mut name: Vec<&str> = typed.iter().map(|part| part.as_str()).collect();
            name.push(self.context.name_of(self.context.next).as_str());
            known.remove(&name.join("."));
        }
        known.insert(workspace.unit_name(unit).to_lowercase());

        for visible in workspace.visible_unit_names(unit)?.iter() {
            let lowercase = visible.name.to_lowercase();
            if known.contains(&lowercase) {
                continue;
            }
            let mut rest = &*visible.name;
            let mut is_inside = true;
            for part in &typed {
                match rest.split_once('.') {
                    Some((first, behind)) if Name::new(first) == *part => rest = behind,
                    _ => {
                        is_inside = false;
                        break;
                    }
                }
            }
            if !is_inside {
                continue;
            }
            let Some(quality) = self.quality(&rest.to_lowercase(), rest) else {
                continue;
            };
            if quality > Quality::Substring {
                continue;
            }
            let penalty = if visible.origin.is_found_by_compiler() {
                import_rank(visible.origin)
            } else {
                rank::UNLIKELY
            };
            let mut item = CompletionItem {
                label: rest.to_owned(),
                kind: Some(lsp_types::CompletionItemKind::MODULE),
                ..CompletionItem::default()
            };
            item.label_details = Some(lsp_types::CompletionItemLabelDetails {
                detail: None,
                description: origin_text(visible.origin, &visible.path),
            });
            item.data = Some(serde_json::json!({ "path": visible.path }));
            self.add(Candidate {
                name: Name::new(rest),
                label: Some(rest.to_owned()),
                insertion: None,
                quality,
                rank: penalty,
                overloads: 0,
                source: Source::Ready(Box::new(item)),
            });
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Choosing
    // -----------------------------------------------------------------------------------------

    fn finish(mut self) -> FeatureResult<CompletionList> {
        self.choose()?;
        let mut items = Vec::with_capacity(self.candidates.list.len());
        for (index, candidate) in self.candidates.list.iter().enumerate() {
            if index % 64 == 0 {
                self.cursor.workspace.check_cancelled()?;
            }
            let mut item = self.item(candidate);
            item.sort_text = Some(format!("{index:04}"));
            items.push(item);
        }
        Ok(CompletionList {
            is_incomplete: self.is_incomplete,
            items,
            ..CompletionList::default()
        })
    }

    /// Orders the candidates and drops all but the best.
    fn choose(&mut self) -> Cancellable<()> {
        self.candidates.sort();
        let usage = match self.context.kind {
            ContextKind::Type(usage) => Some(usage),
            _ => None,
        };
        let needs_check = !self.expected.is_empty()
            || self.context.kind == ContextKind::Expression
            || usage.is_some_and(|usage| !matches!(usage, TypeUse::Any | TypeUse::Definition));
        if needs_check {
            let list = std::mem::take(&mut self.candidates.list);
            let mut checked = Vec::with_capacity(list.len());
            for (index, mut candidate) in list.into_iter().enumerate() {
                if index % 32 == 0 {
                    self.cursor.workspace.check_cancelled()?;
                }
                if checked.len() >= MAX_COMPARED {
                    self.is_incomplete = true;
                    break;
                }
                let change = match usage {
                    Some(usage) => self.type_change(&candidate, usage),
                    None => Some(self.value_change(&candidate)),
                };
                if let Some(change) = change {
                    candidate.rank += change;
                    checked.push(candidate);
                }
            }
            self.candidates.list = checked;
            self.candidates.sort();
        }
        if self.candidates.list.len() > MAX_ITEMS {
            self.candidates.list.truncate(MAX_ITEMS);
            self.is_incomplete = true;
        }
        Ok(())
    }

    /// How the expected type changes the rank of a value.
    fn value_change(&self, candidate: &Candidate) -> i32 {
        match &candidate.source {
            _ if candidate.rank <= rank::EXPECTED => 0,
            Source::Declaration(declaration, environment) => {
                match self
                    .semantics
                    .declaration(*declaration)
                    .map(|found| &found.kind)
                {
                    Some(DeclarationKind::Procedure(_)) => {
                        self.fit_routine(*declaration, environment)
                    }
                    Some(DeclarationKind::Type(_)) => {
                        // `Foo := TFoo.Create`
                        let ty = self.semantics.type_of_declaration(*declaration);
                        let is_class =
                            self.semantics.structure_kind(&ty) == Some(StructureKind::Class);
                        if is_class && self.fit(&ty) == rank::EXPECTED {
                            rank::EXPECTED / 2
                        } else {
                            0
                        }
                    }
                    Some(_) => self.fit(
                        &self
                            .semantics
                            .declared_type(*declaration)
                            .substitute(environment),
                    ),
                    None => 0,
                }
            }
            Source::Result(routine) => self
                .semantics
                .signature(*routine)
                .result
                .as_ref()
                .map_or(0, |result| self.fit(result)),
            Source::SelfInstance => self
                .scope()
                .and_then(Scope::instance_type)
                .map_or(0, |ty| self.fit(ty)),
            Source::Builtin(builtin) => match &builtin.kind {
                BuiltinKind::Constant { .. } => self.fit(&builtin.ty()),
                BuiltinKind::Routine { signatures, .. }
                    if signatures
                        .iter()
                        .all(|header| header.starts_with("procedure")) =>
                {
                    rank::UNLIKELY
                }
                _ => 0,
            },
            Source::Keyword if candidate.name == Name::of_keyword(Keyword::Nil) => {
                let takes_nil = self.expected.iter().any(|expected| {
                    matches!(
                        self.semantics.resolve_alias(expected),
                        Type::Pointer(_) | Type::ClassReference(_) | Type::Procedure(_)
                    ) || self.semantics.is_class_like(expected)
                        || matches!(self.semantics.resolve_alias(expected),
                            Type::Primitive(primitive)
                                if primitive.class() == PrimitiveClass::Pointer)
                });
                if takes_nil { rank::EXPECTED } else { 0 }
            }
            _ => 0,
        }
    }

    /// `None` for types which can not stand at the position.
    fn type_change(&self, candidate: &Candidate, usage: TypeUse) -> Option<i32> {
        let Source::Declaration(declaration, _) = &candidate.source else {
            return match (&candidate.source, usage) {
                (
                    Source::Builtin(_),
                    TypeUse::Heritage | TypeUse::Exception | TypeUse::Interface,
                ) => None,
                _ => Some(0),
            };
        };
        let is_parameter = self
            .semantics
            .declaration(*declaration)
            .is_some_and(|found| matches!(found.kind, DeclarationKind::TypeParameter(_)));
        let ty = self.semantics.type_of_declaration(*declaration);
        let kind = self.semantics.structure_kind(&ty);
        match usage {
            TypeUse::Any | TypeUse::Definition | TypeUse::Index | TypeUse::Extended => Some(0),
            TypeUse::Interface => kind.is_some_and(StructureKind::is_interface).then_some(0),
            TypeUse::Heritage => {
                let is_first = self
                    .context
                    .previous
                    .is_some_and(|previous| self.context.kind_of(previous) == TokenKind::LeftParen);
                match kind? {
                    StructureKind::Class
                    | StructureKind::Object
                    | StructureKind::ObjectiveCClass
                    | StructureKind::CppClass => Some(if is_first { 0 } else { rank::UNLIKELY }),
                    StructureKind::Interface
                    | StructureKind::DispInterface
                    | StructureKind::ObjectiveCProtocol => {
                        Some(if is_first { rank::STEP / 2 } else { 0 })
                    }
                    _ => None,
                }
            }
            TypeUse::ClassTest => (is_parameter
                || self.semantics.is_class_like(&ty)
                || matches!(self.semantics.resolve_alias(&ty), Type::ClassReference(_)))
            .then_some(0),
            TypeUse::Exception => {
                (kind == Some(StructureKind::Class) && self.is_exception(*declaration)).then_some(0)
            }
        }
    }

    fn is_exception(&self, declaration: DeclarationRef) -> bool {
        let exception = "exception";
        let mut current = self
            .semantics
            .resolve_alias(&self.semantics.type_of_declaration(declaration));
        for _ in 0..64 {
            let Some(declaration) = current.declaration() else {
                return false;
            };
            if self
                .semantics
                .declaration(declaration)
                .is_some_and(|found| found.name == exception)
            {
                return true;
            }
            match self
                .semantics
                .direct_ancestors(declaration)
                .into_iter()
                .next()
            {
                Some(ancestor) => current = self.semantics.resolve_alias(&ancestor),
                None => return false,
            }
        }
        false
    }
}

/// `Char` and `string` stand for different types in different units.
fn is_same_text(left: &Type, right: &Type) -> bool {
    matches!((left, right), (Type::Primitive(left), Type::Primitive(right))
        if left.class() == right.class()
            && matches!(left.class(), PrimitiveClass::String | PrimitiveClass::Boolean))
}

fn accepts_kind(kind: &DeclarationKind, wanted: Wanted) -> bool {
    match wanted {
        Wanted::Any => true,
        Wanted::Type(TypeUse::Index) => matches!(
            kind,
            DeclarationKind::Type(_)
                | DeclarationKind::TypeParameter(_)
                | DeclarationKind::Constant(_)
                | DeclarationKind::EnumerationValue { .. }
        ),
        Wanted::Type(_) => matches!(
            kind,
            DeclarationKind::Type(_) | DeclarationKind::TypeParameter(_)
        ),
    }
}

/// Whether a member can be used without an instance.
fn is_static_member(kind: &DeclarationKind) -> bool {
    match kind {
        DeclarationKind::Procedure(routine) => {
            routine.is_class_member || routine.kind == ProcedureKind::Constructor
        }
        DeclarationKind::Variable(variable) => variable.kind == VariableKind::ClassVariable,
        DeclarationKind::Property(property) => property.is_class_member,
        DeclarationKind::Constant(_)
        | DeclarationKind::Type(_)
        | DeclarationKind::EnumerationValue { .. } => true,
        _ => false,
    }
}

/// Words of [`Context::keywords`] behind a routine which start another declaration.
fn is_declaration_word(word: &str) -> bool {
    Name::new(word)
        .keyword()
        .is_some_and(|keyword| keyword != Keyword::Inline)
        || [
            "private",
            "protected",
            "public",
            "published",
            "strict",
            "operator",
            "generic",
        ]
        .contains(&word)
}

fn has_argument(word: &str) -> bool {
    ["message", "external", "deprecated"].contains(&word)
}

/// The nearest origins come first.
fn import_rank(origin: crate::project::context::UnitOrigin) -> i32 {
    use crate::project::context::UnitOrigin as Origin;
    match origin {
        Origin::SameDirectory | Origin::ProjectUnit => 0,
        Origin::SearchPath => 1,
        Origin::Package => 2,
        _ => 3,
    }
}

fn origin_text(
    origin: crate::project::context::UnitOrigin,
    path: &std::path::Path,
) -> Option<String> {
    use crate::project::context::UnitOrigin as Origin;
    Some(match origin {
        Origin::SameDirectory | Origin::ProjectUnit | Origin::InClause | Origin::SearchPath => {
            path.file_name()?.to_string_lossy().into_owned()
        }
        Origin::Package => path
            .parent()
            .and_then(|directory| directory.file_name())?
            .to_string_lossy()
            .into_owned(),
        Origin::FreePascal => "Free Pascal".to_owned(),
        Origin::Delphi | Origin::StandIn | Origin::ApproximateStandIn => "Delphi".to_owned(),
        Origin::OtherSystem | Origin::Workspace => "not in the search path".to_owned(),
    })
}

/// Whether a name can be used without `&` in front of it.
fn needs_escape(name: Name) -> bool {
    name.keyword().is_some()
}
