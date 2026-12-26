//! Formats sources with as few changes as possible: it corrects the indentation of lines, and on
//! request the blanks around operators and the case of keywords. Line breaks are the choice of the
//! author. The style is taken from the file, see [`super::layout`].
//!
//! Tokens and comments never change, which is checked before anything is returned.

use lsp_types::{
    DocumentFormattingParams, DocumentRangeFormattingParams, FormattingOptions, Range, TextEdit,
};

use super::{FeatureError, FeatureResult, FileView, layout::Layout};
use crate::{
    project::settings::{FormattingSettings, KeywordCase, Spacing},
    syntax::{
        ParsedUnit,
        ast::{DeclarationKind, ExpressionKind, ModeSwitches, StatementKind},
        lexer::{LexContext, LexItem, NameCache, Scanner},
        token::{FileIndex, Token, TokenIndex, TokenKind},
    },
    text::SourceText,
    workspace::Workspace,
};

pub fn format_document(
    workspace: &Workspace,
    params: &DocumentFormattingParams,
) -> FeatureResult<Vec<TextEdit>> {
    let Some(view) = FileView::new(workspace, &params.text_document.uri)? else {
        return Ok(Vec::new());
    };
    let settings = &workspace.model().settings.formatting;
    format(&view, &params.options, settings, None)
}

/// Only changes the lines in the range, but looks at the whole file to find out its style.
pub fn format_range(
    workspace: &Workspace,
    params: &DocumentRangeFormattingParams,
) -> FeatureResult<Vec<TextEdit>> {
    let Some(view) = FileView::new(workspace, &params.text_document.uri)? else {
        return Ok(Vec::new());
    };
    let settings = &workspace.model().settings.formatting;
    format(&view, &params.options, settings, Some(params.range))
}

fn format(
    view: &FileView,
    options: &FormattingOptions,
    settings: &FormattingSettings,
    range: Option<Range>,
) -> FeatureResult<Vec<TextEdit>> {
    let edits = edits_of_file(
        &view.parsed,
        view.file,
        &view.source,
        options,
        settings,
        range,
    );
    let nested_comments = view.parsed.switches.contains(ModeSwitches::NESTED_COMMENTS);
    let formatted = apply(&view.source.text, &edits);
    if !has_same_content(&view.source.text, &formatted, nested_comments) {
        log::error!("formatting would change {}", view.path.display());
        return Err(FeatureError::Failed(
            "The file can not be formatted without changing its content.".to_owned(),
        ));
    }
    Ok(edits
        .into_iter()
        .map(|edit| TextEdit::new(view.source.range(edit.start, edit.end), edit.text))
        .collect())
}

/// A replacement of bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

/// In the order of their positions and without overlaps.
pub fn edits_of_file(
    parsed: &ParsedUnit,
    file: FileIndex,
    source: &SourceText,
    options: &FormattingOptions,
    settings: &FormattingSettings,
    range: Option<Range>,
) -> Vec<Edit> {
    let lines = range.map_or(0..source.line_index.line_count(), |range| {
        // A selection that ends at the start of a line does not include that line.
        let is_empty_at_end = range.end.character == 0 && range.end.line > range.start.line;
        let end = range.end.line as usize + usize::from(!is_empty_at_end);
        range.start.line as usize..end.min(source.line_index.line_count())
    });
    let mut formatter = Formatter {
        parsed,
        file,
        source,
        edits: Vec::new(),
        lines,
    };
    formatter.indentation(
        options.tab_size.clamp(1, 16) as usize,
        options.insert_spaces,
    );
    if options.trim_trailing_whitespace == Some(true) {
        formatter.trailing_blanks();
    }
    if options.insert_final_newline == Some(true) {
        formatter.final_line_break();
    }
    if settings.spacing == Spacing::Normalize {
        formatter.spacing();
    }
    formatter.keyword_case(settings.keyword_case);
    let mut edits = formatter.edits;
    edits.sort_by_key(|edit| (edit.start, edit.end));
    // Trailing blanks of a line that only consists of them.
    edits.dedup_by(|second, first| second.start < first.end);
    edits
}

struct Formatter<'a> {
    parsed: &'a ParsedUnit,
    file: FileIndex,
    source: &'a SourceText,
    edits: Vec<Edit>,
    /// The lines which may be changed.
    lines: std::ops::Range<usize>,
}

/// What stands between two tokens on one line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gap {
    Keep,
    None,
    One,
}

