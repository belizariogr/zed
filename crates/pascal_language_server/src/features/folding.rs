//! What can be folded. Unlike folding by indentation this keeps the last line of a block visible,
//! and knows sections, directives and comments.

use lsp_types::{FoldingRange, FoldingRangeKind, Uri};

use super::{FeatureResult, FileView};
use crate::{
    syntax::{
        ParsedUnit,
        ast::{
            Body, CommentKind, DeclarationId, DeclarationKind, Section, StatementId, StatementKind,
            StructureType, TypeKind,
        },
        token::{FileIndex, Keyword, Token, TokenIndex, TokenKind, TokenSpan},
    },
    text::SourceText,
    workspace::Workspace,
};

/// Lines which only contain an opening bracket and its content are not worth a fold.
const MINIMUM_BRACKET_LINES: usize = 2;

/// `lines_only` is for clients which can only fold whole lines.
pub fn folding_ranges(
    workspace: &Workspace,
    uri: &Uri,
    lines_only: bool,
) -> FeatureResult<Vec<FoldingRange>> {
    let Some(view) = FileView::new(workspace, uri)? else {
        return Ok(Vec::new());
    };
    let folds = folds_of_file(&view.parsed, view.file, &view.source);
    workspace.check_cancelled()?;
    Ok(folds
        .into_iter()
        .filter_map(|fold| fold.to_range(&view.source, lines_only))
        .collect())
}

/// The first line stays visible up to `start`, and what follows `end`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fold {
    start: usize,
    end: usize,
    kind: Option<FoldingRangeKind>,
}

impl Fold {
    fn to_range(&self, source: &SourceText, lines_only: bool) -> Option<FoldingRange> {
        let start = source.position(self.start);
        let end = source.position(self.end);
        let mut end_line = end.line;
        if lines_only {
            let line_start = source.line_index.line_start(end.line as usize);
            let before_end = source.text.get(line_start..self.end).unwrap_or_default();
            let has_more_on_line = source
                .line_index
                .line_text(&source.text, end.line as usize)
                .len()
                > before_end.len();
            if has_more_on_line {
                end_line = end_line.saturating_sub(1);
            }
            if end_line <= start.line {
                return None;
            }
        }
        Some(FoldingRange {
            start_line: start.line,
            start_character: (!lines_only).then_some(start.character),
            end_line,
            end_character: (!lines_only).then_some(end.character),
            kind: self.kind.clone(),
            collapsed_text: None,
        })
    }
}

fn folds_of_file(parsed: &ParsedUnit, file: FileIndex, source: &SourceText) -> Vec<Fold> {
    let mut collector = Collector {
        parsed,
        file,
        source,
        folds: Vec::new(),
    };
    collector.sections();
    collector.declarations();
    collector.types();
    collector.statements();
    collector.brackets();
    collector.comments();
    collector.directives();

    let mut folds = collector.folds;
    let line = |fold: &Fold| source.line_index.line(fold.start);
    // The editor shows one button per line, which belongs to the largest part.
    folds.sort_by_key(|fold| (line(fold), std::cmp::Reverse(fold.end)));
    folds.dedup_by_key(|fold| line(fold));
    folds
}

struct Collector<'a> {
    parsed: &'a ParsedUnit,
    file: FileIndex,
    source: &'a SourceText,
    folds: Vec<Fold>,
}

