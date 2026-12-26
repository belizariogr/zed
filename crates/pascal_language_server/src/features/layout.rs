//! How the lines of a file are indented relative to each other, and which style that follows.
//!
//! [`Layout`] tells for every line what it belongs to: a statement to the block around it, `end` to
//! the line with its `begin`, the second line of a statement to the first one. This does not depend
//! on the current indentation. [`Style`] then measures how the file indents each of these
//! relations, because there are many ways to write Pascal: `begin` below `if` or indented, the labels
//! of a `case` at its column or not, the members of a class behind `private` or below it.

use rustc_hash::FxHashMap;

use super::FileView;
use crate::{
    syntax::{
        ParsedUnit,
        ast::{
            Body, DeclarationId, DeclarationKind, ExpressionId, ExpressionKind, Section,
            StatementId, StatementKind, StructureType, SyntaxErrorKind, TypeId, TypeKind,
        },
        token::{FileIndex, Keyword, TokenIndex, TokenKind, TokenSpan},
    },
    text::SourceText,
};

/// Protects the stack, the parser has a limit of its own.
const MAXIMUM_DEPTH: usize = 400;
const MAXIMUM_OFFSET: usize = 8;

/// What a line is for the line it is indented from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Relation {
    /// `interface`, `implementation`, `initialization`, `finalization` and the last `end.`
    TopKeyword,
    /// `uses` and `exports`
    TopUses,
    /// `type`, `const`, `var` at unit level.
    TopSection,
    TopRoutine,
    /// The `begin` of a program.
    MainBlock,
    /// A declaration below `type`, `const` or `var` at unit level.
    SectionMember,
    /// `var` in a routine.
    LocalSection,
    LocalSectionMember,
    NestedRoutine,
    /// The `begin` of a routine.
    RoutineBlock,
    /// A statement in `begin ... end`, `try`, `repeat` and so on.
    Statement,
    InitializationStatement,
    /// `end`, `until`, `finally`, `except`
    BlockEnd,
    /// `then` or `do` on a line of its own.
    Then,
    Else,
    /// A single statement behind `then`, `else` or `do`.
    Branch,
    /// `begin` below `if`, `else`, `for`, ...
    BranchBlock,
    /// `if` in the line below `else`.
    ElseIf,
    CaseLabel,
    CaseElse,
    /// A single statement below a label of `case`.
    ArmBody,
    /// `begin` below a label of `case`.
    ArmBlock,
    /// `else` behind the `on` parts of `except`.
    HandlerElse,
    /// `private` and the like.
    Visibility,
    /// A member in front of the first visibility.
    ImplicitMember,
    /// Relative to `private`.
    VisibleMember,
    /// `const`, `type`, `var` in a class, relative to `private` or the class.
    MemberSection,
    MemberSectionMember,
    /// The `end` of a class or record.
    TypeEnd,
    /// What follows the attributes of a declaration.
    AfterAttribute,
}

/// The offsets a style can have when the file does not tell.
struct Expectation {
    /// In units of indentation.
    default: usize,
    /// Whether the default and its opposite are both common, so that neither is a mistake.
    is_free: bool,
    /// Whether content at the same column as its block can be intended.
    allows_zero: bool,
}

impl Relation {
    fn expectation(self) -> Expectation {
        let expectation = |default, is_free, allows_zero| Expectation {
            default,
            is_free,
            allows_zero,
        };
        match self {
            Self::TopKeyword | Self::MainBlock => expectation(0, false, true),
            Self::TopUses | Self::TopSection | Self::TopRoutine => expectation(0, true, true),
            Self::SectionMember
            | Self::LocalSectionMember
            | Self::MemberSectionMember
            | Self::Statement
            | Self::Branch
            | Self::ArmBody
            | Self::ImplicitMember
            | Self::VisibleMember => expectation(1, false, false),
            Self::NestedRoutine
            | Self::InitializationStatement
            | Self::ElseIf
            | Self::CaseLabel
            | Self::ArmBlock
            | Self::HandlerElse
            | Self::MemberSection => expectation(1, true, true),
            Self::LocalSection
            | Self::RoutineBlock
            | Self::Then
            | Self::Else
            | Self::BranchBlock
            | Self::CaseElse
            | Self::Visibility
            | Self::TypeEnd => expectation(0, true, true),
            Self::BlockEnd | Self::AfterAttribute => expectation(0, false, true),
        }
    }