impl Formatter<'_> {
    fn line_text(&self, line: usize) -> &str {
        self.source.line_index.line_text(&self.source.text, line)
    }

    fn indentation(&mut self, tab_size: usize, insert_spaces: bool) {
        let line_count = self.source.line_index.line_count();
        let blanks: Vec<&str> = (0..line_count)
            .map(|line| leading_blanks(self.line_text(line)))
            .collect();
        let columns: Vec<usize> = blanks
            .iter()
            .map(|blanks| blank_columns(blanks, tab_size))
            .collect();
        let layout = Layout::of_file(self.parsed, self.file, self.source);
        let lines = self.lines.clone();
        let indented = layout.indent(&columns, tab_size, |line| lines.contains(&line));

        let tab_lines = blanks
            .iter()
            .filter(|blanks| blanks.starts_with('\t'))
            .count();
        let space_lines = blanks
            .iter()
            .filter(|blanks| blanks.starts_with(' '))
            .count();
        let use_tabs = match tab_lines.cmp(&space_lines) {
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => !insert_spaces,
            std::cmp::Ordering::Greater => true,
        };
        let edits: Vec<Edit> = blanks
            .iter()
            .enumerate()
            .filter_map(|(line, blanks)| {
                let (old, new) = (*columns.get(line)?, *indented.get(line)?);
                if old == new {
                    return None;
                }
                let start = self.source.line_index.line_start(line);
                let text = if use_tabs {
                    "\t".repeat(new / tab_size) + &" ".repeat(new % tab_size)
                } else {
                    " ".repeat(new)
                };
                Some(Edit {
                    start,
                    end: start + blanks.len(),
                    text,
                })
            })
            .collect();
        self.edits.extend(edits);
    }

    /// Not those in comments and strings.
    fn trailing_blanks(&mut self) {
        let index = &self.source.line_index;
        let comments = self.parsed.comments.iter().map(|comment| comment.range);
        let directives = self
            .parsed
            .directives
            .iter()
            .map(|directive| directive.range);
        let strings = self
            .parsed
            .tokens
            .iter()
            .filter(|token| matches!(token.kind, TokenKind::String | TokenKind::AsmText))
            .map(Token::range);
        let mut protected: Vec<(u32, u32)> = comments
            .chain(directives)
            .chain(strings)
            .chain(self.parsed.inactive_ranges.iter().copied())
            .filter(|range| range.file == self.file)
            .map(|range| (range.start, range.end))
            .collect();
        protected.sort_unstable();
        let mut edits = Vec::new();
        let mut next = 0;
        // The end of everything protected that starts in front of the current line.
        let mut protected_end = 0;
        for line in self.lines.clone() {
            let text = self.line_text(line);
            let start = index.line_start(line);
            let length = text.trim_end_matches([' ', '\t']).len();
            while let Some((range_start, range_end)) = protected.get(next)
                && (*range_start as usize) < start + text.len()
            {
                protected_end = protected_end.max(*range_end as usize);
                next += 1;
            }
            if length < text.len() && protected_end <= start + length {
                edits.push(Edit {
                    start: start + length,
                    end: start + text.len(),
                    text: String::new(),
                });
            }
        }
        self.edits.extend(edits);
    }

    fn final_line_break(&mut self) {
        let text = &self.source.text;
        let is_included = self.lines.end == self.source.line_index.line_count();
        if is_included && !text.is_empty() && !text.ends_with(['\n', '\r']) {
            let line_break = if text.contains("\r\n") { "\r\n" } else { "\n" };
            self.edits.push(Edit {
                start: text.len(),
                end: text.len(),
                text: line_break.to_owned(),
            });
        }
    }

    /// Changes the gaps between tokens that are next to each other or one blank apart. Wider gaps
    /// are alignments.
    fn spacing(&mut self) {
        let gaps = self.gaps();
        let mut edits = Vec::new();
        for (index, pair) in self.parsed.tokens.windows(2).enumerate() {
            let [left, right] = pair else {
                continue;
            };
            if left.file != self.file
                || right.file != self.file
                || left.from_macro
                || right.from_macro
                || right.kind == TokenKind::EndOfFile
                || left.end > right.start
            {
                continue;
            }
            let between = self
                .source
                .text
                .get(left.end as usize..right.start as usize)
                .unwrap_or("?");
            let line = self.source.line_index.line(left.end as usize);
            let wanted = match (gaps.get(index), between) {
                (Some(Gap::None), " ") if !joins_dangerously(left.kind, right.kind) => "",
                (Some(Gap::One), "") => " ",
                _ => continue,
            };
            if self.lines.contains(&line) {
                edits.push(Edit {
                    start: left.end as usize,
                    end: right.start as usize,
                    text: wanted.to_owned(),
                });
            }
        }
        self.edits.extend(edits);
    }

    /// The gap behind each token.
    fn gaps(&self) -> Vec<Gap> {
        let parsed = self.parsed;
        let mut gaps = vec![Gap::Keep; parsed.tokens.len()];
        let mut behind = |index: TokenIndex, gap: Gap| {
            if let Some(entry) = gaps.get_mut(index.0 as usize) {
                *entry = gap;
            }
        };
        let before = |index: TokenIndex| TokenIndex(index.0.wrapping_sub(1));
        let kind = |index: TokenIndex| parsed.token(index).map(|token| token.kind);

        for (index, token) in parsed.tokens.iter().enumerate() {
            let index = TokenIndex(index as u32);
            match token.kind {
                TokenKind::Comma | TokenKind::Semicolon => {
                    behind(before(index), Gap::None);
                    behind(index, Gap::One);
                }
                TokenKind::Assign
                | TokenKind::PlusAssign
                | TokenKind::MinusAssign
                | TokenKind::StarAssign
                | TokenKind::SlashAssign => {
                    behind(before(index), Gap::One);
                    behind(index, Gap::One);
                }
                _ => {}
            }
        }
        for (index, token) in parsed.tokens.iter().enumerate() {
            let index = TokenIndex(index as u32);
            match token.kind {
                TokenKind::LeftParen | TokenKind::LeftBracket => behind(index, Gap::None),
                TokenKind::RightParen | TokenKind::RightBracket => {
                    behind(before(index), Gap::None);
                }
                _ => {}
            }
        }
        for (_, expression) in parsed.expressions.iter() {
            let ExpressionKind::Binary { left, right, .. } = &expression.kind else {
                continue;
            };
            let (Some(left), Some(right)) = (
                parsed.expressions.get(*left),
                parsed.expressions.get(*right),
            ) else {
                continue;
            };
            // `not in` and `is not` consist of two tokens.
            if left.span.end.0 + 1 == right.span.start.0 {
                behind(before(left.span.end), Gap::One);
                behind(left.span.end, Gap::One);
            }
        }
        let mut colon = |start: TokenIndex| {
            // Behind the names of a declaration.
            let position = (start.0..start.0.saturating_add(200))
                .map(TokenIndex)
                .find(|index| {
                    !matches!(
                        kind(*index),
                        Some(TokenKind::Comma | TokenKind::Identifier | TokenKind::Keyword(_))
                    )
                });
            if let Some(position) = position
                && kind(position) == Some(TokenKind::Colon)
            {
                behind(before(position), Gap::None);
                behind(position, Gap::One);
            }
        };
        for (_, declaration) in parsed.declarations.iter() {
            match &declaration.kind {
                DeclarationKind::Variable(_)
                | DeclarationKind::Parameter(_)
                | DeclarationKind::Constant(_) => colon(declaration.name_token),
                _ => {}
            }
        }
        for (_, declaration) in parsed.declarations.iter() {
            // The type of a function.
            if let DeclarationKind::Procedure(procedure) = &declaration.kind
                && let Some(result) = procedure.result.and_then(|id| parsed.types.get(id))
            {
                let position = before(result.span.start);
                if kind(position) == Some(TokenKind::Colon) {
                    behind(before(position), Gap::None);
                    behind(position, Gap::One);
                }
            }
            let assigns = match &declaration.kind {
                DeclarationKind::Type(node) => node
                    .definition
                    .and_then(|id| parsed.types.get(id))
                    .map(|node| node.span.start),
                DeclarationKind::Constant(node) => node
                    .value
                    .and_then(|id| parsed.expressions.get(id))
                    .map(|value| value.span.start),
                DeclarationKind::Variable(node) => node
                    .value
                    .and_then(|id| parsed.expressions.get(id))
                    .map(|value| value.span.start),
                _ => None,
            };
            if let Some(equal) = assigns.map(before)
                && kind(equal) == Some(TokenKind::Equal)
            {
                behind(before(equal), Gap::One);
                behind(equal, Gap::One);
            }
        }
        for (_, statement) in parsed.statements.iter() {
            if let StatementKind::Case { arms, .. } = &statement.kind {
                for arm in arms {
                    let last = arm
                        .labels
                        .last()
                        .and_then(|label| parsed.expressions.get(*label));
                    if let Some(position) = last.map(|label| label.span.end)
                        && kind(position) == Some(TokenKind::Colon)
                    {
                        behind(before(position), Gap::None);
                        behind(position, Gap::One);
                    }
                }
            }
        }
        gaps
    }

    fn keyword_case(&mut self, case: KeywordCase) {
        if case == KeywordCase::Preserve {
            return;
        }
        let mut edits = Vec::new();
        for token in &self.parsed.tokens {
            if token.file != self.file
                || token.from_macro
                || !matches!(token.kind, TokenKind::Keyword(_))
                || !self
                    .lines
                    .contains(&self.source.line_index.line(token.start as usize))
            {
                continue;
            }
            let text = self.parsed.text(token.range());
            let wanted = match case {
                KeywordCase::Lower => text.to_ascii_lowercase(),
                KeywordCase::Upper => text.to_ascii_uppercase(),
                KeywordCase::Preserve => continue,
            };
            if wanted != text {
                edits.push(Edit {
                    start: token.start as usize,
                    end: token.end as usize,
                    text: wanted,
                });
            }
        }
        self.edits.extend(edits);
    }
}

