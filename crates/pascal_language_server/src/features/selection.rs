//! Growing the selection along the structure of the code.

use lsp_types::{Position, Range, SelectionRange, SelectionRangeParams};

use super::{FeatureResult, FileView};
use crate::{
    syntax::{
        ast::{DeclarationKind, ProcedureDirective, Section, StatementKind, TypeKind},
        token::{TokenIndex, TokenKind, TokenSpan},
    },
    workspace::Workspace,
};

pub fn selection_ranges(
    workspace: &Workspace,
    params: &SelectionRangeParams,
) -> FeatureResult<Vec<SelectionRange>> {
    let view = FileView::new(workspace, &params.text_document.uri)?;
    params
        .positions
        .iter()
        .map(|position| {
            workspace.check_cancelled()?;
            Ok(match &view {
                Some(view) => selection_range(view, *position),
                // The protocol demands an answer for every position.
                None => SelectionRange {
                    range: Range::new(*position, *position),
                    parent: None,
                },
            })
        })
        .collect()
}

fn selection_range(view: &FileView, position: Position) -> SelectionRange {
    let offset = view.offset(position);
    let mut ranges = enclosing_ranges(view, offset);
    ranges.push((0, view.source.text.len() as u32));
    ranges.retain(|(start, end)| *start <= offset && offset <= *end && start < end);
    ranges.sort_by_key(|(start, end)| end - start);

    let mut nested: Vec<(u32, u32)> = Vec::new();
    for (start, end) in ranges {
        // Neighbors which only touch the cursor do not contain each other.
        if nested
            .last()
            .is_none_or(|last| start <= last.0 && last.1 <= end && (start, end) != *last)
        {
            nested.push((start, end));
        }
    }
    nested
        .into_iter()
        .rev()
        .fold(None, |parent: Option<SelectionRange>, (start, end)| {
            Some(SelectionRange {
                range: view.source.range(start as usize, end as usize),
                parent: parent.map(Box::new),
            })
        })
        .unwrap_or_else(|| SelectionRange {
            range: Range::new(position, position),
            parent: None,
        })
}

/// All parts of the syntax tree around the offset, in no particular order.
fn enclosing_ranges(view: &FileView, offset: u32) -> Vec<(u32, u32)> {
    let mut collector = Collector {
        view,
        offset,
        ranges: Vec::new(),
    };
    collector.text();
    collector.tree();
    collector.brackets();
    collector.ranges
}

struct Collector<'a> {
    view: &'a FileView,
    offset: u32,
    ranges: Vec<(u32, u32)>,
}

