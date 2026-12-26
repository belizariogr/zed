//! Recursive descent parser for the preprocessed token stream.
//!
//! Files under edit are broken most of the time, so every construct has to survive missing pieces:
//! an error is reported once, then the parser stays silent until it is back at a statement or
//! declaration it understands.

mod declarations;
mod expressions;
mod statements;
mod types;

use std::path::Path;

use super::{
    ast::{
        Arena, CompilerMode, Declaration, DeclarationId, DeclarationKind, Expression, ExpressionId,
        ExpressionKind, List, ParseDepth, ParsedUnit, ProcedureDirective, QualifiedName, Section,
        Statement, StatementId, StatementKind, SwitchChange, SyntaxError, SyntaxErrorKind, TypeId,
        TypeKind, TypeNode, UnitKind, UsedUnit, UsesClause, UsesKind, Visibility,
    },
    name::{Name, names},
    preprocessor::TokenStream,
    token::{Keyword, Token, TokenIndex, TokenKind, TokenSpan},
};

/// Limits recursion, so that generated or malicious input can not overflow the stack.
const MAX_NESTING: u32 = 200;
const MAX_ERRORS: usize = 500;
/// Limits the search for something further on which decides how broken code is read.
const MAX_LOOKAHEAD: usize = 2000;

pub(super) fn parse(stream: TokenStream, path: &Path, depth: ParseDepth) -> ParsedUnit {
    let mut parser = Parser::new(stream);
    parser.is_cut_off = depth == ParseDepth::Interface
        && matches!(
            parser.stream.tokens.as_slice(),
            [.., last, _] if last.kind == TokenKind::Keyword(Keyword::Implementation)
        );
    let module = parser.module(path);
    parser.finish(module)
}

/// The kind of declaration list being parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    Interface,
    /// The implementation part of a unit, or the declarations of a program.
    Implementation,
    /// Between the header of a procedure and its `begin`.
    Local,
    /// Members of a class or record.
    Member,
    /// An include file on its own.
    Fragment,
}

struct Module {
    kind: UnitKind,
    name: Option<QualifiedName>,
    hints: Vec<ProcedureDirective>,
    interface: Option<Section>,
    implementation: Option<Section>,
}

struct Checkpoint {
    position: usize,
    declarations: usize,
    types: usize,
    expressions: usize,
    statements: usize,
    errors: usize,
    recovering: bool,
    last_error_position: Option<usize>,
}

struct Parser {
    stream: TokenStream,
    position: usize,
    /// Kind of the token at `position`.
    kind: TokenKind,
    /// Tokens from here on read as the end of the file. This keeps the parser from looking beyond
    /// the `implementation` keyword while it parses the interface, where it would find different
    /// tokens depending on the [`ParseDepth`].
    limit: usize,
    /// The token stream ends at the `implementation` keyword.
    is_cut_off: bool,

    errors: Vec<SyntaxError>,
    /// An error was reported and the parser did not reach the next statement or declaration yet.
    recovering: bool,
    last_error_position: Option<usize>,
    /// Set when the section is parsed a second time because of errors: indentation then decides
    /// where a class or procedure without `end` stops.
    indentation_recovery: bool,

    declarations: Arena<DeclarationId, Declaration>,
    types: Arena<TypeId, TypeNode>,
    expressions: Arena<ExpressionId, Expression>,
    statements: Arena<StatementId, Statement>,

    parent: Option<DeclarationId>,
    visibility: Visibility,
    nesting: u32,
    /// `(...)` in the value of a typed constant is an array or record.
    is_constant_value: bool,
    /// First token of the innermost statement.
    statement_start: Option<usize>,
    /// Column of the line on which the block of the current procedure starts.
    block_column: usize,
    open_repeats: u32,
    open_tries: u32,
    /// Work done by [`Self::split_greater_equal`].
    moved_tokens: u64,

    initialization: Option<StatementId>,
    finalization: Option<StatementId>,
}