    /// Relations in which one step of indentation is certain.
    fn tells_unit(self) -> bool {
        matches!(
            self,
            Self::SectionMember
                | Self::LocalSectionMember
                | Self::Statement
                | Self::Branch
                | Self::ImplicitMember
                | Self::VisibleMember
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    /// The first column.
    Margin,
    Line(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineLayout {
    Blank,
    Code {
        anchor: Anchor,
        relation: Relation,
    },
    /// The line moves together with the anchor.
    Continuation(Anchor),
    /// Starts with a comment or directive and contains no code.
    Comment,
    /// In a branch that is not compiled.
    Inactive,
    /// Starts inside of a comment or string.
    Fixed,
}

pub struct Layout {
    pub lines: Vec<LineLayout>,
}

impl Layout {
    pub fn new(view: &FileView) -> Self {
        Self::of_file(&view.parsed, view.file, &view.source)
    }

    pub fn of_file(parsed: &ParsedUnit, file: FileIndex, source: &SourceText) -> Self {
        let mut builder = Builder::new(parsed, file, source);
        builder.unit();
        Self {
            lines: builder.finish(),
        }
    }

    /// `columns` are the indentations of all lines.
    pub fn style(&self, columns: &[usize], tab_size: usize) -> Style {
        let mut samples: FxHashMap<Relation, Vec<usize>> = FxHashMap::default();
        for (line, layout) in self.lines.iter().enumerate() {
            if let LineLayout::Code { anchor, relation } = layout
                && let Some(offset) = offset_from(columns, line, *anchor)
            {
                samples.entry(*relation).or_default().push(offset);
            }
        }
        let steps: Vec<usize> = samples
            .iter()
            .filter(|(relation, _)| relation.tells_unit())
            .flat_map(|(_, offsets)| offsets.iter().copied())
            .filter(|offset| (1..=MAXIMUM_OFFSET).contains(offset))
            .collect();
        let unit = most_frequent(&steps, 50).unwrap_or(tab_size);
        let offsets = samples
            .into_iter()
            .filter_map(|(relation, offsets)| {
                let minimum = usize::from(!relation.expectation().allows_zero);
                let offset = most_frequent(&offsets, 60)
                    .filter(|offset| (minimum..=MAXIMUM_OFFSET).contains(offset))?;
                Some((relation, offset))
            })
            .collect();
        Style { unit, offsets }
    }
}

fn offset_from(columns: &[usize], line: usize, anchor: Anchor) -> Option<usize> {
    let base = match anchor {
        Anchor::Margin => 0,
        Anchor::Line(anchor) => *columns.get(anchor)?,
    };
    columns.get(line)?.checked_sub(base)
}

/// Few samples or a mixed style do not tell anything.
fn most_frequent(offsets: &[usize], percentage: usize) -> Option<usize> {
    let mut counts: FxHashMap<usize, usize> = FxHashMap::default();
    for offset in offsets {
        *counts.entry(*offset).or_default() += 1;
    }
    let (offset, count) = counts
        .into_iter()
        .max_by_key(|(offset, count)| (*count, std::cmp::Reverse(*offset)))?;
    (count >= 3 && count * 100 >= offsets.len() * percentage).then_some(offset)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Style {
    /// One step of indentation.
    pub unit: usize,
    offsets: FxHashMap<Relation, usize>,
}

impl Style {
    pub fn offset(&self, relation: Relation) -> usize {
        self.offsets
            .get(&relation)
            .copied()
            .unwrap_or_else(|| relation.expectation().default * self.unit)
    }

    /// For a line that has an offset already, which stays when nothing speaks against it.
    fn corrected_offset(&self, relation: Relation, current: Option<usize>) -> usize {
        match current {
            Some(current)
                if !self.offsets.contains_key(&relation)
                    && relation.expectation().is_free
                    && (current == 0 || current == self.unit) =>
            {
                current
            }
            _ => self.offset(relation),
        }
    }
}

/// How often the style is measured again after correcting the lines. It settles after one or two
/// rounds.
const MAXIMUM_ROUNDS: usize = 10;

impl Layout {
    /// The new indentation of all lines. Those for which `is_included` is false stay the same.
    pub fn indent(
        &self,
        columns: &[usize],
        tab_size: usize,
        is_included: impl Fn(usize) -> bool,
    ) -> Vec<usize> {
        let mut columns = columns.to_vec();
        for _ in 0..MAXIMUM_ROUNDS {
            let style = self.style(&columns, tab_size);
            let corrected = self.indent_once(&columns, &style, &is_included);
            if corrected == columns {
                break;
            }
            columns = corrected;
        }
        columns
    }

    fn indent_once(
        &self,
        old: &[usize],
        style: &Style,
        is_included: &impl Fn(usize) -> bool,
    ) -> Vec<usize> {
        let mut new = old.to_vec();
        for (line, layout) in self.lines.iter().enumerate() {
            if !is_included(line) {
                continue;
            }
            let column = match layout {
                LineLayout::Code { anchor, relation } => {
                    let current = offset_from(old, line, *anchor);
                    let base = match anchor {
                        Anchor::Margin => 0,
                        Anchor::Line(anchor) => column(&new, *anchor),
                    };
                    base + style.corrected_offset(*relation, current)
                }
                LineLayout::Continuation(Anchor::Line(anchor)) => {
                    shifted(column(old, line), old, &new, *anchor)
                }
                _ => continue,
            };
            if let Some(entry) = new.get_mut(line) {
                *entry = column;
            }
        }
        self.indent_comments(old, &mut new, is_included);
        new
    }

    /// Comments follow the code they are aligned with, usually that behind them.
    fn indent_comments(
        &self,
        old: &[usize],
        new: &mut [usize],
        is_included: &impl Fn(usize) -> bool,
    ) {
        let is_code = |line: &usize| {
            matches!(
                self.lines.get(*line),
                Some(LineLayout::Code { .. } | LineLayout::Continuation(_))
            )
        };
        let mut previous_code: Option<usize> = None;
        let mut next_code: Option<usize> = None;
        let mut line = 0;
        while line < self.lines.len() {
            if is_code(&line) {
                previous_code = Some(line);
                line += 1;
                continue;
            }
            if next_code.is_none_or(|next| next < line) {
                next_code = (line..self.lines.len()).find(is_code);
            }
            let first = line;
            line += 1;
            let is_inactive = match self.lines.get(first) {
                Some(LineLayout::Comment) => false,
                Some(LineLayout::Inactive) => true,
                _ => continue,
            };
            if is_inactive {
                // The relative indentation of its lines is all that is known about this code.
                while matches!(
                    self.lines.get(line),
                    Some(LineLayout::Inactive | LineLayout::Blank)
                ) {
                    line += 1;
                }
            }
            let current = column(old, first);
            let aligned = [next_code, previous_code]
                .into_iter()
                .flatten()
                .find(|code| column(old, *code) == current);
            let corrected = match (aligned, next_code.or(previous_code)) {
                (Some(aligned), _) => column(new, aligned),
                // Code that is commented out.
                _ if current == 0 => 0,
                (None, Some(code)) => shifted(current, old, new, code),
                (None, None) => current,
            };
            for line in first..line {
                let is_blank = matches!(self.lines.get(line), Some(LineLayout::Blank));
                if let Some(entry) = new.get_mut(line)
                    && is_included(line)
                    && !is_blank
                {
                    *entry = (column(old, line) + corrected).saturating_sub(current);
                }
            }
        }
    }
}

fn column(columns: &[usize], line: usize) -> usize {
    columns.get(line).copied().unwrap_or_default()
}

/// Moves a column like the line `anchor`.
fn shifted(current: usize, old: &[usize], new: &[usize], anchor: usize) -> usize {
    (current + column(new, anchor)).saturating_sub(column(old, anchor))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ElementId(usize);

const ROOT: ElementId = ElementId(0);

/// A part of the source other lines are indented from.
struct Element {
    parent: ElementId,
    span: TokenSpan,
    /// Whether an element that starts in the middle of a line counts as a part of its parent, like
    /// `begin` behind `then`. Otherwise the line it starts in counts.
    inherits: bool,
}

struct Builder<'a> {
    parsed: &'a ParsedUnit,
    file: FileIndex,
    source: &'a SourceText,
    /// The first token of each line, unless there is something else than blanks in front of it.
    first_tokens: Vec<Option<TokenIndex>>,
    elements: Vec<Element>,
    relations: FxHashMap<TokenIndex, (ElementId, Relation)>,
    /// Anonymous routines in the order of their positions.
    anonymous_routines: Vec<(TokenSpan, DeclarationId)>,
    /// The first tokens of everything at unit level, to limit the effect of syntax errors.
    chunks: Vec<TokenIndex>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Unit,
    Routine,
    /// The `var` and `begin` of anonymous routines are aligned in too many ways.
    AnonymousRoutine,
}

impl<'a> Builder<'a> {
    fn new(parsed: &'a ParsedUnit, file: FileIndex, source: &'a SourceText) -> Self {
        let lines = &source.line_index;
        let mut first_tokens = vec![None; lines.line_count()];
        let mut last_line = None;
        for (index, token) in parsed.tokens.iter().enumerate() {
            if token.file != file || token.kind == TokenKind::EndOfFile {
                continue;
            }
            let line = lines.line(token.start as usize);
            if last_line == Some(line) {
                continue;
            }
            last_line = Some(line);
            let before = source
                .text
                .get(lines.line_start(line)..token.start as usize)
                .unwrap_or_default();
            if before.trim().is_empty()
                && let Some(entry) = first_tokens.get_mut(line)
            {
                *entry = Some(TokenIndex(index as u32));
            }
        }
        let mut anonymous_routines: Vec<(TokenSpan, DeclarationId)> = parsed
            .expressions
            .iter()
            .filter_map(|(_, expression)| match expression.kind {
                ExpressionKind::AnonymousProcedure(id) => Some((expression.span, id)),
                _ => None,
            })
            .collect();
        anonymous_routines.sort_by_key(|(span, _)| (span.start, std::cmp::Reverse(span.end)));
        let end = TokenIndex(parsed.tokens.len() as u32);
        Self {
            parsed,
            file,
            source,
            first_tokens,
            elements: vec![Element {
                parent: ROOT,
                span: TokenSpan::new(TokenIndex(0), end),
                inherits: false,
            }],
            relations: FxHashMap::default(),
            anonymous_routines,
            chunks: Vec::new(),
        }
    }

    fn keyword(&self, index: TokenIndex) -> Option<Keyword> {
        match self.parsed.token(index)?.kind {
            TokenKind::Keyword(keyword) => Some(keyword),
            _ => None,
        }
    }

    /// The line of a token in this file.
    fn line(&self, index: TokenIndex) -> Option<usize> {
        let token = self.parsed.token(index)?;
        (token.file == self.file).then(|| self.source.line_index.line(token.start as usize))
    }

    fn is_first_on_line(&self, index: TokenIndex) -> bool {
        self.line(index)
            .and_then(|line| self.first_tokens.get(line).copied().flatten())
            == Some(index)
    }

    fn element(&mut self, parent: ElementId, span: TokenSpan, inherits: bool) -> ElementId {
        self.elements.push(Element {
            parent,
            span,
            inherits,
        });
        ElementId(self.elements.len() - 1)
    }

    fn relate(&mut self, token: TokenIndex, element: ElementId, relation: Relation) {
        if self.is_first_on_line(token) {
            self.relations.entry(token).or_insert((element, relation));
        }
    }

    /// The line an element is indented like. `None` when it starts in another file.
    fn anchor(&self, mut id: ElementId) -> Option<Anchor> {
        while id != ROOT {
            let element = self.elements.get(id.0)?;
            let line = self.line(element.span.start)?;
            if !element.inherits || self.is_first_on_line(element.span.start) {
                return Some(Anchor::Line(line));
            }
            id = element.parent;
        }
        Some(Anchor::Margin)
    }

    fn unit(&mut self) {
        let parsed = self.parsed;
        for section in [&parsed.interface, &parsed.implementation]
            .into_iter()
            .flatten()
        {
            self.section(section);
        }
        for id in [parsed.initialization, parsed.finalization]
            .into_iter()
            .flatten()
        {
            self.unit_block(id);
        }
        let last_end = parsed
            .tokens
            .iter()
            .rposition(|token| !matches!(token.kind, TokenKind::EndOfFile | TokenKind::Dot))
            .map(|index| TokenIndex(index as u32));
        if let Some(end) = last_end
            && self.keyword(end) == Some(Keyword::End)
        {
            self.relate(end, ROOT, Relation::TopKeyword);
        }
    }

    fn section(&mut self, section: &Section) {
        if matches!(
            self.keyword(section.span.start),
            Some(Keyword::Interface | Keyword::Implementation)
        ) {
            self.relate(section.span.start, ROOT, Relation::TopKeyword);
            self.chunks.push(section.span.start);
        }
        for clause in &section.uses {
            self.relate(clause.span.start, ROOT, Relation::TopUses);
            self.element(ROOT, clause.span, false);
            self.chunks.push(clause.span.start);
        }
        self.declarations(&section.declarations, ROOT, Scope::Unit, 0);
        let exports = section
            .exports
            .first()
            .and_then(|id| self.parsed.expressions.get(*id))
            .and_then(|expression| previous(expression.span.start))
            .filter(|index| self.keyword(*index) == Some(Keyword::Exports));
        if let Some(exports) = exports {
            self.relate(exports, ROOT, Relation::TopUses);
            self.element(ROOT, TokenSpan::new(exports, section.span.end), false);
            self.chunks.push(exports);
        }
    }

    /// `initialization`, `finalization` or the `begin ... end.` of a program.
    fn unit_block(&mut self, id: StatementId) {
        let Some(statement) = self.parsed.statements.get(id) else {
            return;
        };
        let StatementKind::Compound(statements) = &statement.kind else {
            return;
        };
        let span = statement.span;
        if self.keyword(span.start) == Some(Keyword::Begin) && !is_list(self.parsed, id) {
            self.chunks.push(span.start);
            self.statement(id, ROOT, Some(Relation::MainBlock), true, 0);
            return;
        }
        let keyword = previous(span.start).filter(|keyword| {
            matches!(
                self.keyword(*keyword),
                Some(Keyword::Initialization | Keyword::Finalization)
            )
        });
        let Some(keyword) = keyword else {
            // The statements of an include file, whose block is somewhere else.
            for statement in statements {
                self.statement(*statement, ROOT, None, false, 0);
            }
            return;
        };
        self.relate(keyword, ROOT, Relation::TopKeyword);
        self.chunks.push(keyword);
        let element = self.element(ROOT, TokenSpan::new(keyword, span.end), false);
        for statement in statements {
            let relation = Some(Relation::InitializationStatement);
            self.statement(*statement, element, relation, false, 0);
        }
    }

    /// The keyword in front of the first declaration of a section.
    fn section_keyword(&self, first: TokenIndex) -> Option<TokenIndex> {
        let keyword = previous(first)?;
        if !matches!(
            self.keyword(keyword),
            Some(
                Keyword::Type
                    | Keyword::Const
                    | Keyword::Var
                    | Keyword::ThreadVar
                    | Keyword::ResourceString
                    | Keyword::Label
            )
        ) {
            return None;
        }
        // `class var`
        Some(
            previous(keyword)
                .filter(|before| self.keyword(*before) == Some(Keyword::Class))
                .unwrap_or(keyword),
        )
    }

    fn declarations(
        &mut self,
        declarations: &[DeclarationId],
        parent: ElementId,
        scope: Scope,
        depth: usize,
    ) {
        if depth > MAXIMUM_DEPTH {
            return;
        }
        let parsed = self.parsed;
        let (section_relation, member_relation, routine_relation) = match scope {
            Scope::Unit => (
                Relation::TopSection,
                Relation::SectionMember,
                Relation::TopRoutine,
            ),
            Scope::Routine | Scope::AnonymousRoutine => (
                Relation::LocalSection,
                Relation::LocalSectionMember,
                Relation::NestedRoutine,
            ),
        };
        let mut group: Option<ElementId> = None;
        for (index, id) in declarations.iter().enumerate() {
            let Some(declaration) = parsed.declarations.get(*id) else {
                continue;
            };
            let span = declaration.span;
            if let DeclarationKind::Procedure(procedure) = &declaration.kind {
                group = None;
                if scope == Scope::Unit {
                    self.chunks.push(span.start);
                }
                self.relate(span.start, parent, routine_relation);
                let element = self.element(parent, span, false);
                self.attributes(*id, element);
                if let Some(body) = &procedure.body {
                    self.routine_body(body, element, Scope::Routine, depth + 1);
                }
                continue;
            }
            if self.is_continued_name(span.start) {
                continue;
            }
            if let Some(keyword) = self.section_keyword(span.start) {
                if scope != Scope::AnonymousRoutine {
                    self.relate(keyword, parent, section_relation);
                }
                let end = declarations
                    .get(index..)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|id| parsed.declarations.get(*id))
                    .take_while(|other| {
                        !matches!(other.kind, DeclarationKind::Procedure(_))
                            && (other.span.start == span.start
                                || self.section_keyword(other.span.start).is_none())
                    })
                    .last()
                    .map_or(span.end, |last| last.span.end);
                group = Some(self.element(parent, TokenSpan::new(keyword, end), false));
            }
            if scope == Scope::Unit {
                let start = self.section_keyword(span.start).unwrap_or(span.start);
                self.chunks.push(start);
            }
            let container = group.unwrap_or(parent);
            if group.is_some() {
                self.relate(span.start, container, member_relation);
            }
            let element = self.element(container, span, false);
            self.attributes(*id, element);
            self.type_of_declaration(*id, element, depth + 1);
        }
    }

    /// The `b` of `a, b: Integer`, which has a declaration of its own.
    fn is_continued_name(&self, first: TokenIndex) -> bool {
        previous(first)
            .and_then(|before| self.parsed.token(before))
            .is_some_and(|before| before.kind == TokenKind::Comma)
    }

    fn attributes(&mut self, id: DeclarationId, element: ElementId) {
        let Some(declaration) = self.parsed.declarations.get(id) else {
            return;
        };
        let Some(last) = declaration
            .attributes
            .last()
            .and_then(|id| self.parsed.expressions.get(*id))
        else {
            return;
        };
        let bracket = (last.span.end.0..declaration.span.end.0)
            .map(TokenIndex)
            .find(|index| {
                self.parsed
                    .token(*index)
                    .is_some_and(|token| token.kind == TokenKind::RightBracket)
            });
        if let Some(bracket) = bracket {
            let next = TokenIndex(bracket.0 + 1);
            self.relate(next, element, Relation::AfterAttribute);
        }
        // Several groups of attributes.
        for attribute in &declaration.attributes {
            if let Some(attribute) = self.parsed.expressions.get(*attribute)
                && let Some(bracket) = previous(attribute.span.start)
                && bracket != declaration.span.start
            {
                self.relate(bracket, element, Relation::AfterAttribute);
            }
        }
    }

    fn type_of_declaration(&mut self, id: DeclarationId, element: ElementId, depth: usize) {
        let ty = self
            .parsed
            .declarations
            .get(id)
            .and_then(|declaration| match &declaration.kind {
                DeclarationKind::Type(node) => node.definition,
                DeclarationKind::Variable(node) => node.ty,
                DeclarationKind::Constant(node) => node.ty,
                _ => None,
            });
        if let Some(ty) = ty {
            self.type_node(ty, element, depth);
        }
    }

    fn type_node(&mut self, id: TypeId, parent: ElementId, depth: usize) {
        let parsed = self.parsed;
        let mut next = Some(id);
        for _ in 0..MAXIMUM_DEPTH {
            let Some(node) = next.and_then(|id| parsed.types.get(id)) else {
                return;
            };
            next = match &node.kind {
                TypeKind::Structure(structure) => {
                    self.structure(node.span, structure, parent, depth);
                    return;
                }
                TypeKind::Set { element, .. } | TypeKind::Array { element, .. } => Some(*element),
                TypeKind::Pointer { target } => Some(*target),
                TypeKind::File { element } => *element,
                _ => return,
            };
        }
    }

    fn structure(
        &mut self,
        span: TokenSpan,
        structure: &StructureType,
        parent: ElementId,
        depth: usize,
    ) {
        let Some(end) = structure.end_token else {
            return;
        };
        if depth > MAXIMUM_DEPTH {
            return;
        }
        let parsed = self.parsed;
        let element = self.element(parent, span, false);
        self.relate(end, element, Relation::TypeEnd);
        // The tree does not tell the structure of variant parts.
        let variant_part = (!structure.variant_selectors.is_empty())
            .then(|| {
                (span.start.0..end.0)
                    .map(TokenIndex)
                    .find(|index| self.keyword(*index) == Some(Keyword::Case))
            })
            .flatten()
            .unwrap_or(end);

        let sections: Vec<(TokenSpan, ElementId, Relation)> = structure
            .sections
            .iter()
            .map(|section| {
                if section.explicit {
                    self.relate(section.span.start, element, Relation::Visibility);
                    let id = self.element(element, section.span, false);
                    (section.span, id, Relation::VisibleMember)
                } else {
                    (section.span, element, Relation::ImplicitMember)
                }
            })
            .collect();
        let mut group: Option<(ElementId, ElementId)> = None;
        for id in &structure.members {
            let Some(member) = parsed.declarations.get(*id) else {
                continue;
            };
            let start = member.span.start;
            if start >= variant_part {
                break;
            }
            if self.is_continued_name(start) {
                continue;
            }
            let (container, relation) = sections
                .iter()
                .find(|(section, _, _)| section.contains(start))
                .map_or((element, Relation::ImplicitMember), |(_, id, relation)| {
                    (*id, *relation)
                });
            let is_routine = matches!(
                member.kind,
                DeclarationKind::Procedure(_) | DeclarationKind::Property(_)
            );
            if let Some(keyword) = self.section_keyword(start) {
                self.relate(keyword, container, Relation::MemberSection);
                let span = TokenSpan::new(keyword, member.span.end);
                group = Some((self.element(container, span, false), container));
            } else if is_routine {
                group = None;
            }
            let (owner, relation) = match group {
                // A visibility ends the section in front of it.
                Some((group, group_container)) if group_container == container => {
                    (group, Relation::MemberSectionMember)
                }
                _ => (container, relation),
            };
            self.relate(start, owner, relation);
            let member_element = self.element(owner, member.span, false);
            self.attributes(*id, member_element);
            self.type_of_declaration(*id, member_element, depth + 1);
        }
    }

    fn routine_body(&mut self, body: &Body, routine: ElementId, scope: Scope, depth: usize) {
        self.declarations(&body.declarations, routine, scope, depth);
        let relation = (scope != Scope::AnonymousRoutine).then_some(Relation::RoutineBlock);
        self.statement(body.block, routine, relation, true, depth);
    }

    fn statements(&mut self, ids: &[StatementId], parent: ElementId, depth: usize) {
        for id in ids {
            self.statement(*id, parent, Some(Relation::Statement), false, depth);
        }
    }

    fn statement(
        &mut self,
        id: StatementId,
        parent: ElementId,
        relation: Option<Relation>,
        inherits: bool,
        depth: usize,
    ) {
        let mut next = Some((id, parent, relation, inherits));
        // The branches of `else if` can follow each other without limit.
        while let Some((id, parent, relation, inherits)) = next {
            next = self.single_statement(id, parent, relation, inherits, depth);
        }
    }

    /// Returns the `else` branch if it still has to be looked at.
    fn single_statement(
        &mut self,
        id: StatementId,
        parent: ElementId,
        relation: Option<Relation>,
        inherits: bool,
        depth: usize,
    ) -> Option<(StatementId, ElementId, Option<Relation>, bool)> {
        let parsed = self.parsed;
        let statement = parsed.statements.get(id)?;
        let span = statement.span;
        if span.is_empty() || depth > MAXIMUM_DEPTH {
            return None;
        }
        if let StatementKind::Labeled {
            statement: inner, ..
        } = &statement.kind
        {
            // The label itself has no relation: it is often outdented, which is kept.
            self.statement(*inner, parent, relation, false, depth + 1);
            return None;
        }
        if let Some(relation) = relation {
            self.relate(span.start, parent, relation);
        }
        let element = self.element(parent, span, inherits);
        let depth = depth + 1;
        let last = previous(span.end).filter(|last| self.keyword(*last) == Some(Keyword::End));
        match &statement.kind {
            StatementKind::Compound(statements) => {
                self.statements(statements, element, depth);
                self.relate_end(last, element);
            }
            StatementKind::Assembler => self.relate_end(last, element),
            StatementKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.expression(*condition, element, depth);
                self.header_keyword(*then_branch, element);
                self.branch(*then_branch, element, depth);
                let else_branch = (*else_branch)?;
                let else_node = parsed.statements.get(else_branch)?;
                if let Some(keyword) = previous(else_node.span.start)
                    && self.keyword(keyword) == Some(Keyword::Else)
                {
                    self.relate(keyword, element, Relation::Else);
                }
                let relation = match &else_node.kind {
                    StatementKind::If { .. } => Relation::ElseIf,
                    _ => self.branch_relation(else_branch),
                };
                return Some((else_branch, element, Some(relation), true));
            }
            StatementKind::While { condition, body } => {
                self.expression(*condition, element, depth);
                self.header_keyword(*body, element);
                self.branch(*body, element, depth);
            }
            StatementKind::For { from, to, body, .. } => {
                self.expression(*from, element, depth);
                self.expression(*to, element, depth);
                self.header_keyword(*body, element);
                self.branch(*body, element, depth);
            }
            StatementKind::ForIn {
                collection, body, ..
            } => {
                self.expression(*collection, element, depth);
                self.header_keyword(*body, element);
                self.branch(*body, element, depth);
            }
            StatementKind::With { subjects, body } => {
                for subject in subjects {
                    self.expression(*subject, element, depth);
                }
                self.header_keyword(*body, element);
                self.branch(*body, element, depth);
            }
            StatementKind::Case {
                selector,
                arms,
                else_branch,
            } => {
                self.expression(*selector, element, depth);
                for arm in arms {
                    self.relate(arm.span.start, element, Relation::CaseLabel);
                    let label = self.element(element, arm.span, false);
                    let relation = match self.branch_relation(arm.body) {
                        Relation::BranchBlock => Relation::ArmBlock,
                        _ => Relation::ArmBody,
                    };
                    self.statement(arm.body, label, Some(relation), true, depth);
                }
                if let Some(branch) = else_branch.and_then(|id| parsed.statements.get(id)) {
                    self.keyword_list(
                        branch.span,
                        &branch.kind,
                        element,
                        Relation::CaseElse,
                        depth,
                    );
                }
                self.relate_end(last, element);
            }
            StatementKind::Repeat { body, condition } => {
                self.list(*body, element, depth);
                if let Some(until) = self.keyword_behind(*body, span, &[Keyword::Until]) {
                    self.relate(until, element, Relation::BlockEnd);
                }
                self.expression(*condition, element, depth);
            }
            StatementKind::TryFinally { body, finally } => {
                self.list(*body, element, depth);
                if let Some(finally) = parsed.statements.get(*finally) {
                    let relation = Relation::BlockEnd;
                    self.keyword_list(finally.span, &finally.kind, element, relation, depth);
                }
                self.relate_end(last, element);
            }
            StatementKind::TryExcept {
                body,
                handlers,
                default_handler,
            } => {
                self.list(*body, element, depth);
                let default_handler = default_handler.and_then(|id| parsed.statements.get(id));
                if handlers.is_empty() {
                    if let Some(handler) = default_handler {
                        let relation = Relation::BlockEnd;
                        self.keyword_list(handler.span, &handler.kind, element, relation, depth);
                    }
                } else if let Some(except) = self.keyword_behind(*body, span, &[Keyword::Except]) {
                    self.relate(except, element, Relation::BlockEnd);
                    let part = self.element(element, TokenSpan::new(except, span.end), false);
                    for handler in handlers {
                        self.relate(handler.span.start, part, Relation::Statement);
                        let on = self.element(part, handler.span, false);
                        self.header_keyword(handler.body, on);
                        self.branch(handler.body, on, depth);
                    }
                    if let Some(handler) = default_handler {
                        let relation = Relation::HandlerElse;
                        self.keyword_list(handler.span, &handler.kind, part, relation, depth);
                    }
                }
                // `except` without any handler.
                if let Some(except) = self.keyword_behind(*body, span, &[Keyword::Except]) {
                    self.relate(except, element, Relation::BlockEnd);
                }
                self.relate_end(last, element);
            }
            _ => self.anonymous_routines(span, element, depth),
        }
        None
    }

    fn relate_end(&mut self, end: Option<TokenIndex>, element: ElementId) {
        if let Some(end) = end {
            self.relate(end, element, Relation::BlockEnd);
        }
    }

    /// `then` or `do` in front of a branch.
    fn header_keyword(&mut self, branch: StatementId, element: ElementId) {
        if let Some(branch) = self.parsed.statements.get(branch)
            && let Some(keyword) = previous(branch.span.start)
            && matches!(self.keyword(keyword), Some(Keyword::Then | Keyword::Do))
        {
            self.relate(keyword, element, Relation::Then);
        }
    }

    fn branch_relation(&self, id: StatementId) -> Relation {
        let starts_block = self.parsed.statements.get(id).is_some_and(|statement| {
            matches!(
                self.keyword(statement.span.start),
                Some(Keyword::Begin | Keyword::Asm)
            )
        });
        if starts_block {
            Relation::BranchBlock
        } else {
            Relation::Branch
        }
    }

    fn branch(&mut self, id: StatementId, element: ElementId, depth: usize) {
        let relation = self.branch_relation(id);
        self.statement(id, element, Some(relation), true, depth);
    }

    /// The statements of `try` and `repeat`, which have no node of their own in the source.
    fn list(&mut self, id: StatementId, element: ElementId, depth: usize) {
        if let Some(statement) = self.parsed.statements.get(id)
            && let StatementKind::Compound(statements) = &statement.kind
        {
            self.statements(statements, element, depth);
        }
    }

    /// Statements behind `else`, `finally` or `except`, which they are indented from.
    fn keyword_list(
        &mut self,
        span: TokenSpan,
        kind: &StatementKind,
        parent: ElementId,
        relation: Relation,
        depth: usize,
    ) {
        let Some(keyword) = previous(span.start) else {
            return;
        };
        self.relate(keyword, parent, relation);
        let element = self.element(parent, TokenSpan::new(keyword, span.end), false);
        if let StatementKind::Compound(statements) = kind {
            self.statements(statements, element, depth);
        }
    }

    fn keyword_behind(
        &self,
        body: StatementId,
        outer: TokenSpan,
        keywords: &[Keyword],
    ) -> Option<TokenIndex> {
        let body = self.parsed.statements.get(body)?;
        (body.span.end.0..outer.end.0)
            .map(TokenIndex)
            .find(|index| {
                self.keyword(*index)
                    .is_some_and(|keyword| keywords.contains(&keyword))
            })
    }

    fn expression(&mut self, id: ExpressionId, element: ElementId, depth: usize) {
        if let Some(expression) = self.parsed.expressions.get(id) {
            self.anonymous_routines(expression.span, element, depth);
        }
    }

    fn anonymous_routines(&mut self, span: TokenSpan, parent: ElementId, depth: usize) {
        let mut position = span.start;
        let mut index = self
            .anonymous_routines
            .partition_point(|(routine, _)| routine.start < span.start);
        while let Some((routine, id)) = self.anonymous_routines.get(index).copied() {
            if routine.start >= span.end {
                break;
            }
            index += 1;
            // Those inside of another one are found with its statements.
            if routine.start < position {
                continue;
            }
            position = routine.end;
            let element = self.element(parent, routine, false);
            let parsed = self.parsed;
            if let Some(DeclarationKind::Procedure(procedure)) =
                parsed.declarations.get(id).map(|node| &node.kind)
                && let Some(body) = &procedure.body
            {
                self.routine_body(body, element, Scope::AnonymousRoutine, depth + 1);
            }
        }
    }

    fn finish(mut self) -> Vec<LineLayout> {
        let line_count = self.source.line_index.line_count();
        let mut lines = vec![LineLayout::Blank; line_count];
        self.other_lines(&mut lines);

        let innermost = self.innermost_elements();
        for (line, first) in self.first_tokens.iter().enumerate() {
            let Some(first) = first else {
                continue;
            };
            let layout = match self.relations.get(first) {
                Some((element, relation)) => self.anchor(*element).map(|anchor| LineLayout::Code {
                    anchor,
                    relation: *relation,
                }),
                None => innermost
                    .get(first)
                    .and_then(|element| self.anchor(*element))
                    .map(LineLayout::Continuation),
            };
            let layout = match layout {
                // A label or something else which starts an element of its own.
                Some(LineLayout::Continuation(Anchor::Line(anchor))) if anchor >= line => None,
                layout => layout,
            };
            if let Some(entry) = lines.get_mut(line) {
                *entry = layout.unwrap_or(LineLayout::Continuation(Anchor::Margin));
            }
        }
        self.fix_errors(&mut lines);
        lines
    }

    /// The smallest element around the first token of each line without a relation. An element does
    /// not count for its own first token.
    fn innermost_elements(&mut self) -> FxHashMap<TokenIndex, ElementId> {
        let mut order: Vec<ElementId> = (0..self.elements.len()).map(ElementId).collect();
        let span_of = |id: ElementId| {
            self.elements
                .get(id.0)
                .map_or(TokenSpan::new(TokenIndex(0), TokenIndex(0)), |element| {
                    element.span
                })
        };
        order.sort_by_key(|id| {
            let span = span_of(*id);
            (span.start, std::cmp::Reverse(span.end), id.0)
        });
        let mut result = FxHashMap::default();
        let mut open: Vec<ElementId> = Vec::new();
        let mut next = order.into_iter().peekable();
        for first in self.first_tokens.iter().flatten().copied() {
            while let Some(id) = next.next_if(|id| span_of(*id).start < first || *id == ROOT) {
                open.push(id);
            }
            while open.len() > 1 && open.last().is_some_and(|id| span_of(*id).end <= first) {
                open.pop();
            }
            let innermost = open
                .iter()
                .rev()
                .find(|id| span_of(**id).end > first)
                .copied()
                .unwrap_or(ROOT);
            result.insert(first, innermost);
        }
        result
    }

    /// Lines without code, or whose start belongs to a comment.
    fn other_lines(&self, lines: &mut [LineLayout]) {
        let index = &self.source.line_index;
        let parsed = self.parsed;
        for range in &parsed.inactive_ranges {
            if range.file != self.file {
                continue;
            }
            let layout = if has_multi_line_text(parsed.text(*range)) {
                LineLayout::Fixed
            } else {
                LineLayout::Inactive
            };
            // The last line belongs to the directive which ends the range.
            let first = index.line(range.start as usize);
            let last = index.line(range.end as usize);
            for line in first + 1..last {
                let is_blank = index.line_text(&self.source.text, line).trim().is_empty();
                if !is_blank && let Some(entry) = lines.get_mut(line) {
                    *entry = layout;
                }
            }
        }
        let comments = parsed.comments.iter().map(|comment| comment.range);
        let directives = parsed
            .directives
            .iter()
            .filter(|directive| directive.active)
            .map(|directive| directive.range);
        for range in comments.chain(directives) {
            if range.file != self.file {
                continue;
            }
            let first = index.line(range.start as usize);
            let last = index.line(range.end as usize);
            let before = self
                .source
                .text
                .get(index.line_start(first)..range.start as usize)
                .unwrap_or_default();
            if before.trim().is_empty()
                && let Some(entry) = lines.get_mut(first)
            {
                *entry = if last > first {
                    LineLayout::Fixed
                } else {
                    LineLayout::Comment
                };
            }
            for entry in lines.iter_mut().take(last + 1).skip(first + 1) {
                *entry = LineLayout::Fixed;
            }
        }
        for token in &parsed.tokens {
            if token.file == self.file && token.kind == TokenKind::String {
                let first = index.line(token.start as usize);
                let last = index.line(token.end as usize);
                for entry in lines.iter_mut().take(last + 1).skip(first + 1) {
                    *entry = LineLayout::Fixed;
                }
            }
        }
    }

    /// The structure around a syntax error is a guess, so nothing moves there.
    fn fix_errors(&mut self, lines: &mut [LineLayout]) {
        self.chunks.sort_unstable();
        self.chunks.dedup();
        let tokens: Vec<(u32, u32)> = self
            .parsed
            .tokens
            .iter()
            .zip(0..)
            .filter(|(token, _)| token.file == self.file)
            .map(|(token, index)| (token.end, index))
            .collect();
        for error in &self.parsed.errors {
            if error.kind != SyntaxErrorKind::Syntax || error.range.file != self.file {
                continue;
            }
            let token = tokens
                .get(tokens.partition_point(|(end, _)| *end <= error.range.start))
                .map_or(self.parsed.tokens.len() as u32, |(_, index)| *index);
            let position = self.chunks.partition_point(|chunk| chunk.0 <= token);
            // An error at the beginning often comes from what is missing in front of it.
            let first = position
                .checked_sub(1)
                .and_then(|index| Some((index, self.chunks.get(index)?)))
                .and_then(|(index, chunk)| {
                    if token.saturating_sub(chunk.0) <= 3 {
                        self.chunks.get(index.checked_sub(1)?)
                    } else {
                        Some(chunk)
                    }
                });
            let first_line = first.and_then(|first| self.line(*first)).unwrap_or(0);
            let end_line = self
                .chunks
                .get(position)
                .and_then(|end| self.line(*end))
                .unwrap_or(lines.len());
            for line in lines
                .iter_mut()
                .take(end_line)
                .skip(first_line)
                .filter(|line| !matches!(line, LineLayout::Blank | LineLayout::Fixed))
            {
                *line = LineLayout::Continuation(Anchor::Margin);
            }
        }
    }
}

/// The span of a list starts behind its keyword, so a `begin` there is the first statement.
fn is_list(parsed: &ParsedUnit, id: StatementId) -> bool {
    parsed
        .statements
        .get(id)
        .and_then(|statement| previous(statement.span.start))
        .and_then(|before| parsed.token(before))
        .is_some_and(|before| {
            matches!(
                before.kind,
                TokenKind::Keyword(Keyword::Initialization | Keyword::Finalization)
            )
        })
}

/// Whether a comment or string in skipped code extends over several lines.
fn has_multi_line_text(text: &str) -> bool {
    text.contains("'''")
        || text.lines().any(|line| {
            let is_open = |open: &str, close: &str| match (line.rfind(open), line.rfind(close)) {
                (Some(open), Some(close)) => open > close,
                (open, _) => open.is_some(),
            };
            is_open("{", "}") || is_open("(*", "*)")
        })
}

fn previous(index: TokenIndex) -> Option<TokenIndex> {
    index.0.checked_sub(1).map(TokenIndex)
}