impl Collector<'_> {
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

    fn previous(index: TokenIndex) -> Option<TokenIndex> {
        index.0.checked_sub(1).map(TokenIndex)
    }

    /// The first of the keywords in the span. Only for spans which can not contain others of them.
    fn find_keyword(&self, span: TokenSpan, keywords: &[Keyword]) -> Option<TokenIndex> {
        (span.start.0..span.end.0).map(TokenIndex).find(|index| {
            self.keyword(*index)
                .is_some_and(|keyword| keywords.contains(&keyword))
        })
    }

    /// From the end of the line which contains `start`, so that a comment there remains visible.
    fn push(&mut self, start: usize, end: usize, kind: Option<FoldingRangeKind>) {
        let lines = &self.source.line_index;
        let line = lines.line(start);
        if lines.line(end) <= line {
            return;
        }
        let start =
            lines.line_start(line) + lines.line_text(&self.source.text, line).trim_end().len();
        self.folds.push(Fold { start, end, kind });
    }

    /// Between two tokens, both of which remain visible.
    fn push_between(&mut self, first: TokenIndex, last: TokenIndex) {
        if let (Some(first), Some(last)) = (self.token(first), self.token(last)) {
            let (start, end) = (first.start as usize, last.start as usize);
            self.push(start, end, None);
        }
    }

    /// Everything behind the line of the first token up to the end of the last one.
    fn push_through(&mut self, span: TokenSpan, kind: Option<FoldingRangeKind>) {
        let last = Self::previous(span.end).and_then(|last| self.token(last));
        if let (Some(first), Some(last)) = (self.token(span.start), last) {
            let (start, end) = (first.start as usize, last.end as usize);
            self.push(start, end, kind);
        }
    }

    fn sections(&mut self) {
        let parsed = self.parsed;
        for section in [&parsed.interface, &parsed.implementation]
            .into_iter()
            .flatten()
        {
            self.section(section);
        }
        for statement in [parsed.initialization, parsed.finalization]
            .into_iter()
            .flatten()
            .filter_map(|id| parsed.statements.get(id))
        {
            // The span starts behind `initialization`, but includes `begin`, which counts as a
            // statement.
            if let Some(keyword) = Self::previous(statement.span.start)
                && matches!(
                    self.keyword(keyword),
                    Some(Keyword::Initialization | Keyword::Finalization)
                )
            {
                self.push_through(TokenSpan::new(keyword, statement.span.end), None);
            }
        }
    }

    fn section(&mut self, section: &Section) {
        if matches!(
            self.keyword(section.span.start),
            Some(Keyword::Interface | Keyword::Implementation)
        ) {
            self.push_through(section.span, None);
        }
        for clause in &section.uses {
            let last = Self::previous(clause.span.end);
            let is_semicolon = |index| {
                self.token(index)
                    .is_some_and(|token| token.kind == TokenKind::Semicolon)
            };
            let end = match last {
                Some(last) if is_semicolon(last) => last,
                _ => clause.span.end,
            };
            self.push_through(
                TokenSpan::new(clause.span.start, end),
                Some(FoldingRangeKind::Imports),
            );
        }
        self.declaration_groups(&section.declarations);
    }

    /// `type`, `const`, `var`: everything up to the next keyword or routine.
    fn declaration_groups(&mut self, declarations: &[DeclarationId]) {
        let mut group: Option<TokenSpan> = None;
        for id in declarations {
            let Some(declaration) = self.parsed.declarations.get(*id) else {
                continue;
            };
            let keyword = Self::previous(declaration.span.start).filter(|index| {
                matches!(
                    self.keyword(*index),
                    Some(
                        Keyword::Type
                            | Keyword::Const
                            | Keyword::Var
                            | Keyword::ThreadVar
                            | Keyword::ResourceString
                    )
                )
            });
            let is_routine = matches!(
                declaration.kind,
                DeclarationKind::Procedure(_) | DeclarationKind::Property(_)
            );
            if let Some(keyword) = keyword {
                if let Some(group) = group {
                    self.push_through(group, None);
                }
                group = Some(TokenSpan::new(keyword, declaration.span.end));
            } else if is_routine {
                if let Some(group) = group.take() {
                    self.push_through(group, None);
                }
            } else if let Some(group) = &mut group {
                group.end = group.end.max(declaration.span.end);
            }
        }
        if let Some(group) = group {
            self.push_through(group, None);
        }
    }

    fn declarations(&mut self) {
        let parsed = self.parsed;
        for (_, declaration) in parsed.declarations.iter() {
            let DeclarationKind::Procedure(procedure) = &declaration.kind else {
                continue;
            };
            if let Some(body) = &procedure.body {
                self.routine(procedure.header_end, body);
            }
        }
    }

    fn routine(&mut self, header_end: TokenIndex, body: &Body) {
        self.declaration_groups(&body.declarations);
        let end = self
            .parsed
            .statements
            .get(body.block)
            .and_then(|block| Self::previous(block.span.end))
            .filter(|end| self.keyword(*end) == Some(Keyword::End));
        if let (Some(header), Some(end)) = (Self::previous(header_end), end) {
            self.push_between(header, end);
        }
    }

    fn types(&mut self) {
        let parsed = self.parsed;
        for (_, node) in parsed.types.iter() {
            if let TypeKind::Structure(structure) = &node.kind {
                self.structure(node.span, structure);
            }
        }
    }

    fn structure(&mut self, span: TokenSpan, structure: &StructureType) {
        let Some(end) = structure.end_token else {
            return;
        };
        let header_end = structure
            .ancestors
            .last()
            .copied()
            .or(structure.helper_for)
            .and_then(|id| self.parsed.types.get(id))
            .and_then(|node| Self::previous(node.span.end))
            .unwrap_or(span.start);
        self.push_between(header_end, end);
        for section in structure.sections.iter().filter(|section| section.explicit) {
            self.push_through(section.span, None);
        }
    }

    fn statements(&mut self) {
        let parsed = self.parsed;
        for (_, statement) in parsed.statements.iter() {
            let span = statement.span;
            let Some(last) = Self::previous(span.end) else {
                continue;
            };
            let end = Some(last).filter(|last| self.keyword(*last) == Some(Keyword::End));
            match &statement.kind {
                StatementKind::Compound(_) if self.keyword(span.start) == Some(Keyword::Begin) => {
                    if let Some(end) = end {
                        self.push_between(span.start, end);
                    }
                }
                StatementKind::Assembler => {
                    if let Some(end) = end {
                        self.push_between(span.start, end);
                    }
                }
                StatementKind::Case { selector, .. } => {
                    let selector_end = parsed
                        .expressions
                        .get(*selector)
                        .map_or(span.start, |selector| selector.span.end);
                    let of = self
                        .find_keyword(TokenSpan::new(selector_end, span.end), &[Keyword::Of])
                        .unwrap_or(span.start);
                    if let Some(end) = end {
                        self.push_between(of, end);
                    }
                }
                StatementKind::Repeat { body, .. } => {
                    if let Some(until) = self.keyword_behind(*body, span, &[Keyword::Until]) {
                        self.push_between(span.start, until);
                    }
                }
                StatementKind::TryFinally { body, .. } | StatementKind::TryExcept { body, .. } => {
                    let keywords = [Keyword::Finally, Keyword::Except];
                    if let Some(middle) = self.keyword_behind(*body, span, &keywords) {
                        self.push_between(span.start, middle);
                        if let Some(end) = end {
                            self.push_between(middle, end);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The keyword which ends the statements of `body`.
    fn keyword_behind(
        &self,
        body: StatementId,
        outer: TokenSpan,
        keywords: &[Keyword],
    ) -> Option<TokenIndex> {
        let body = self.parsed.statements.get(body)?;
        self.find_keyword(TokenSpan::new(body.span.end, outer.end), keywords)
    }

    /// Enumerations, constant arrays and long argument lists.
    fn brackets(&mut self) {
        let mut open = Vec::new();
        for (index, token) in self.parsed.tokens.iter().enumerate() {
            let index = TokenIndex(index as u32);
            match token.kind {
                TokenKind::LeftParen | TokenKind::LeftBracket => open.push(index),
                TokenKind::RightParen | TokenKind::RightBracket => {
                    let Some((start, start_token)) = open
                        .pop()
                        .and_then(|start| Some((start, self.token(start)?)))
                    else {
                        continue;
                    };
                    let line = |token: &Token| self.source.line_index.line(token.start as usize);
                    if token.file == self.file
                        && line(token) >= line(start_token) + MINIMUM_BRACKET_LINES
                    {
                        self.push_between(start, index);
                    }
                }
                // Whatever is still open in front of these is an error.
                TokenKind::Semicolon if open.len() > 200 => open.clear(),
                TokenKind::Keyword(
                    Keyword::Implementation | Keyword::Uses | Keyword::Type | Keyword::Finally,
                ) => open.clear(),
                _ => {}
            }
        }
    }

    fn comments(&mut self) {
        let parsed = self.parsed;
        let source = self.source;
        let lines = &source.line_index;
        // The first and last line of the current run of `//` comments, and its end.
        let mut run: Option<(usize, usize, usize)> = None;
        let mut regions = Vec::new();
        let file = self.file;
        for comment in parsed
            .comments
            .iter()
            .filter(|comment| comment.range.file == file)
        {
            let (start, end) = (comment.range.start as usize, comment.range.end as usize);
            let line = lines.line(start);
            if comment.kind == CommentKind::Line {
                let is_alone = source
                    .text
                    .get(lines.line_start(line)..start)
                    .is_some_and(|before| before.trim().is_empty());
                run = match run {
                    Some((first, last, _)) if is_alone && line == last + 1 => {
                        Some((first, line, end))
                    }
                    previous => {
                        self.comment_run(previous);
                        is_alone.then_some((line, line, end))
                    }
                };
                continue;
            }
            // `{%region}` of Lazarus is a comment for the compiler.
            let text = parsed.text(comment.range).to_ascii_lowercase();
            if text.starts_with("{%region") {
                regions.push(start);
            } else if text.starts_with("{%endregion") {
                if let Some(start) = regions.pop() {
                    self.push(start, end, Some(FoldingRangeKind::Region));
                }
            } else {
                let closing_length = match comment.kind {
                    CommentKind::Parenthesis if text.ends_with("*)") => 2,
                    CommentKind::Brace if text.ends_with('}') => 1,
                    _ => 0,
                };
                let end = end - closing_length;
                self.push(start, end, Some(FoldingRangeKind::Comment));
            }
        }
        self.comment_run(run);
    }

    fn comment_run(&mut self, run: Option<(usize, usize, usize)>) {
        if let Some((first, last, end)) = run
            && first < last
        {
            let start = self.source.line_index.line_start(first);
            self.push(start, end, Some(FoldingRangeKind::Comment));
        }
    }

    /// Conditional blocks, also those in skipped code, and `{$REGION}`.
    fn directives(&mut self) {
        let mut conditions = Vec::new();
        let mut regions = Vec::new();
        let parsed = self.parsed;
        let file = self.file;
        for directive in parsed
            .directives
            .iter()
            .filter(|directive| directive.range.file == file)
        {
            let start = directive.range.start as usize;
            match directive.name.as_str() {
                "ifdef" | "ifndef" | "ifopt" | "if" | "ifc" => conditions.push(start),
                "else" | "elseif" | "elifdef" | "elifndef" | "elsec" | "elifc" => {
                    if let Some(branch) = conditions.last_mut() {
                        let previous = std::mem::replace(branch, start);
                        self.push(previous, start, None);
                    }
                }
                "endif" | "ifend" | "endc" => {
                    if let Some(branch) = conditions.pop() {
                        self.push(branch, start, None);
                    }
                }
                "region" => regions.push(start),
                "endregion" => {
                    if let Some(region) = regions.pop() {
                        let end = directive.range.end as usize;
                        self.push(region, end, Some(FoldingRangeKind::Region));
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::features::test_support::TestWorkspace;

    /// The visible part of every fold.
    fn folds(text: &str) -> Vec<String> {
        let workspace = TestWorkspace::new(&[("main.pas", text)]);
        let source = workspace.view("main.pas").source;
        folding_ranges(&workspace.workspace, &workspace.uri("main.pas"), false)
            .unwrap()
            .into_iter()
            .map(|range| {
                let start = lsp_types::Position::new(
                    range.start_line,
                    range.start_character.unwrap_or_default(),
                );
                let end = lsp_types::Position::new(
                    range.end_line,
                    range.end_character.unwrap_or_default(),
                );
                let line = |line: u32| source.line_index.line_text(&source.text, line as usize);
                let before = line(start.line)
                    .get(..start.character as usize)
                    .unwrap_or_default();
                let after = line(end.line)
                    .get(end.character as usize..)
                    .unwrap_or_default();
                let kind = range
                    .kind
                    .map_or_else(String::new, |kind| format!(" {kind:?}"));
                format!("{}…{after}{kind}", before.trim_start())
            })
            .collect()
    }

    #[test]
    fn units() {
        let text = indoc! {"
            unit Main; // One
            // Two
            // Three
            interface
            uses
              Classes,
              SysUtils;
            {$REGION 'Types'}
            type
              TKind = (
                One,
                Two
              );
              TFoo = class(TBar,
                IFoo) // Foo
              private
                FFoo: Integer;
              public
                procedure Run;
              end;
              TBar = class;
            {$ENDREGION}
            var
              A,
              B: Integer;
            procedure Run(
              C: Integer);
            implementation
            {$IFDEF X}
            Skipped;
            {$ELSE}
            const C = 1;
              D = 2;
            {$ENDIF}
            procedure Run;
            var
              X: Integer;
              procedure Inner; begin
              end;
            begin // Start
            end;
            initialization
              Run;
            end.
        "};
        assert_eq!(
            folds(text),
            [
                "// Two… Comment",
                "interface…",
                "uses…; Imports",
                "{$REGION 'Types'}… Region",
                "type…",
                "TKind = (…);",
                "IFoo) // Foo…end;",
                "private…",
                "public…",
                "var…",
                "implementation…",
                "{$IFDEF X}…{$ELSE}",
                "{$ELSE}…{$ENDIF}",
                "const C = 1;…",
                "procedure Run;…end;",
                "var…",
                "procedure Inner; begin…end;",
                "begin // Start…end;",
                "initialization…",
            ]
        );
    }

    #[test]
    fn statements() {
        let text = indoc! {"
            program Main;
            begin
              if A then begin
                B;
              end else begin
                C;
              end;
              case A of
                1: begin
                  B;
                end;
              else
                C;
              end;
              repeat
                B;
              until C;
              try
                try
                  B;
                except
                  on E: Exception do
                    C;
                end;
              finally
              end;
              asm
                nop
              end;
              // A
              B; // B
              // C
              // D
              (* E
              *)
              {%region F}
              B;
              {%endregion}
            end.
        "};
        assert_eq!(
            folds(text),
            [
                "begin…end.",
                "if A then begin…end else begin",
                "end else begin…end;",
                "case A of…end;",
                "1: begin…end;",
                "repeat…until C;",
                "try…finally",
                "try…except",
                "except…end;",
                "finally…end;",
                "asm…end;",
                "// C… Comment",
                "(* E…*) Comment",
                "{%region F}… Region",
            ]
        );
    }

    #[test]
    fn whole_lines_and_broken_code() {
        let text =
            "program a;\nbegin\n  if b then begin\n    c;\n  end else begin d;\n  end;\nend.";
        let workspace = TestWorkspace::new(&[("a.pas", text)]);
        let ranges = folding_ranges(&workspace.workspace, &workspace.uri("a.pas"), true).unwrap();
        let lines: Vec<(u32, u32)> = ranges
            .iter()
            .map(|range| (range.start_line, range.end_line))
            .collect();
        assert_eq!(lines, [(1, 5), (2, 3)]);
        assert_eq!(
            folds("program a;\nbegin\n  try\n    begin\n    x(\n\n"),
            [""; 0]
        );
    }
}