impl Parser {
    fn new(stream: TokenStream) -> Self {
        let token_count = stream.tokens.len();
        let kind = stream
            .tokens
            .first()
            .map_or(TokenKind::EndOfFile, |token| token.kind);
        Self {
            stream,
            position: 0,
            kind,
            limit: token_count,
            is_cut_off: false,
            errors: Vec::new(),
            recovering: false,
            last_error_position: None,
            indentation_recovery: false,
            declarations: Arena::default(),
            types: Arena::default(),
            expressions: Arena::default(),
            statements: Arena::default(),
            parent: None,
            visibility: Visibility::default(),
            nesting: 0,
            is_constant_value: false,
            statement_start: None,
            block_column: 0,
            open_repeats: 0,
            open_tries: 0,
            moved_tokens: 0,
            initialization: None,
            finalization: None,
        }
    }

    fn finish(mut self, module: Module) -> ParsedUnit {
        let last_switches = self.switches_at(self.stream.tokens.len());

        let mut errors = std::mem::take(&mut self.stream.errors);
        if module.kind == UnitKind::Fragment {
            // Only the unit which includes the file knows how its content has to be read.
            errors.retain(|error| error.kind != SyntaxErrorKind::Syntax);
        } else {
            errors.append(&mut self.errors);
        }
        errors.sort_by_key(|error| (error.range.file, error.range.start));

        self.declarations.shrink_to_fit();
        self.types.shrink_to_fit();
        self.expressions.shrink_to_fit();
        self.statements.shrink_to_fit();
        let mut stream = self.stream;
        stream.tokens.shrink_to_fit();
        stream.comments.shrink_to_fit();
        stream.directives.shrink_to_fit();
        stream.inactive_ranges.shrink_to_fit();
        stream.switch_changes.shrink_to_fit();
        ParsedUnit {
            kind: module.kind,
            depth: if self.is_cut_off {
                ParseDepth::Interface
            } else {
                ParseDepth::Full
            },
            mode: last_switches.mode,
            switches: last_switches.switches,
            switch_changes: stream.switch_changes,
            files: stream.files,
            tokens: stream.tokens,
            comments: stream.comments,
            directives: stream.directives,
            inactive_ranges: stream.inactive_ranges,
            errors,
            name: module.name,
            hints: module.hints,
            interface: module.interface,
            implementation: module.implementation,
            initialization: self.initialization,
            finalization: self.finalization,
            declarations: self.declarations,
            types: self.types,
            expressions: self.expressions,
            statements: self.statements,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Tokens
    // -----------------------------------------------------------------------------------------

    fn index(&self) -> TokenIndex {
        TokenIndex(self.position as u32)
    }

    fn span_from(&self, start: usize) -> TokenSpan {
        TokenSpan::new(TokenIndex(start as u32), self.index())
    }

    fn token(&self) -> Option<&Token> {
        self.stream.tokens.get(self.position)
    }

    #[inline(always)]
    fn kind_at(&self, position: usize) -> TokenKind {
        if position >= self.limit {
            return TokenKind::EndOfFile;
        }
        self.stream
            .tokens
            .get(position)
            .map_or(TokenKind::EndOfFile, |token| token.kind)
    }

    #[inline(always)]
    fn next_kind(&self) -> TokenKind {
        self.kind_at(self.position + 1)
    }

    /// The identifier or keyword at a position.
    fn name_at(&self, position: usize) -> Name {
        if position >= self.limit {
            return Name::EMPTY;
        }
        self.stream
            .tokens
            .get(position)
            .map_or(Name::EMPTY, |token| token.name)
    }

    #[inline(always)]
    fn bump(&mut self) {
        if self.kind != TokenKind::EndOfFile {
            self.position += 1;
            self.kind = self.kind_at(self.position);
        }
    }

    fn move_to(&mut self, position: usize) {
        self.position = position;
        self.kind = self.kind_at(position);
    }

    fn set_limit(&mut self, limit: usize) {
        self.limit = limit;
        self.kind = self.kind_at(self.position);
    }

    fn at_keyword(&self, keyword: Keyword) -> bool {
        self.kind == TokenKind::Keyword(keyword)
    }

    fn eat(&mut self, kind: TokenKind) -> bool {
        let is_present = self.kind == kind;
        if is_present {
            self.bump();
        }
        is_present
    }

    fn eat_keyword(&mut self, keyword: Keyword) -> bool {
        self.eat(TokenKind::Keyword(keyword))
    }

    /// Whether the token is an identifier with a special meaning in some places. `&private` never
    /// has one.
    fn is_word(&self, position: usize, word: Name) -> bool {
        self.kind_at(position) == TokenKind::Identifier
            && self.name_at(position) == word
            && !self.is_escaped(position)
    }

    fn is_escaped(&self, position: usize) -> bool {
        self.text_at(position).starts_with('&')
    }

    fn at_word(&self, word: Name) -> bool {
        self.is_word(self.position, word)
    }

    fn eat_word(&mut self, word: Name) -> bool {
        let is_present = self.at_word(word);
        if is_present {
            self.bump();
        }
        is_present
    }

    fn text_at(&self, position: usize) -> &str {
        self.stream
            .tokens
            .get(position)
            .and_then(|token| {
                let file = self.stream.files.get(token.file.0 as usize)?;
                file.text.get(token.start as usize..token.end as usize)
            })
            .unwrap_or_default()
    }

    /// Nothing is between a token and the one in front of it.
    fn is_adjacent(&self, position: usize) -> bool {
        let previous = position
            .checked_sub(1)
            .and_then(|previous| self.stream.tokens.get(previous));
        match (previous, self.stream.tokens.get(position)) {
            (Some(previous), Some(token)) => {
                previous.file == token.file && previous.end == token.start && !token.from_macro
            }
            _ => false,
        }
    }

    /// Splits the `>=` of `TFoo<T>=class`.
    fn split_greater_equal(&mut self) {
        // Each split moves all tokens behind it.
        const MAX_MOVED_TOKENS: u64 = 10_000_000_000;
        let position = self.position;
        self.moved_tokens = self
            .moved_tokens
            .saturating_add(self.stream.tokens.len().saturating_sub(position) as u64);
        if self.moved_tokens > MAX_MOVED_TOKENS {
            return;
        }
        let Some(token) = self.stream.tokens.get_mut(position) else {
            return;
        };
        let mut second = *token;
        token.kind = TokenKind::Greater;
        if !token.from_macro {
            token.end = token.start + 1;
            second.start = token.end;
        }
        second.kind = TokenKind::Equal;
        self.stream.tokens.insert(position + 1, second);
        self.limit += 1;
        self.kind = TokenKind::Greater;

        let index = position as u32;
        let first_comment = self
            .stream
            .comments
            .partition_point(|comment| comment.next_token.0 <= index);
        for comment in self.stream.comments.iter_mut().skip(first_comment) {
            comment.next_token.0 += 1;
        }
        for change in &mut self.stream.switch_changes {
            if change.token.0 > index {
                change.token.0 += 1;
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Layout of the source text, consulted only for broken or ambiguous code
    // -----------------------------------------------------------------------------------------

    /// The source text in front of the token.
    fn text_before(&self, position: usize) -> &str {
        self.stream
            .tokens
            .get(position)
            .and_then(|token| {
                let file = self.stream.files.get(token.file.0 as usize)?;
                file.text.get(..token.start as usize)
            })
            .unwrap_or_default()
    }

    fn is_first_on_line(&self, position: usize) -> bool {
        let tokens = &self.stream.tokens;
        if let Some(token) = tokens.get(position)
            && token.from_macro
            && position > 0
            && tokens.get(position - 1).map(Token::range) == Some(token.range())
        {
            return false;
        }
        let indentation = |character: char| character <= ' ' || character == '\u{feff}';
        self.text_before(position)
            .chars()
            .rev()
            .take_while(|character| !matches!(character, '\n' | '\r'))
            .all(indentation)
    }

    /// Width of the indentation of the line which contains the token.
    fn line_indentation(&self, position: usize) -> usize {
        // Generated files can consist of one long line, and this is called for many tokens.
        const MAX_LINE_LENGTH: usize = 2000;
        let text = self.text_before(position).as_bytes();
        let text = text
            .get(text.len().saturating_sub(MAX_LINE_LENGTH)..)
            .unwrap_or_default();
        let line_start = text
            .iter()
            .rposition(|byte| matches!(byte, b'\n' | b'\r'))
            .map_or(0, |index| index + 1);
        let mut line = text.get(line_start..).unwrap_or_default();
        if let Some(rest) = line.strip_prefix("\u{feff}".as_bytes()) {
            line = rest;
        }
        let mut column = 0;
        for byte in line {
            match byte {
                b'\t' => column = (column / 8 + 1) * 8,
                b' ' => column += 1,
                _ => break,
            }
        }
        column
    }

    /// The token starts a line which is not indented deeper than `column`.
    fn is_outdented(&self, position: usize, column: usize) -> bool {
        self.is_first_on_line(position) && self.line_indentation(position) <= column
    }

    // -----------------------------------------------------------------------------------------
    // Errors
    // -----------------------------------------------------------------------------------------

    fn error(&mut self, message: impl FnOnce(&Self) -> String) {
        self.error_at(self.position, message);
    }

    fn error_at(&mut self, position: usize, message: impl FnOnce(&Self) -> String) {
        if self.recovering || self.last_error_position == Some(position) {
            self.recovering = true;
            return;
        }
        self.recovering = true;
        self.last_error_position = Some(position);
        if self.errors.len() >= MAX_ERRORS || self.is_explained_by_scanner(position) {
            return;
        }
        let Some(token) = self.stream.tokens.get(position) else {
            return;
        };
        if token.kind == TokenKind::EndOfFile && self.stream.is_truncated {
            return;
        }
        let range = token.range();
        let message = message(self);
        self.errors.push(SyntaxError {
            kind: SyntaxErrorKind::Syntax,
            range,
            message,
        });
    }

    /// The scanner has already complained about this token, or about the one in front of it, such
    /// as a string without its closing quote which may have swallowed anything.
    fn is_explained_by_scanner(&self, position: usize) -> bool {
        let previous = position.saturating_sub(1);
        self.stream
            .tokens
            .get(previous..=position)
            .unwrap_or_default()
            .iter()
            .any(|token| {
                self.stream.errors.iter().any(|error| {
                    error.kind == SyntaxErrorKind::Syntax
                        && error.range.file == token.file
                        && error.range.start >= token.start
                        && error.range.start < token.end.max(token.start + 1)
                })
            })
    }

    fn error_expected(&mut self, expected: &str) {
        self.error(|this| {
            format!(
                "Syntax error, \"{expected}\" expected but \"{}\" found",
                this.describe_current()
            )
        });
    }

    fn error_illegal_expression(&mut self) {
        self.error(|_| "Illegal expression".to_string());
    }

    fn describe_current(&self) -> String {
        // The end of the interface reads as the end of the file, see `limit`.
        let kind = self.token().map_or(self.kind, |token| token.kind);
        match kind {
            TokenKind::Identifier => {
                let is_macro = self.token().is_some_and(|token| token.from_macro);
                let text = if is_macro {
                    self.name_at(self.position).as_str()
                } else {
                    self.text_at(self.position)
                };
                format!("identifier {text}")
            }
            kind => describe(kind),
        }
    }

    fn expect(&mut self, kind: TokenKind) -> bool {
        if self.eat(kind) {
            return true;
        }
        self.error_expected(&describe(kind));
        false
    }

    fn expect_keyword(&mut self, keyword: Keyword) -> bool {
        self.expect(TokenKind::Keyword(keyword))
    }

    fn expect_identifier(&mut self) -> Option<(Name, usize)> {
        if self.kind == TokenKind::Identifier {
            let result = (self.name_at(self.position), self.position);
            self.bump();
            return Some(result);
        }
        self.error_expected("identifier");
        None
    }

    /// Has to be called at the start of each statement and declaration.
    fn synchronized(&mut self) {
        self.recovering = false;
    }

    // -----------------------------------------------------------------------------------------
    // Backtracking and nesting
    // -----------------------------------------------------------------------------------------

    fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            position: self.position,
            declarations: self.declarations.len(),
            types: self.types.len(),
            expressions: self.expressions.len(),
            statements: self.statements.len(),
            errors: self.errors.len(),
            recovering: self.recovering,
            last_error_position: self.last_error_position,
        }
    }

    fn rewind(&mut self, checkpoint: &Checkpoint) {
        self.move_to(checkpoint.position);
        self.declarations.truncate(checkpoint.declarations);
        self.types.truncate(checkpoint.types);
        self.expressions.truncate(checkpoint.expressions);
        self.statements.truncate(checkpoint.statements);
        self.errors.truncate(checkpoint.errors);
        self.recovering = checkpoint.recovering;
        self.last_error_position = checkpoint.last_error_position;
    }

    /// Returns false when the code is nested too deeply. Otherwise [`Self::leave`] has to follow.
    fn enter(&mut self) -> bool {
        if self.nesting >= MAX_NESTING {
            self.error(|_| "Too many nested levels".to_string());
            return false;
        }
        self.nesting += 1;
        true
    }

    fn leave(&mut self) {
        self.nesting -= 1;
    }

    /// The switches in effect at a token.
    fn switches_at(&self, position: usize) -> SwitchChange {
        let changes = &self.stream.switch_changes;
        let count = changes.partition_point(|change| change.token.0 as usize <= position);
        count
            .checked_sub(1)
            .and_then(|index| changes.get(index))
            .or(changes.first())
            .copied()
            .unwrap_or(SwitchChange {
                token: TokenIndex(0),
                mode: Default::default(),
                switches: Default::default(),
            })
    }

    // -----------------------------------------------------------------------------------------
    // Nodes
    // -----------------------------------------------------------------------------------------

    fn push_expression(&mut self, start: usize, kind: ExpressionKind) -> ExpressionId {
        let span = self.span_from(start);
        self.expressions.push(Expression { span, kind })
    }

    fn push_type(&mut self, start: usize, kind: TypeKind) -> TypeId {
        let span = self.span_from(start);
        self.types.push(TypeNode { span, kind })
    }

    fn push_statement(&mut self, start: usize, kind: StatementKind) -> StatementId {
        let span = self.span_from(start);
        self.statements.push(Statement { span, kind })
    }

    /// Reserves the id of a declaration in front of the ids of its children.
    fn push_declaration(
        &mut self,
        start: usize,
        name: Name,
        name_token: usize,
        kind: DeclarationKind,
    ) -> DeclarationId {
        let span = self.span_from(start);
        self.declarations.push(Declaration {
            name,
            name_token: TokenIndex(name_token as u32),
            span,
            parent: self.parent,
            visibility: self.visibility,
            attributes: List::default(),
            hints: List::default(),
            kind,
        })
    }

    /// Completes a declaration whose last token has just been consumed.
    fn finish_declaration(
        &mut self,
        id: DeclarationId,
        kind: DeclarationKind,
        attributes: List<ExpressionId>,
        hints: List<ProcedureDirective>,
    ) {
        let end = self.index();
        if let Some(declaration) = self.declarations.get_mut(id) {
            declaration.kind = kind;
            declaration.attributes = attributes;
            declaration.hints = hints;
            declaration.span.end = end;
        }
    }

    /// Runs `parse` for the children of a declaration.
    fn with_parent<R>(&mut self, id: DeclarationId, parse: impl FnOnce(&mut Self) -> R) -> R {
        let parent = self.parent.replace(id);
        let visibility = std::mem::take(&mut self.visibility);
        let result = parse(self);
        self.parent = parent;
        self.visibility = visibility;
        result
    }

    // -----------------------------------------------------------------------------------------
    // Modules
    // -----------------------------------------------------------------------------------------

    fn module(&mut self, path: &Path) -> Module {
        match self.kind {
            TokenKind::Keyword(Keyword::Unit) => self.unit(true),
            TokenKind::Keyword(Keyword::Program) => self.program(UnitKind::Program),
            TokenKind::Keyword(Keyword::Library) => self.program(UnitKind::Library),
            TokenKind::Identifier
                if self.at_word(names::PACKAGE) && self.next_kind() == TokenKind::Identifier =>
            {
                self.program(UnitKind::Package)
            }
            _ => {
                let extension = path
                    .extension()
                    .map(|extension| extension.to_string_lossy().to_ascii_lowercase());
                let is_source_file = matches!(
                    extension.as_deref(),
                    Some("pas" | "pp" | "p" | "lpr" | "dpr" | "lpk" | "dpk")
                );
                let has_implementation = self
                    .stream
                    .tokens
                    .iter()
                    .any(|token| token.kind == TokenKind::Keyword(Keyword::Implementation));
                if !is_source_file || self.kind == TokenKind::EndOfFile {
                    self.fragment()
                } else if has_implementation {
                    self.unit(false)
                } else {
                    self.program(UnitKind::Program)
                }
            }
        }
    }

    fn unit(&mut self, has_header: bool) -> Module {
        let implementation_position = self
            .stream
            .tokens
            .iter()
            .position(|token| token.kind == TokenKind::Keyword(Keyword::Implementation));
        if let Some(position) = implementation_position {
            self.set_limit(position);
        }

        let mut name = None;
        let mut hints = Vec::new();
        if has_header {
            self.bump();
            name = self.qualified_name();
            hints = self.hint_directives();
            self.expect_semicolon();
        }
        if !self.at_keyword(Keyword::Interface) {
            self.synchronized();
            self.error_expected("INTERFACE");
        }
        let interface = self.section(Scope::Interface);
        self.set_limit(self.stream.tokens.len());

        let implementation = if self.is_cut_off {
            None
        } else if self.at_keyword(Keyword::Implementation) {
            Some(self.section(Scope::Implementation))
        } else if self.at_end_of_interface_only_unit() {
            self.bump();
            self.expect(TokenKind::Dot);
            None
        } else {
            self.synchronized();
            self.error_expected("IMPLEMENTATION");
            self.at_unmarked_implementation()
                .then(|| self.section(Scope::Implementation))
        };
        Module {
            kind: UnitKind::Unit,
            name,
            hints,
            interface: Some(interface),
            implementation,
        }
    }

    fn program(&mut self, kind: UnitKind) -> Module {
        let mut name = None;
        let mut hints = Vec::new();
        let has_header = matches!(
            self.kind,
            TokenKind::Keyword(Keyword::Program | Keyword::Library)
        ) || kind == UnitKind::Package;
        if has_header {
            self.bump();
            name = self.qualified_name();
            if self.kind == TokenKind::LeftParen {
                self.skip_parentheses();
            }
            hints = self.hint_directives();
            self.expect_semicolon();
        }
        let implementation = Some(self.section(Scope::Implementation));
        Module {
            kind,
            name,
            hints,
            interface: None,
            implementation,
        }
    }

    fn fragment(&mut self) -> Module {
        let start = self.position;
        let mut section = self.empty_section(start);
        let mut statements = Vec::new();
        while self.kind != TokenKind::EndOfFile {
            let before = self.position;
            self.synchronized();
            if self.at_fragment_statement() {
                let statement = self.statement();
                statements.push(statement);
                self.eat(TokenKind::Semicolon);
            } else {
                self.declaration_list(Scope::Fragment, &mut section);
            }
            if self.position == before {
                self.bump();
            }
        }
        section.span = self.span_from(start);
        if !statements.is_empty() {
            let statement = self.push_statement(start, StatementKind::Compound(statements));
            self.initialization = Some(statement);
        }
        Module {
            kind: UnitKind::Fragment,
            name: None,
            hints: Vec::new(),
            interface: None,
            implementation: Some(section),
        }
    }

    fn empty_section(&self, start: usize) -> Section {
        Section {
            span: self.span_from(start),
            uses: Vec::new(),
            declarations: Vec::new(),
            exports: Vec::new(),
            export_arguments: Vec::new(),
        }
    }

    /// Parses a section, and once more with the help of its indentation when it has errors.
    fn section(&mut self, scope: Scope) -> Section {
        let checkpoint = self.checkpoint();
        let section = self.section_content(scope);
        let error_count = self.errors.len();
        if error_count == checkpoint.errors {
            return section;
        }
        self.rewind(&checkpoint);
        self.indentation_recovery = true;
        let section = self.section_content(scope);
        self.indentation_recovery = false;
        if self.errors.len() <= error_count {
            return section;
        }
        self.rewind(&checkpoint);
        self.section_content(scope)
    }

    fn section_content(&mut self, scope: Scope) -> Section {
        self.initialization = None;
        self.finalization = None;
        let start = self.position;
        if matches!(
            self.kind,
            TokenKind::Keyword(Keyword::Interface | Keyword::Implementation)
        ) {
            self.bump();
        }
        let mut section = self.empty_section(start);
        loop {
            self.declaration_list(scope, &mut section);
            section.span = self.span_from(start);
            self.synchronized();
            match self.kind {
                TokenKind::EndOfFile => {
                    if scope == Scope::Implementation {
                        // Both a unit and a program could go on with declarations here.
                        self.error_expected("BEGIN");
                    }
                    break;
                }
                TokenKind::Keyword(
                    Keyword::Begin | Keyword::Initialization | Keyword::Finalization,
                ) if scope == Scope::Implementation => {
                    if self.main_block() {
                        break;
                    }
                }
                TokenKind::Keyword(Keyword::Asm) if scope == Scope::Implementation => {
                    let statement = self.statement();
                    self.initialization = Some(statement);
                    if self.expect(TokenKind::Dot) {
                        break;
                    }
                }
                _ if scope == Scope::Interface
                    && (self.at_end_of_interface_only_unit()
                        || self.at_unmarked_implementation()) =>
                {
                    break;
                }
                TokenKind::Keyword(Keyword::End) if scope == Scope::Implementation => {
                    self.bump();
                    if self.expect(TokenKind::Dot) {
                        break;
                    }
                    self.eat(TokenKind::Semicolon);
                }
                _ => {
                    self.error_expected(if scope == Scope::Interface {
                        "IMPLEMENTATION"
                    } else {
                        "BEGIN"
                    });
                    let start = self.position;
                    // Go on in the section that was interrupted by the error.
                    while self.kind == TokenKind::Identifier
                        && !self.at_fragment_statement()
                        && !self.at_operator_declaration()
                        && self.sectionless_declaration(
                            self.position,
                            List::default(),
                            &mut section,
                        )
                    {}
                    if self.position == start {
                        self.bump();
                        self.skip_to_declaration();
                    }
                }
            }
        }
        section
    }

    /// Units of the Mac OS interfaces need no implementation.
    fn at_end_of_interface_only_unit(&self) -> bool {
        self.at_keyword(Keyword::End)
            && self.next_kind() == TokenKind::Dot
            && self.switches_at(self.position).mode == CompilerMode::MacPascal
    }

    /// `begin ... end.` or `initialization ... finalization ... end.`. Returns false when it turns
    /// out to be a stray block in the middle of the declarations.
    fn main_block(&mut self) -> bool {
        self.block_column = self.line_indentation(self.position);
        if self.at_keyword(Keyword::Begin) {
            let statement = self.statement();
            self.initialization = Some(statement);
        } else {
            if self.at_keyword(Keyword::Initialization) {
                self.bump();
                let statement = self.compound_from_list();
                self.initialization = Some(statement);
            }
            if self.at_keyword(Keyword::Finalization) {
                self.bump();
                let statement = self.compound_from_list();
                self.finalization = Some(statement);
            }
            self.expect_keyword(Keyword::End);
        }
        if self.expect(TokenKind::Dot) {
            return true;
        }
        self.eat(TokenKind::Semicolon);
        self.kind == TokenKind::EndOfFile
    }

    fn compound_from_list(&mut self) -> StatementId {
        let start = self.position;
        let statements = self.statement_list();
        self.push_statement(start, StatementKind::Compound(statements))
    }

    /// `Foo.Bar.Baz`
    fn qualified_name(&mut self) -> Option<QualifiedName> {
        let (_, first) = self.expect_identifier()?;
        let mut parts = vec![TokenIndex(first as u32)];
        while self.eat(TokenKind::Dot) {
            let is_keyword =
                matches!(self.kind, TokenKind::Keyword(_)) && self.is_adjacent(self.position);
            if self.kind != TokenKind::Identifier && !is_keyword {
                self.error_expected("identifier");
                break;
            }
            parts.push(self.index());
            self.bump();
        }
        Some(QualifiedName { parts })
    }

    fn uses_clause(&mut self, kind: UsesKind) -> UsesClause {
        let start = self.position;
        self.bump();
        let mut units = Vec::new();
        loop {
            let unit_start = self.position;
            let Some(name) = self.qualified_name() else {
                break;
            };
            let mut in_file = None;
            if self.eat_keyword(Keyword::In) {
                in_file = (self.kind == TokenKind::String).then(|| self.index());
                if !self.eat(TokenKind::String) {
                    self.error_expected("const string");
                }
            }
            units.push(UsedUnit {
                name,
                in_file,
                span: self.span_from(unit_start),
            });
            if self.eat(TokenKind::Comma) {
                continue;
            }
            if self.kind == TokenKind::Identifier && !self.at_declaration_in_uses() {
                self.error_expected(",");
                continue;
            }
            break;
        }
        self.expect_semicolon();
        UsesClause {
            kind,
            span: self.span_from(start),
            units,
        }
    }

    /// Whether the identifier behind a unit name belongs to something else, because the semicolon
    /// of the uses clause is missing.
    fn at_declaration_in_uses(&self) -> bool {
        self.at_word(names::OPERATOR)
            || self.at_word(names::GENERIC)
            || self.at_word(names::CONTAINS)
            || matches!(
                self.next_kind(),
                TokenKind::Colon
                    | TokenKind::Equal
                    | TokenKind::Assign
                    | TokenKind::LeftParen
                    | TokenKind::LeftBracket
            )
    }

    /// Skips from an opening parenthesis or bracket to the matching closing one.
    fn skip_parentheses(&mut self) {
        let mut level = 0usize;
        loop {
            match self.kind {
                TokenKind::LeftParen | TokenKind::LeftBracket => level += 1,
                TokenKind::RightParen | TokenKind::RightBracket => {
                    level = level.saturating_sub(1);
                    if level == 0 {
                        self.bump();
                        return;
                    }
                }
                TokenKind::Semicolon
                | TokenKind::EndOfFile
                | TokenKind::Keyword(Keyword::Begin | Keyword::End) => {
                    self.error_expected(")");
                    return;
                }
                _ => {}
            }
            self.bump();
        }
    }
}

/// The way the compiler names a token in its messages.
fn describe(kind: TokenKind) -> String {
    let text = match kind {
        TokenKind::Identifier => "identifier",
        TokenKind::Keyword(keyword) => return keyword.as_str().to_uppercase(),
        TokenKind::Integer => "ordinal const",
        TokenKind::Float => "const real",
        TokenKind::String => "const string",
        TokenKind::Plus => "+",
        TokenKind::Minus => "-",
        TokenKind::Star => "*",
        TokenKind::Slash => "/",
        TokenKind::Power => "**",
        TokenKind::Equal => "=",
        TokenKind::NotEqual => "<>",
        TokenKind::Less => "<",
        TokenKind::LessEqual => "<=",
        TokenKind::Greater => ">",
        TokenKind::GreaterEqual => ">=",
        TokenKind::SymmetricDifference => "><",
        TokenKind::ShiftLeft => "<<",
        TokenKind::ShiftRight => ">>",
        TokenKind::Assign => ":=",
        TokenKind::PlusAssign => "+=",
        TokenKind::MinusAssign => "-=",
        TokenKind::StarAssign => "*=",
        TokenKind::SlashAssign => "/=",
        TokenKind::LeftParen => "(",
        TokenKind::RightParen => ")",
        TokenKind::LeftBracket => "[",
        TokenKind::RightBracket => "]",
        TokenKind::Caret => "^",
        TokenKind::At => "@",
        TokenKind::Comma => ",",
        TokenKind::Colon => ":",
        TokenKind::Semicolon => ";",
        TokenKind::Dot => ".",
        TokenKind::DotDot => "..",
        TokenKind::Ellipsis => "...",
        TokenKind::AsmText => "assembler text",
        TokenKind::Unknown => "illegal character",
        TokenKind::EndOfFile => "end of file",
    };
    text.to_string()
}
