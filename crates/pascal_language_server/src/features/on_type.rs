//! Completes blocks when Enter is pressed behind `begin`, `try`, `case ... of` and the like, as
//! Lazarus does. The indentation of the lines is the business of the editor.
//!
//! A missing `end` is not where the parser reports an error: the `end` of the outer block closes
//! the inner one, and the error comes later. So the parser only tells that something is missing, and
//! the indentation of the lines behind the cursor tells whether it is this block.

use lsp_types::{DocumentOnTypeFormattingParams, FormattingOptions, Position, Range, TextEdit};

use super::{FeatureResult, FileView};
use crate::{
    syntax::{
        ParsedUnit,
        ast::{DeclarationKind, StatementId, StatementKind, SyntaxErrorKind},
        token::{FileIndex, Keyword, Token, TokenIndex, TokenKind},
    },
    text::SourceText,
    workspace::Workspace,
};

pub const TRIGGER_CHARACTERS: &[&str] = &["\n"];

/// Longer headers of classes are not recognized.
const MAXIMUM_HEADER_LENGTH: usize = 200;

pub fn on_type_formatting(
    workspace: &Workspace,
    params: &DocumentOnTypeFormattingParams,
) -> FeatureResult<Vec<TextEdit>> {
    if params.ch != "\n" {
        return Ok(Vec::new());
    }
    let document = &params.text_document_position;
    let Some(view) = FileView::new(workspace, &document.text_document.uri)? else {
        return Ok(Vec::new());
    };
    Ok(block_completion(
        &view.parsed,
        view.file,
        &view.source,
        document.position,
        &params.options,
    ))
}

/// The edits after Enter has been pressed in a file of a unit. `cursor` is in the new line.
pub fn block_completion(
    parsed: &ParsedUnit,
    file: FileIndex,
    source: &SourceText,
    cursor: Position,
    options: &FormattingOptions,
) -> Vec<TextEdit> {
    let tab_size = options.tab_size.clamp(1, 16) as usize;
    let completion = BlockCompletion {
        parsed,
        file,
        source,
        tab_size,
        indentation_unit: if options.insert_spaces {
            " ".repeat(tab_size)
        } else {
            "\t".to_owned()
        },
    };
    completion.complete(cursor).unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Block {
    /// `begin`, `asm`, `case`, `except` or `finally`
    Statements,
    /// The `begin` of a routine.
    Routine,
    /// The `begin` of a program or unit.
    Main,
    Try,
    Repeat,
    Case,
    /// A class, record, object or interface.
    Members,
}

struct BlockCompletion<'a> {
    parsed: &'a ParsedUnit,
    file: FileIndex,
    source: &'a SourceText,
    tab_size: usize,
    indentation_unit: String,
}

/// Where the block needs its end.
struct MissingEnd {
    /// The first token which does not belong to the block any more.
    next: TokenIndex,
    /// `finally` is missing, but `end` is there.
    has_end: bool,
}

