//! Writing generated code into a file: the style of the file and the blank lines around new code.

use std::{collections::HashMap, ops::Range};

use lsp_types::{
    DocumentChanges, Edit, OptionalVersionedTextDocumentIdentifier, TextDocumentEdit, TextEdit,
    WorkspaceEdit,
};

use super::{FeatureError, FeatureResult, FileView, uri_of_path};
use crate::{
    syntax::{
        ParsedUnit,
        ast::StatementKind,
        token::{FileIndex, Keyword, TokenIndex, TokenKind},
    },
    workspace::Workspace,
};

/// New lines are wrapped here where that is possible.
pub const MAX_LINE_LENGTH: usize = 80;

/// How the code of a file is written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeStyle {
    /// One step of indentation.
    pub indentation: String,
    /// The text for `:=`, with or without blanks.
    pub assignment: &'static str,
    /// The text for `=` in comparisons.
    pub equality: &'static str,
    /// Whether `var` stands on its own line in front of local variables.
    pub upper_case_keywords: bool,
}

impl CodeStyle {
    pub fn of(parsed: &ParsedUnit, file: FileIndex) -> Self {
        let text = parsed
            .files
            .get(file.0 as usize)
            .map_or("", |file| &*file.text);
        Self {
            indentation: indentation_step(parsed, file, text),
            assignment: if has_blanks_around(parsed, file, text, TokenKind::Assign) {
                " := "
            } else {
                ":="
            },
            equality: if has_blanks_around(parsed, file, text, TokenKind::Equal) {
                " = "
            } else {
                "="
            },
            upper_case_keywords: {
                let (upper, lower) = parsed
                    .tokens
                    .iter()
                    .filter(|token| {
                        token.file == file && matches!(token.kind, TokenKind::Keyword(_))
                    })
                    .take(400)
                    .fold((0, 0), |(upper, lower), token| {
                        let is_upper = !parsed
                            .text(token.range())
                            .contains(|character: char| character.is_ascii_lowercase());
                        (
                            upper + usize::from(is_upper),
                            lower + usize::from(!is_upper),
                        )
                    });
                upper > lower
            },
        }
    }

    /// `text` consists of lowercase reserved words and blanks.
    pub fn keyword(&self, text: &str) -> String {
        if self.upper_case_keywords {
            text.to_ascii_uppercase()
        } else {
            text.to_owned()
        }
    }
}

fn has_blanks_around(parsed: &ParsedUnit, file: FileIndex, text: &str, kind: TokenKind) -> bool {
    let bytes = text.as_bytes();
    let (spaced, dense) = parsed
        .tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| token.file == file && token.kind == kind && !token.from_macro)
        .filter(|(index, _)| {
            kind != TokenKind::Equal || is_comparison(parsed, TokenIndex(*index as u32))
        })
        .take(400)
        .fold((0, 0), |(spaced, dense), (_, token)| {
            let is_spaced = (token.start as usize)
                .checked_sub(1)
                .and_then(|index| bytes.get(index))
                .is_some_and(u8::is_ascii_whitespace);
            (
                spaced + usize::from(is_spaced),
                dense + usize::from(!is_spaced),
            )
        });
    spaced > dense
}

/// Whether an `=` is in a condition and not in a declaration.
fn is_comparison(parsed: &ParsedUnit, token: TokenIndex) -> bool {
    (0..token.0)
        .rev()
        .take(30)
        .find_map(|index| match parsed.token(TokenIndex(index))?.kind {
            TokenKind::Keyword(Keyword::If | Keyword::While | Keyword::Until) => Some(true),
            TokenKind::Semicolon | TokenKind::Keyword(Keyword::Const | Keyword::Type) => {
                Some(false)
            }
            _ => None,
        })
        .unwrap_or(false)
}

fn indentation_step(parsed: &ParsedUnit, file: FileIndex, text: &str) -> String {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for (_, statement) in parsed.statements.iter() {
        let StatementKind::Compound(children) = &statement.kind else {
            continue;
        };
        let (Some(block), Some(first)) = (
            parsed.token(statement.span.start),
            children
                .first()
                .and_then(|child| parsed.statements.get(*child))
                .and_then(|child| parsed.token(child.span.start)),
        ) else {
            continue;
        };
        if block.kind != TokenKind::Keyword(Keyword::Begin)
            || block.file != file
            || first.file != file
        {
            continue;
        }
        let outer = line_indentation(text, block.start);
        let (inner, is_first) = (
            line_indentation(text, first.start),
            is_first_in_line(text, first.start),
        );
        if is_first
            && line_start(text, first.start) != line_start(text, block.start)
            && let Some(step) = inner.strip_prefix(outer)
            && !step.is_empty()
        {
            *counts.entry(step).or_default() += 1;
        }
    }
    counts
        .into_iter()
        .max_by_key(|(step, count)| (*count, std::cmp::Reverse(step.len())))
        .map_or("  ", |(step, _)| step)
        .to_owned()
}