/// `( *` and `( .` would become a comment and a bracket.
fn joins_dangerously(left: TokenKind, right: TokenKind) -> bool {
    match left {
        TokenKind::LeftParen => !matches!(
            right,
            TokenKind::Identifier
                | TokenKind::Keyword(_)
                | TokenKind::Integer
                | TokenKind::String
                | TokenKind::LeftParen
                | TokenKind::RightParen
                | TokenKind::LeftBracket
                | TokenKind::At
                | TokenKind::Minus
        ),
        TokenKind::Dot | TokenKind::Star => true,
        _ => false,
    }
}

fn leading_blanks(line: &str) -> &str {
    let length = line.len() - line.trim_start_matches([' ', '\t']).len();
    line.get(..length).unwrap_or_default()
}

pub fn blank_columns(blanks: &str, tab_size: usize) -> usize {
    blanks.chars().fold(0, |column, character| match character {
        '\t' => (column / tab_size + 1) * tab_size,
        _ => column + 1,
    })
}

/// The edits have to be sorted.
pub fn apply(text: &str, edits: &[Edit]) -> String {
    let mut result = String::with_capacity(text.len() + edits.len() * 4);
    let mut position = 0;
    for edit in edits {
        result.push_str(text.get(position..edit.start).unwrap_or_default());
        result.push_str(&edit.text);
        position = edit.end;
    }
    result.push_str(text.get(position..).unwrap_or_default());
    result
}