impl BlockCompletion<'_> {
    fn complete(&self, cursor: Position) -> Option<Vec<TextEdit>> {
        let line = cursor.line as usize;
        // The rest of a line that was broken belongs to the block or not, nobody knows.
        if line == 0 || !self.line_text(line).trim().is_empty() {
            return None;
        }
        let opener = self.last_token_before(self.source.offset(cursor) as u32)?;
        let opener_line = self.line(self.token(opener)?);
        if opener_line + 1 != line {
            return None;
        }
        let parsed = self.parsed;
        let opener_start = self.token(opener)?.start;
        let is_broken = parsed.errors.iter().any(|error| {
            error.kind == SyntaxErrorKind::Syntax
                && error.range.file == self.file
                && error.range.end >= opener_start
        });
        if !is_broken {
            return None;
        }

        let block = self.block_of(opener)?;
        let anchor_line = self.anchor_line(opener, block);
        let outer = self.columns(anchor_line);
        let missing = match block {
            Block::Members => self.missing_end_of_members(opener, outer)?,
            _ => self.missing_end_of_statements(opener, outer, block)?,
        };

        let insertion_line = self.insertion_line(line, outer, missing.next);
        let mut closing = self.closing_text(block, opener, anchor_line, &missing);
        if block == Block::Routine && self.next_line(missing.next) == Some(insertion_line) {
            // Routines are separated by an empty line.
            closing.push('\n');
        }
        let mut edits = Vec::new();
        if anchor_line != opener_line {
            // The editor has only seen the last line of the condition.
            let wanted = self.indentation(anchor_line).to_owned() + &self.indentation_unit;
            let range = Range::new(Position::new(cursor.line, 0), cursor);
            edits.push(TextEdit::new(range, wanted));
        }
        let lines = &self.source.line_index;
        let text = &self.source.text;
        if insertion_line < lines.line_count() {
            let position = Position::new(insertion_line as u32, 0);
            edits.push(TextEdit::new(
                Range::new(position, position),
                closing + "\n",
            ));
        } else if insertion_line > line + 1 {
            let position = self.source.position(text.len());
            edits.push(TextEdit::new(
                Range::new(position, position),
                format!("\n{closing}"),
            ));
        } else {
            // An insertion at the cursor would take the cursor along.
            return None;
        }
        Some(edits)
    }

    fn token(&self, index: TokenIndex) -> Option<&Token> {
        self.parsed
            .token(index)
            .filter(|token| token.file == self.file)
    }

    fn keyword(&self, index: TokenIndex) -> Option<Keyword> {
        match self.parsed.token(index)?.kind {
            TokenKind::Keyword(keyword) => Some(keyword),
            _ => None,
        }
    }

    fn kind(&self, index: TokenIndex) -> Option<TokenKind> {
        self.parsed.token(index).map(|token| token.kind)
    }

    fn line(&self, token: &Token) -> usize {
        self.source.line_index.line(token.start as usize)
    }

    fn line_text(&self, line: usize) -> &str {
        let source = self.source;
        source.line_index.line_text(&source.text, line)
    }

    fn indentation(&self, line: usize) -> &str {
        let text = self.line_text(line);
        let length = text.len() - text.trim_start_matches([' ', '\t']).len();
        text.get(..length).unwrap_or_default()
    }

    fn columns(&self, line: usize) -> usize {
        columns(self.indentation(line), self.tab_size)
    }

    fn is_first_on_line(&self, token: &Token) -> bool {
        let source = self.source;
        let line_start = source.line_index.line_start(self.line(token));
        source
            .text
            .get(line_start..token.start as usize)
            .is_some_and(|before| before.trim().is_empty())
    }

    /// `None` inside of comments, where nothing is to be completed.
    fn last_token_before(&self, offset: u32) -> Option<TokenIndex> {
        let parsed = self.parsed;
        let is_in_comment = parsed.comments.iter().any(|comment| {
            comment.range.file == self.file
                && comment.range.start < offset
                && offset < comment.range.end
        });
        if is_in_comment {
            return None;
        }
        let next = parsed
            .tokens
            .iter()
            .position(|token| token.file == self.file && token.start >= offset)?;
        parsed
            .tokens
            .iter()
            .take(next)
            .rposition(|token| token.file == self.file && token.end <= offset)
            .map(|index| TokenIndex(index as u32))
    }

    fn previous(index: TokenIndex) -> Option<TokenIndex> {
        index.0.checked_sub(1).map(TokenIndex)
    }

    fn block_of(&self, opener: TokenIndex) -> Option<Block> {
        if self.is_type_header(opener) {
            return Some(Block::Members);
        }
        match self.keyword(opener)? {
            Keyword::Begin => {
                let parsed = self.parsed;
                let starts_with_opener = |id: StatementId| {
                    parsed
                        .statements
                        .get(id)
                        .is_some_and(|statement| statement.span.start == opener)
                };
                if parsed.initialization.is_some_and(starts_with_opener) {
                    return Some(Block::Main);
                }
                let is_body = parsed.declarations.iter().any(|(_, declaration)| {
                    matches!(&declaration.kind, DeclarationKind::Procedure(procedure)
                        if procedure
                            .body
                            .as_ref()
                            .is_some_and(|body| starts_with_opener(body.block)))
                });
                Some(if is_body {
                    Block::Routine
                } else {
                    Block::Statements
                })
            }
            Keyword::Asm | Keyword::Except | Keyword::Finally => Some(Block::Statements),
            Keyword::Try => Some(Block::Try),
            Keyword::Repeat => Some(Block::Repeat),
            Keyword::Of => self.case_statement(opener).map(|_| Block::Case),
            _ => None,
        }
    }

    /// The `case` of an `of`. Not for `array of` and the like, and not for the variant part of a
    /// record, which has no `end`.
    fn case_statement(&self, of: TokenIndex) -> Option<TokenIndex> {
        let mut index = of;
        while let Some(previous) = Self::previous(index) {
            index = previous;
            match self.kind(index) {
                Some(TokenKind::Keyword(Keyword::Case)) => {
                    let is_variant_part = matches!(
                        self.enclosing_block(index),
                        Some((
                            Keyword::Record | Keyword::Class | Keyword::Object | Keyword::Interface,
                            _
                        ))
                    );
                    return (!is_variant_part).then_some(index);
                }
                Some(
                    TokenKind::Semicolon
                    | TokenKind::Keyword(
                        Keyword::Array
                        | Keyword::Set
                        | Keyword::File
                        | Keyword::Class
                        | Keyword::Begin
                        | Keyword::End,
                    ),
                )
                | None => return None,
                _ => {}
            }
        }
        None
    }

    /// The keyword of the block around a token and its position. Goes back to it in the source, as
    /// the tree is not reliable when an `end` is missing.
    fn enclosing_block(&self, inner: TokenIndex) -> Option<(Keyword, TokenIndex)> {
        let mut depth = 0;
        let mut index = inner;
        while let Some(previous) = Self::previous(index) {
            index = previous;
            let Some(keyword) = self.keyword(index) else {
                continue;
            };
            match keyword {
                Keyword::End | Keyword::Until => depth += 1,
                // A variant part.
                Keyword::Case if depth == 0 && !self.starts_statement(index) => {}
                Keyword::Begin
                | Keyword::Asm
                | Keyword::Try
                | Keyword::Repeat
                | Keyword::Case
                | Keyword::Record => {
                    if depth == 0 {
                        return Some((keyword, index));
                    }
                    depth -= 1;
                }
                Keyword::Class | Keyword::Object | Keyword::Interface
                    if depth == 0 && self.starts_structure(index) =>
                {
                    return Some((keyword, index));
                }
                Keyword::Class | Keyword::Object | Keyword::Interface
                    if self.starts_structure(index) =>
                {
                    depth -= 1;
                }
                Keyword::Implementation => return None,
                _ => {}
            }
        }
        None
    }

    fn starts_statement(&self, index: TokenIndex) -> bool {
        let mut statements = self.parsed.statements.iter();
        statements.any(|(_, statement)| statement.span.start == index)
    }

    /// `= class`, but not `class of`, `class function` or a forward declaration.
    fn starts_structure(&self, index: TokenIndex) -> bool {
        let before = Self::previous(index).and_then(|previous| self.kind(previous));
        let behind = self.kind(TokenIndex(index.0 + 1));
        matches!(
            before,
            Some(TokenKind::Equal | TokenKind::Keyword(Keyword::Packed))
        ) && !matches!(
            behind,
            Some(TokenKind::Semicolon | TokenKind::Keyword(Keyword::Of))
        )
    }

    /// Whether the token is the last one of `Name = class(TParent, IInterface)` and the like.
    fn is_type_header(&self, last: TokenIndex) -> bool {
        let before = |index| Self::previous(index).and_then(|previous| self.kind(previous));
        if self.keyword(last) == Some(Keyword::Record) {
            return true;
        }
        if !matches!(
            self.kind(last),
            Some(
                TokenKind::Keyword(Keyword::Class | Keyword::Object | Keyword::Interface)
                    | TokenKind::Keyword(Keyword::DispInterface)
                    | TokenKind::RightParen
                    | TokenKind::RightBracket
                    | TokenKind::Identifier
                    | TokenKind::Greater
            )
        ) {
            return false;
        }
        let mut index = last;
        for _ in 0..MAXIMUM_HEADER_LENGTH {
            match self.kind(index) {
                Some(TokenKind::Keyword(
                    Keyword::Class
                    | Keyword::Object
                    | Keyword::Interface
                    | Keyword::DispInterface
                    | Keyword::Record
                    | Keyword::Type,
                )) if matches!(
                    before(index),
                    Some(TokenKind::Equal | TokenKind::Keyword(Keyword::Packed))
                ) =>
                {
                    return self.is_structure_header(index, last);
                }
                Some(
                    TokenKind::Semicolon | TokenKind::Equal | TokenKind::Keyword(Keyword::Begin),
                )
                | None => return false,
                _ => {}
            }
            match Self::previous(index) {
                Some(previous) => index = previous,
                None => return false,
            }
        }
        false
    }

    /// Checks what follows the keyword: `(...)`, `abstract`, `sealed`, `['guid']` and
    /// `helper (...) for Name`.
    fn is_structure_header(&self, keyword: TokenIndex, last: TokenIndex) -> bool {
        let mut depth = 0;
        let mut is_helper = false;
        for index in keyword.0 + 1..=last.0 {
            let index = TokenIndex(index);
            match self.kind(index) {
                Some(TokenKind::LeftParen | TokenKind::LeftBracket) => depth += 1,
                Some(TokenKind::RightParen | TokenKind::RightBracket) => depth -= 1,
                _ if depth > 0 => {}
                Some(TokenKind::Identifier) => {
                    let text = self.parsed.token_text(index).to_ascii_lowercase();
                    match text.as_str() {
                        "helper" => is_helper = true,
                        "abstract" | "sealed" => {}
                        _ if is_helper => {}
                        _ => return false,
                    }
                }
                Some(
                    TokenKind::Keyword(Keyword::For | Keyword::String)
                    | TokenKind::Dot
                    | TokenKind::Less
                    | TokenKind::Greater
                    | TokenKind::Comma,
                ) if is_helper => {}
                _ => return false,
            }
        }
        depth == 0 && (is_helper || self.keyword(keyword) != Some(Keyword::Type))
    }

    /// The line whose indentation the end gets: that of the opener, or of the statement when its
    /// condition is spread over several lines.
    fn anchor_line(&self, opener: TokenIndex, block: Block) -> usize {
        let line_of = |index| self.token(index).map(|token| self.line(token));
        let opener_line = line_of(opener).unwrap_or_default();
        if block == Block::Members {
            // The line with the name.
            let equal = (0..=opener.0)
                .rev()
                .take(MAXIMUM_HEADER_LENGTH)
                .map(TokenIndex)
                .find(|index| {
                    matches!(
                        self.kind(*index),
                        Some(TokenKind::Equal | TokenKind::Colon | TokenKind::Semicolon)
                    )
                });
            return equal
                .and_then(|equal| Self::previous(equal))
                .and_then(line_of)
                .unwrap_or(opener_line)
                .min(opener_line);
        }
        let parsed = self.parsed;
        if self
            .token(opener)
            .is_some_and(|token| self.is_first_on_line(token))
        {
            return opener_line;
        }
        let starts_with_opener = |id: StatementId| {
            parsed
                .statements
                .get(id)
                .is_some_and(|statement| statement.span.start == opener)
        };
        parsed
            .statements
            .iter()
            .find(|(_, statement)| match &statement.kind {
                StatementKind::If { then_branch, .. } => starts_with_opener(*then_branch),
                StatementKind::While { body, .. }
                | StatementKind::For { body, .. }
                | StatementKind::ForIn { body, .. }
                | StatementKind::With { body, .. } => starts_with_opener(*body),
                StatementKind::Case { selector, .. } => {
                    block == Block::Case
                        && parsed
                            .expressions
                            .get(*selector)
                            .is_some_and(|selector| selector.span.end == opener)
                }
                _ => false,
            })
            .and_then(|(_, statement)| line_of(statement.span.start))
            .unwrap_or(opener_line)
    }

    /// The tokens behind the opener in this file.
    fn tokens_behind(&self, opener: TokenIndex) -> impl Iterator<Item = (TokenIndex, &Token)> {
        self.parsed
            .tokens
            .iter()
            .enumerate()
            .skip(opener.0 as usize + 1)
            .filter(|(_, token)| token.file == self.file)
            .map(|(index, token)| (TokenIndex(index as u32), token))
    }

    fn missing_end_of_statements(
        &self,
        opener: TokenIndex,
        outer: usize,
        block: Block,
    ) -> Option<MissingEnd> {
        let missing = |next| {
            Some(MissingEnd {
                next,
                has_end: false,
            })
        };
        // Lines at the column of the block follow it, provided that the block itself is indented.
        // Otherwise its content may be at the same column.
        let start = match self.keyword(opener) {
            Some(Keyword::Of) => self.case_statement(opener)?,
            Some(Keyword::Finally | Keyword::Except) => self.enclosing_block(opener)?.1,
            _ => opener,
        };
        let is_indented = match block {
            Block::Routine | Block::Main => false,
            _ => self
                .enclosing_block(start)
                .and_then(|(_, parent)| self.token(parent))
                .is_some_and(|parent| self.columns(self.line(parent)) < outer),
        };
        let mut nested: Vec<(Keyword, usize)> = Vec::new();
        for (index, token) in self.tokens_behind(opener) {
            let TokenKind::Keyword(keyword) = token.kind else {
                if token.kind == TokenKind::EndOfFile {
                    return missing(index);
                }
                if self.is_first_on_line(token) {
                    let column = self.columns(self.line(token));
                    let is_content = block == Block::Case && self.is_case_label(index);
                    if column < outer
                        || (column == outer && is_indented && nested.is_empty() && !is_content)
                    {
                        return missing(index);
                    }
                }
                continue;
            };
            let is_first = self.is_first_on_line(token);
            let column = self.columns(self.line(token));
            if is_first && column < outer {
                return missing(index);
            }
            match keyword {
                Keyword::End | Keyword::Until => {
                    if is_first {
                        while nested.last().is_some_and(|(_, other)| *other > column) {
                            nested.pop();
                        }
                    }
                    if nested.pop().is_some() {
                        continue;
                    }
                    let closes_unit = keyword == Keyword::End
                        && self.kind(TokenIndex(index.0 + 1)) == Some(TokenKind::Dot);
                    if closes_unit && matches!(block, Block::Routine | Block::Statements) {
                        return missing(index);
                    }
                    return match (block, keyword) {
                        (Block::Repeat, Keyword::Until) => None,
                        (Block::Repeat, _) | (_, Keyword::Until) => missing(index),
                        (Block::Try, _) => Some(MissingEnd {
                            next: index,
                            has_end: true,
                        }),
                        _ => None,
                    };
                }
                Keyword::Finally | Keyword::Except if nested.is_empty() => {
                    return if block == Block::Try {
                        None
                    } else {
                        missing(index)
                    };
                }
                Keyword::Else
                    if nested.is_empty() && is_first && column == outer && block != Block::Case =>
                {
                    return missing(index);
                }
                Keyword::Begin
                | Keyword::Asm
                | Keyword::Try
                | Keyword::Repeat
                | Keyword::Case
                | Keyword::Record => {
                    // A routine is followed by the main block of the program.
                    let is_sibling =
                        is_indented || (block == Block::Routine && keyword == Keyword::Begin);
                    if nested.is_empty() && is_first && column == outer && is_sibling {
                        return missing(index);
                    }
                    nested.push((keyword, column));
                }
                Keyword::Procedure
                | Keyword::Function
                | Keyword::Constructor
                | Keyword::Destructor
                | Keyword::Var
                | Keyword::Type
                | Keyword::Const
                | Keyword::ResourceString
                | Keyword::Label
                | Keyword::Class
                | Keyword::Initialization
                | Keyword::Finalization
                    if is_first && column == outer =>
                {
                    return missing(index);
                }
                _ if is_first && column == outer && is_indented && nested.is_empty() => {
                    let is_label = block == Block::Case && self.is_case_label(index);
                    if !is_label && keyword != Keyword::Else {
                        return missing(index);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// `1, 2..3:` at the start of a line.
    fn is_case_label(&self, first: TokenIndex) -> bool {
        (first.0..first.0.saturating_add(100))
            .map(|index| self.kind(TokenIndex(index)))
            .take_while(|kind| {
                !matches!(
                    kind,
                    None | Some(TokenKind::Semicolon | TokenKind::Assign | TokenKind::EndOfFile)
                )
            })
            .any(|kind| kind == Some(TokenKind::Colon))
    }

    fn missing_end_of_members(&self, opener: TokenIndex, outer: usize) -> Option<MissingEnd> {
        let mut nested: usize = 0;
        for (index, token) in self.tokens_behind(opener) {
            let is_missing = Some(MissingEnd {
                next: index,
                has_end: false,
            });
            if token.kind == TokenKind::EndOfFile {
                return is_missing;
            }
            let is_first = self.is_first_on_line(token);
            let column = self.columns(self.line(token));
            if is_first && column < outer {
                return is_missing;
            }
            match token.kind {
                TokenKind::Keyword(Keyword::Record) => nested += 1,
                TokenKind::Keyword(Keyword::End) => {
                    if nested == 0 || (is_first && column == outer) {
                        return None;
                    }
                    nested -= 1;
                }
                TokenKind::LeftBracket => {}
                _ if is_first && column == outer => {
                    let text = self.parsed.token_text(index).to_ascii_lowercase();
                    let is_section = matches!(
                        text.as_str(),
                        "private"
                            | "protected"
                            | "public"
                            | "published"
                            | "strict"
                            | "automated"
                            | "case"
                    );
                    if !is_section {
                        return is_missing;
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn closing_text(
        &self,
        block: Block,
        opener: TokenIndex,
        anchor_line: usize,
        missing: &MissingEnd,
    ) -> String {
        let indentation = self.indentation(anchor_line);
        // The way the user writes keywords.
        let spelling = match self.keyword(opener) {
            Some(_) => self.parsed.token_text(opener),
            None => "",
        };
        let keyword = |word: &str| -> String {
            let mut letters = spelling.chars();
            let is_upper = |letter: Option<char>| letter.is_some_and(char::is_uppercase);
            match (is_upper(letters.next()), is_upper(letters.next())) {
                (true, true) => word.to_ascii_uppercase(),
                (true, false) if block != Block::Members => {
                    let mut word = word.to_owned();
                    if let Some(first) = word.get_mut(..1) {
                        first.make_ascii_uppercase();
                    }
                    word
                }
                _ => word.to_owned(),
            }
        };
        let next = self.kind(missing.next);
        let separator = match next {
            Some(TokenKind::EndOfFile) if block == Block::Main => ".",
            Some(
                TokenKind::Keyword(Keyword::Else)
                | TokenKind::RightParen
                | TokenKind::Comma
                | TokenKind::Semicolon,
            ) => "",
            _ => ";",
        };
        let end = format!("{indentation}{}{separator}", keyword("end"));
        match block {
            Block::Try if missing.has_end => format!("{indentation}{}", keyword("finally")),
            Block::Try => format!("{indentation}{}\n{end}", keyword("finally")),
            Block::Repeat => format!("{indentation}{} ;", keyword("until")),
            _ => end,
        }
    }

    fn next_line(&self, next: TokenIndex) -> Option<usize> {
        self.token(next)
            .filter(|next| next.kind != TokenKind::EndOfFile)
            .map(|next| self.line(next))
    }

    /// Behind the content of the block, to which comments belong if they are indented.
    fn insertion_line(&self, cursor_line: usize, outer: usize, next: TokenIndex) -> usize {
        let lines = &self.source.line_index;
        let last_line = self
            .parsed
            .tokens
            .get(..next.0 as usize)
            .unwrap_or_default()
            .iter()
            .rfind(|token| token.file == self.file)
            .map_or(0, |token| lines.line(token.end as usize))
            .max(cursor_line);
        let end = self.next_line(next).unwrap_or(lines.line_count());
        (last_line + 1..end)
            .rev()
            .find(|line| !self.line_text(*line).trim().is_empty() && self.columns(*line) > outer)
            .unwrap_or(last_line)
            + 1
    }
}

fn columns(indentation: &str, tab_size: usize) -> usize {
    indentation
        .chars()
        .fold(0, |column, character| match character {
            '\t' => (column / tab_size + 1) * tab_size,
            _ => column + 1,
        })
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::features::{
        formatting::apply_edits,
        test_support::{TestWorkspace, take_cursor},
    };

    /// Presses Enter at the `|` like the editor, whose indentation does not matter here.
    fn enter(text: &str) -> String {
        let (text, offset) = take_cursor(text);
        let line_start = text[..offset]
            .rfind('\n')
            .map_or(0, |position| position + 1);
        let indentation: String = text[line_start..]
            .chars()
            .take_while(|character| *character == ' ')
            .collect();
        let typed = format!("\n{indentation}  ");
        let typed_text = format!("{}{typed}{}", &text[..offset], &text[offset..]);
        let workspace = TestWorkspace::new(&[("main.pas", &typed_text)]);
        let source = workspace.view("main.pas").source;
        let params = DocumentOnTypeFormattingParams {
            text_document_position: workspace
                .position("main.pas", source.position(offset + typed.len())),
            ch: "\n".to_owned(),
            options: lsp_types::FormattingOptions {
                tab_size: 2,
                insert_spaces: true,
                ..lsp_types::FormattingOptions::default()
            },
        };
        let edits = on_type_formatting(&workspace.workspace, &params).unwrap();
        for edit in &edits {
            assert!(
                edit.range.start.line > source.position(offset).line,
                "the cursor must stay where it is"
            );
        }
        let result = apply_edits(&source, &edits);
        // Shows the line of the cursor without its blanks.
        result
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Without the empty line of the cursor.
    fn completed(text: &str) -> String {
        let (text, offset) = take_cursor(text);
        let line = text[..offset].matches('\n').count() + 1;
        let marked = format!("{}|{}", &text[..offset], &text[offset..]);
        let result = enter(&marked);
        let mut lines: Vec<&str> = result.split('\n').collect();
        assert_eq!(lines.remove(line), "");
        lines.join("\n")
    }

    fn unchanged(text: &str) {
        let (expected, _) = take_cursor(text);
        assert_eq!(completed(text), expected.trim_end());
    }

    /// The cases of `testcompleteblock.pas` in Lazarus.
    #[test]
    fn blocks_like_lazarus() {
        let cases = [
            ("begin\n  begin|\nend.", "begin\n  begin\n  end;\nend."),
            (
                "begin\n  while do begin|\nend.",
                "begin\n  while do begin\n  end;\nend.",
            ),
            (
                "begin\n  while do\n    begin|\nend.",
                "begin\n  while do\n    begin\n    end;\nend.",
            ),
            (
                "begin\n  begin|\n    writeln;\nend.",
                "begin\n  begin\n    writeln;\n  end;\nend.",
            ),
            (
                "begin\n  begin|\n  writeln;\nend.",
                "begin\n  begin\n  end;\n  writeln;\nend.",
            ),
            (
                "procedure a;\nbegin|\nbegin\nend.",
                "procedure a;\nbegin\nend;\n\nbegin\nend.",
            ),
            ("begin\n  repeat|\nend.", "begin\n  repeat\n  until ;\nend."),
            ("begin\n  case of|\nend.", "begin\n  case of\n  end;\nend."),
            (
                "begin\n  try|\nend.",
                "begin\n  try\n  finally\n  end;\nend.",
            ),
            (
                "begin\n  try\n  finally|\nend.",
                "begin\n  try\n  finally\n  end;\nend.",
            ),
            (
                "begin\n  try\n  except|\nend.",
                "begin\n  try\n  except\n  end;\nend.",
            ),
            ("begin\n  asm|\nend.", "begin\n  asm\n  end;\nend."),
            (
                "begin\n  if then begin|\nend.",
                "begin\n  if then begin\n  end;\nend.",
            ),
            (
                "begin\n  if then begin|\n  else\nend.",
                "begin\n  if then begin\n  end\n  else\nend.",
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(completed(text), expected);
        }
        unchanged("begin\n  try\n    if|\n  finally\n  end;\nend.");
        unchanged(indoc! {"
            begin
              if FindFirst(Dir + FileMask, faAnyFile, FileInfo) = 0 then begin
                repeat|
                  if (FileInfo.Name = '.')
                  then
                    continue;

                  if IsUnit(FileInfo.Name, false) then begin
                    List.Add(Dir + FileInfo.Name);
                  end else if (FileInfo.Attr and faDirectory) > 0 then begin
                    CollectUnits(Dir+);
                  end;
                until FindNext(FileInfo) <> 0;
              end;
              FindClose(FileInfo);
        "});
    }

    #[test]
    fn types() {
        let cases = [
            (
                "type\n  TFoo = class(TObject)|\n  TBar =",
                "type\n  TFoo = class(TObject)\n  end;\n  TBar =",
            ),
            (
                "unit a;\ninterface\ntype\n  TFoo = class|\n\nimplementation\nend.",
                "unit a;\ninterface\ntype\n  TFoo = class\n  end;\n\nimplementation\nend.",
            ),
            (
                "unit a;\ninterface\ntype\n  TFoo = packed record|\n  TBar = Integer;\nimplementation\nend.",
                "unit a;\ninterface\ntype\n  TFoo = packed record\n  end;\n  TBar = Integer;\nimplementation\nend.",
            ),
            (
                "unit a;\ninterface\ntype\n  IFoo = interface(IBar)\n    ['{A}']|\n\nvar\n  A: Byte;\nimplementation\nend.",
                "unit a;\ninterface\ntype\n  IFoo = interface(IBar)\n    ['{A}']\n  end;\n\nvar\n  A: Byte;\nimplementation\nend.",
            ),
            (
                "unit a;\ninterface\ntype\n  TFoo = class helper for TBar.TBaz|\nvar\n  A: Byte;\nimplementation\nend.",
                "unit a;\ninterface\ntype\n  TFoo = class helper for TBar.TBaz\n  end;\nvar\n  A: Byte;\nimplementation\nend.",
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(completed(text), expected);
        }
        unchanged("unit a;\ninterface|\ntype\nimplementation\nend.");
        unchanged(
            "unit a;\ninterface\ntype\n  TFoo = class|\n  private\n    A: Byte;\n  end;\n  x x\nimplementation\nend.",
        );
        unchanged(
            "unit a;\ninterface\ntype\n  TFoo = procedure of object|\n  x x\nimplementation\nend.",
        );
        unchanged("unit a;\ninterface\ntype\n  TFoo = array of|\n  x x\nimplementation\nend.");
        unchanged(
            "unit a;\ninterface\ntype\n  TFoo = record\n    case Integer of|\n  end;\n  x x\nimplementation\nend.",
        );
    }

    #[test]
    fn routines_and_programs() {
        assert_eq!(
            completed(
                "unit a;\nimplementation\nprocedure b;\nBegin|\nprocedure c;\nbegin\nend;\nend."
            ),
            "unit a;\nimplementation\nprocedure b;\nBegin\nEnd;\n\nprocedure c;\nbegin\nend;\nend."
        );
        assert_eq!(completed("program a;\nBEGIN|\n"), "program a;\nBEGIN\nEND.");
        assert_eq!(completed("program a;\nbegin|"), "program a;\nbegin");
        // Without an error nothing is missing, whatever the indentation says.
        unchanged("program a;\nbegin\n  if a then begin|\na;\nend;\nend.");
        // This `end` can only belong to `try`.
        assert_eq!(
            completed("program a;\nbegin\n  try|\n    b;\n  end;\nend."),
            "program a;\nbegin\n  try\n    b;\n  finally\n  end;\nend."
        );
    }

    #[test]
    fn conditions_on_several_lines() {
        assert_eq!(
            enter("program a;\nbegin\n  if a and\n     b then begin|\n  c;\nend."),
            "program a;\nbegin\n  if a and\n     b then begin\n\n  end;\n  c;\nend."
        );
    }

    #[test]
    fn labels_at_the_column_of_case() {
        assert_eq!(
            completed("program a;\nbegin\n  case b of|\n  1, 2: c;\n  d;\nend."),
            "program a;\nbegin\n  case b of\n  1, 2: c;\n  end;\n  d;\nend."
        );
    }
}