pub fn line_start(text: &str, offset: u32) -> u32 {
    text.get(..offset as usize)
        .and_then(|before| before.rfind('\n'))
        .map_or(0, |end| end as u32 + 1)
}

/// The end of the line without its line break.
pub fn line_end(text: &str, offset: u32) -> u32 {
    let rest = text.get(offset as usize..).unwrap_or_default();
    let length = rest.find(['\r', '\n']).unwrap_or(rest.len());
    offset + length as u32
}

pub fn line_indentation(text: &str, offset: u32) -> &str {
    let line = text
        .get(line_start(text, offset) as usize..)
        .unwrap_or_default();
    let length = line
        .find(|character| character != ' ' && character != '\t')
        .unwrap_or(line.len());
    line.get(..length).unwrap_or_default()
}

pub fn is_first_in_line(text: &str, offset: u32) -> bool {
    text.get(line_start(text, offset) as usize..offset as usize)
        .is_some_and(|before| before.trim().is_empty())
}

/// Behind what is left of the line, if that is only a comment or nothing.
pub fn behind_line_comment(text: &str, offset: u32) -> u32 {
    let end = line_end(text, offset);
    let rest = text
        .get(offset as usize..end as usize)
        .unwrap_or_default()
        .trim();
    let is_comment = rest.starts_with("//")
        || rest.starts_with('{')
            && !rest.starts_with("{$")
            && rest.find('}') == Some(rest.len() - 1);
    if rest.is_empty() {
        offset
    } else if is_comment {
        end
    } else {
        offset
    }
}

/// The least that has to stand between new code and what is around it. What is there already counts,
/// so that inserting something twice does not pile up blank lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Gap {
    None,
    Space,
    NewLine,
    EmptyLine,
}

impl Gap {
    fn line_breaks(self) -> usize {
        match self {
            Gap::None | Gap::Space => 0,
            Gap::NewLine => 1,
            Gap::EmptyLine => 2,
        }
    }
}

#[derive(Clone, Debug)]
struct Piece {
    range: Range<u32>,
    before: Gap,
    text: String,
    after: Gap,
}

/// Collects changes of one file. Line breaks in new text are `\n`, the edits have those of the file.
pub struct EditBuilder<'a> {
    text: &'a str,
    pieces: Vec<Piece>,
}