impl Collector<'_> {
    fn push(&mut self, start: u32, end: u32) {
        if start <= self.offset && self.offset <= end {
            self.ranges.push((start, end));
        }
    }

    fn span(&mut self, span: TokenSpan) {
        // Cheap checks first: most nodes are somewhere else.
        let parsed = &self.view.parsed;
        let (Some(first), Some(last)) = (
            parsed.token(span.start),
            span.end
                .0
                .checked_sub(1)
                .and_then(|last| parsed.token(TokenIndex(last))),
        ) else {
            return;
        };
        let file = self.view.file;
        if (first.file == file && first.start > self.offset)
            || (last.file == file && last.end < self.offset)
        {
            return;
        }
        if let Some(range) = self.view.span_range(span) {
            self.push(range.start, range.end);
        }
    }

    /// Together with the semicolon behind it, which belongs to no statement.
    fn span_with_semicolon(&mut self, span: TokenSpan) {
        self.span(span);
        let is_semicolon = self
            .view
            .parsed
            .token(span.end)
            .is_some_and(|token| token.kind == TokenKind::Semicolon);
        if is_semicolon {
            self.span(TokenSpan::new(span.start, TokenIndex(span.end.0 + 1)));
        }
    }

    /// Words, strings and comments.
    fn text(&mut self) {
        let parsed = &self.view.parsed;
        let text = &self.view.source.text;
        for token in &parsed.tokens {
            if token.file != self.view.file || token.start > self.offset || self.offset > token.end
            {
                continue;
            }
            match token.kind {
                TokenKind::String => {
                    let content = text
                        .get(token.start as usize..token.end as usize)
                        .unwrap_or_default();
                    if content.len() >= 2 && content.starts_with('\'') && content.ends_with('\'') {
                        self.push(token.start + 1, token.end - 1);
                    }
                    self.word();
                }
                TokenKind::AsmText => self.word(),
                _ => {}
            }
            self.push(token.start, token.end);
        }
        for comment in &parsed.comments {
            let range = comment.range;
            if range.file == self.view.file
                && range.start <= self.offset
                && self.offset <= range.end
            {
                self.word();
                self.line_content();
                self.push(range.start, range.end);
            }
        }
        for directive in &parsed.directives {
            if directive.range.file == self.view.file {
                self.push(directive.argument.start, directive.argument.end);
                self.push(directive.range.start, directive.range.end);
            }
        }
    }

    /// The letters and digits around the cursor.
    fn word(&mut self) {
        let text = &self.view.source.text;
        let offset = self.offset as usize;
        let is_word = |character: &char| character.is_alphanumeric() || *character == '_';
        let (Some(before), Some(after)) = (text.get(..offset), text.get(offset..)) else {
            return;
        };
        let start: usize = before
            .chars()
            .rev()
            .take_while(is_word)
            .map(char::len_utf8)
            .sum();
        let end: usize = after.chars().take_while(is_word).map(char::len_utf8).sum();
        self.push(self.offset - start as u32, self.offset + end as u32);
    }

    fn line_content(&mut self) {
        let source = &self.view.source;
        let line = source.line_index.line(self.offset as usize);
        let content = source.line_index.line_text(&source.text, line);
        let start = source.line_index.line_start(line) + content.len() - content.trim_start().len();
        self.push(start as u32, (start + content.trim().len()) as u32);
    }

    fn tree(&mut self) {
        let parsed = self.view.parsed.clone();
        for (_, expression) in parsed.expressions.iter() {
            self.span(expression.span);
        }
        for (_, node) in parsed.types.iter() {
            self.span(node.span);
            match &node.kind {
                TypeKind::Structure(structure) => {
                    for section in &structure.sections {
                        self.span(section.span);
                    }
                    if let Some(end) = structure.end_token
                        && let Some(first) = structure.sections.first()
                    {
                        self.span(TokenSpan::new(first.span.start, end));
                    }
                    self.directives(&structure.directives);
                }
                TypeKind::Procedure(procedure) => self.directives(&procedure.directives),
                _ => {}
            }
        }
        for (_, statement) in parsed.statements.iter() {
            self.span(statement.span);
            match &statement.kind {
                StatementKind::Compound(statements) => {
                    for statement in statements {
                        if let Some(statement) = parsed.statements.get(*statement) {
                            self.span_with_semicolon(statement.span);
                        }
                    }
                    // What is between `begin` and `end`.
                    let mut spans = statements
                        .iter()
                        .filter_map(|id| Some(parsed.statements.get(*id)?.span));
                    if let Some(first) = spans.next() {
                        let mut end = spans.next_back().unwrap_or(first).end;
                        if parsed
                            .token(end)
                            .is_some_and(|token| token.kind == TokenKind::Semicolon)
                        {
                            end = TokenIndex(end.0 + 1);
                        }
                        self.span(TokenSpan::new(first.start, end));
                    }
                }
                StatementKind::Case { arms, .. } => {
                    for arm in arms {
                        self.span_with_semicolon(arm.span);
                    }
                }
                StatementKind::TryExcept { handlers, .. } => {
                    for handler in handlers {
                        self.span_with_semicolon(handler.span);
                    }
                }
                _ => {}
            }
        }
        for (_, declaration) in parsed.declarations.iter() {
            self.span_with_semicolon(declaration.span);
            self.directives(&declaration.hints);
            if let DeclarationKind::Procedure(procedure) = &declaration.kind {
                self.span(TokenSpan::new(declaration.span.start, procedure.header_end));
                self.directives(&procedure.directives);
            }
        }
        for section in [&parsed.interface, &parsed.implementation]
            .into_iter()
            .flatten()
        {
            self.section(section);
        }
    }

    fn directives(&mut self, directives: &[ProcedureDirective]) {
        for directive in directives {
            self.span(directive.span);
        }
    }

    fn section(&mut self, section: &Section) {
        self.span(section.span);
        for clause in &section.uses {
            self.span(clause.span);
            if let (Some(first), Some(last)) = (clause.units.first(), clause.units.last()) {
                self.span(TokenSpan::new(first.span.start, last.span.end));
            }
            for unit in &clause.units {
                self.span(unit.span);
            }
        }
        if let (Some(first), Some(last)) =
            (section.declarations.first(), section.declarations.last())
        {
            let declarations = &self.view.parsed.declarations;
            if let (Some(first), Some(last)) = (declarations.get(*first), declarations.get(*last)) {
                self.span(TokenSpan::new(first.span.start, last.span.end));
            }
        }
    }

    /// The content of brackets: all arguments of a call or all parameters.
    fn brackets(&mut self) {
        let view = self.view;
        let mut open: Vec<(u32, u32)> = Vec::new();
        for token in &view.parsed.tokens {
            if token.file != view.file {
                continue;
            }
            match token.kind {
                TokenKind::LeftParen | TokenKind::LeftBracket => {
                    if token.start > self.offset {
                        break;
                    }
                    open.push((token.start, token.end));
                }
                TokenKind::RightParen | TokenKind::RightBracket => {
                    if let Some((start, content_start)) = open.pop() {
                        self.push(content_start, token.start);
                        self.push(start, token.end);
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::features::test_support::{
        TestWorkspace, no_partial_results, no_progress, take_cursor,
    };

    fn selections(text: &str) -> Vec<String> {
        let (text, offset) = take_cursor(text);
        let workspace = TestWorkspace::new(&[("main.pas", &text)]);
        let source = workspace.view("main.pas").source;
        let ranges = selection_ranges(
            &workspace.workspace,
            &SelectionRangeParams {
                text_document: workspace.document("main.pas"),
                positions: vec![source.position(offset)],
                work_done_progress_params: no_progress(),
                partial_result_params: no_partial_results(),
            },
        )
        .unwrap();
        let mut result = Vec::new();
        let mut next = ranges.into_iter().next().map(Box::new);
        while let Some(selection) = next {
            let range = source.offset(selection.range.start)..source.offset(selection.range.end);
            result.push(source.text[range].to_owned());
            next = selection.parent;
        }
        result
    }

    #[test]
    fn grows_through_statements() {
        assert_eq!(
            selections("program a; begin if x then begin Foo(b, c.d|d + 1); y; end; end."),
            [
                "dd",
                "c.dd",
                "c.dd + 1",
                "b, c.dd + 1",
                "(b, c.dd + 1)",
                "Foo(b, c.dd + 1)",
                "Foo(b, c.dd + 1);",
                "Foo(b, c.dd + 1); y;",
                "begin Foo(b, c.dd + 1); y; end",
                "if x then begin Foo(b, c.dd + 1); y; end",
                "if x then begin Foo(b, c.dd + 1); y; end;",
                "begin if x then begin Foo(b, c.dd + 1); y; end; end",
                "program a; begin if x then begin Foo(b, c.dd + 1); y; end; end.",
            ]
        );
    }

    #[test]
    fn grows_through_declarations() {
        assert_eq!(
            selections(
                "unit a; interface type TFoo = class private a, b|b: Byte; end; implementation end."
            ),
            [
                "bb",
                "bb: Byte;",
                "a, bb: Byte;",
                "private a, bb: Byte;",
                "class private a, bb: Byte; end",
                "TFoo = class private a, bb: Byte; end;",
                "interface type TFoo = class private a, bb: Byte; end;",
                "unit a; interface type TFoo = class private a, bb: Byte; end; implementation end.",
            ]
        );
    }

    #[test]
    fn grows_through_text() {
        assert_eq!(
            selections("unit a; // one tw|o\ninterface"),
            [
                "two",
                "// one two",
                "unit a; // one two",
                "unit a; // one two\ninterface",
            ]
        );
        assert_eq!(selections("x := 'a b|c'")[..3], ["bc", "a bc", "'a bc'"]);
        assert_eq!(selections("|"), [""]);
    }
}