/// Compares everything apart from blanks, line breaks and the case of keywords.
pub fn has_same_content(old: &str, new: &str, nested_comments: bool) -> bool {
    let context = LexContext {
        nested_comments,
        ..LexContext::default()
    };
    let mut names = NameCache::default();
    let mut old = Scanner::new(old, 0);
    let mut new = Scanner::new(new, 0);
    loop {
        let items = (old.next(&mut names, context), new.next(&mut names, context));
        let is_same = match items {
            (LexItem::EndOfFile, LexItem::EndOfFile) => return true,
            (LexItem::Token(left), LexItem::Token(right)) => {
                let (left_text, right_text) = (
                    old.slice(left.start, left.end),
                    new.slice(right.start, right.end),
                );
                left.kind == right.kind
                    && if matches!(left.kind, TokenKind::Keyword(_)) {
                        left_text.eq_ignore_ascii_case(right_text)
                    } else {
                        left_text == right_text
                    }
            }
            (
                LexItem::Comment { start, end, .. },
                LexItem::Comment {
                    start: new_start,
                    end: new_end,
                    ..
                },
            )
            | (
                LexItem::Directive { start, end, .. },
                LexItem::Directive {
                    start: new_start,
                    end: new_end,
                    ..
                },
            ) => old.slice(start, end) == new.slice(new_start, new_end),
            _ => false,
        };
        if !is_same {
            return false;
        }
    }
}

/// Applies edits which do not overlap.
pub fn apply_edits(source: &SourceText, edits: &[TextEdit]) -> String {
    let mut edits: Vec<Edit> = edits
        .iter()
        .map(|edit| Edit {
            start: source.offset(edit.range.start),
            end: source.offset(edit.range.end),
            text: edit.new_text.clone(),
        })
        .collect();
    edits.sort_by_key(|edit| (edit.start, edit.end));
    apply(&source.text, &edits)
}