impl<'a> EditBuilder<'a> {
    pub fn new(text: &'a str) -> Self {
        Self {
            text,
            pieces: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    pub fn replace(&mut self, range: Range<u32>, text: impl Into<String>) {
        self.insert_between(range, Gap::None, text, Gap::None);
    }

    pub fn delete(&mut self, range: Range<u32>) {
        self.replace(range, String::new());
    }

    /// Of several insertions at one place the first one comes first.
    pub fn insert(&mut self, offset: u32, before: Gap, text: impl Into<String>, after: Gap) {
        self.insert_between(offset..offset, before, text, after);
    }

    pub fn insert_between(
        &mut self,
        range: Range<u32>,
        before: Gap,
        text: impl Into<String>,
        after: Gap,
    ) {
        self.pieces.push(Piece {
            range,
            before,
            text: text.into(),
            after,
        });
    }

    fn breaks_before(&self, offset: u32) -> usize {
        let before = self.text.get(..offset as usize).unwrap_or_default();
        let trimmed = before.trim_end();
        if trimmed.is_empty() {
            return usize::MAX;
        }
        before
            .get(trimmed.len()..)
            .map_or(0, |blanks| blanks.matches('\n').count())
    }

    fn breaks_behind(&self, offset: u32) -> usize {
        let behind = self.text.get(offset as usize..).unwrap_or_default();
        let trimmed = behind.trim_start();
        if trimmed.is_empty() {
            // The end of the file needs one line break, but no empty line.
            return if behind.contains('\n') { usize::MAX } else { 1 };
        }
        behind
            .get(..behind.len() - trimmed.len())
            .map_or(0, |blanks| blanks.matches('\n').count())
    }

    /// Non-overlapping replacements in source order, with `\n` for line breaks.
    fn replacements(&self) -> Vec<(Range<u32>, String)> {
        let mut pieces = self.pieces.clone();
        pieces.sort_by_key(|piece| (piece.range.start, piece.range.end));
        let mut result: Vec<(Range<u32>, String)> = Vec::new();
        let mut open_gap = Gap::None;
        for (index, piece) in pieces.iter().enumerate() {
            let joins_previous = result
                .last()
                .is_some_and(|(range, _)| range.end == piece.range.start && index > 0);
            let continues = pieces
                .get(index + 1)
                .is_some_and(|next| next.range.start == piece.range.end);
            let mut text = String::new();
            if joins_previous {
                push_gap(&mut text, open_gap.max(piece.before), 0);
            } else if !piece.text.is_empty() {
                let existing = self.breaks_before(piece.range.start);
                push_gap(&mut text, piece.before, existing);
            }
            text.push_str(&piece.text);
            if continues {
                open_gap = piece.after;
            } else if !piece.text.is_empty() {
                let existing = self.breaks_behind(piece.range.end);
                push_gap(&mut text, piece.after, existing);
            }
            match result.last_mut() {
                Some((range, previous)) if joins_previous => {
                    range.end = piece.range.end;
                    previous.push_str(&text);
                }
                _ => result.push((piece.range.clone(), text)),
            }
        }
        result
    }

    /// Where an offset is after the changes. Text inserted exactly there goes behind it.
    pub fn moved_offset(&self, offset: u32) -> u32 {
        let mut result = offset as i64;
        for (range, text) in self.replacements() {
            if range.end <= offset && range.start < offset {
                result +=
                    self.with_line_breaks(&text).len() as i64 - (range.end - range.start) as i64;
            }
        }
        result.max(0) as u32
    }

    /// The text after the changes.
    pub fn apply(&self) -> String {
        let mut result = String::new();
        let mut position = 0;
        for (range, text) in self.replacements() {
            result.push_str(
                self.text
                    .get(position..range.start as usize)
                    .unwrap_or_default(),
            );
            result.push_str(&self.with_line_breaks(&text));
            position = position.max(range.end as usize);
        }
        result.push_str(self.text.get(position..).unwrap_or_default());
        result
    }

    fn with_line_breaks(&self, text: &str) -> String {
        if uses_carriage_returns(self.text) {
            text.replace("\r\n", "\n").replace('\n', "\r\n")
        } else {
            text.to_owned()
        }
    }

    pub fn text_edits(&self, view: &FileView) -> Vec<TextEdit> {
        self.replacements()
            .into_iter()
            .filter(|(range, text)| {
                self.text.get(range.start as usize..range.end as usize) != Some(text.as_str())
            })
            .map(|(range, text)| TextEdit {
                range: view.source.range(range.start as usize, range.end as usize),
                new_text: self.with_line_breaks(&text),
            })
            .collect()
    }

    pub fn workspace_edit(
        &self,
        workspace: &Workspace,
        view: &FileView,
    ) -> FeatureResult<WorkspaceEdit> {
        workspace_edit(workspace, view, self.text_edits(view))
    }
}

/// Changes of one open document or file.
pub fn workspace_edit(
    workspace: &Workspace,
    view: &FileView,
    edits: Vec<TextEdit>,
) -> FeatureResult<WorkspaceEdit> {
    let uri = uri_of_path(&view.path)
        .ok_or_else(|| FeatureError::Failed(format!("no URI for {}", view.path.display())))?;
    let version = workspace
        .document(&view.path)
        .map(|document| document.version);
    Ok(WorkspaceEdit {
        document_changes: Some(DocumentChanges::Edits(vec![TextDocumentEdit {
            text_document: OptionalVersionedTextDocumentIdentifier { uri, version },
            edits: edits.into_iter().map(Edit::Plain).collect(),
        }])),
        ..WorkspaceEdit::default()
    })
}

pub fn uses_carriage_returns(text: &str) -> bool {
    text.find('\n')
        .and_then(|end| end.checked_sub(1))
        .and_then(|index| text.as_bytes().get(index))
        == Some(&b'\r')
}

fn push_gap(text: &mut String, gap: Gap, existing: usize) {
    if gap == Gap::Space {
        text.push(' ');
    }
    for _ in existing..gap.line_breaks() {
        text.push('\n');
    }
}

/// Adds the indentation to every line which is not empty.
pub fn indented(text: &str, indentation: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            result.push('\n');
        }
        if !line.trim().is_empty() {
            result.push_str(indentation);
            result.push_str(line);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gaps_count_what_is_there() {
        let text = "a;\n\nb;\nc;\n";
        let insert = |offset, before, after| {
            let mut builder = EditBuilder::new(text);
            builder.insert(offset, before, "x;", after);
            builder.apply()
        };
        assert_eq!(insert(2, Gap::NewLine, Gap::NewLine), "a;\nx;\n\nb;\nc;\n");
        assert_eq!(
            insert(4, Gap::EmptyLine, Gap::EmptyLine),
            "a;\n\nx;\n\nb;\nc;\n"
        );
        assert_eq!(
            insert(6, Gap::EmptyLine, Gap::EmptyLine),
            "a;\n\nb;\n\nx;\n\nc;\n"
        );
        assert_eq!(
            insert(0, Gap::EmptyLine, Gap::NewLine),
            "x;\na;\n\nb;\nc;\n"
        );
        assert_eq!(
            insert(10, Gap::EmptyLine, Gap::EmptyLine),
            "a;\n\nb;\nc;\n\nx;\n"
        );
    }

    #[test]
    fn insertions_at_one_place_share_their_gap() {
        let mut builder = EditBuilder::new("a;\r\nb;\r\n");
        builder.insert(2, Gap::EmptyLine, "x;", Gap::NewLine);
        builder.insert(2, Gap::EmptyLine, "y;", Gap::NewLine);
        assert_eq!(builder.apply(), "a;\r\n\r\nx;\r\n\r\ny;\r\nb;\r\n");
        assert_eq!(builder.moved_offset(2), 2);
        assert_eq!(builder.moved_offset(4), 4 + 12);
    }
}
