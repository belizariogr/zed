//! What can be written at a position. The tokens in front of the position decide, since the code
//! behind them is being written and may not parse. The syntax tree only tells what is around it.

use std::ops::Range;

use crate::{
    features::FileView,
    syntax::{
        Name, ParsedUnit,
        ast::{
            CommentKind, DeclarationId, DeclarationKind, StatementId, StatementKind, TypeId,
            TypeKind, VariableKind,
        },
        names,
        token::{FileIndex, Keyword, Token, TokenIndex, TokenKind, TokenSpan},
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Accessor {
    Read,
    Write,
    Stored,
    Default,
    Index,
    Implements,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TypeUse {
    /// Behind a colon and in generic arguments.
    Any,
    /// Behind `TFoo =`, where keywords can start a new type.
    Definition,
    /// `class(|)`
    Heritage,
    /// Behind `is` and `as`.
    ClassTest,
    /// `array[|]`: also constants.
    Index,
    /// Behind `on`.
    Exception,
    /// `implements |`
    #[allow(dead_code)]
    Interface,
    /// `helper for |`
    Extended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContextKind {
    /// A comment, a string, a number, or the name of something new.
    Nothing,
    /// The byte offset behind `{$`.
    Directive(u32),
    /// Behind `unit`, `program`, ...
    SourceName,
    /// The first part of the unit's name.
    UsedUnit(TokenIndex),
    /// Behind a name in a `uses` clause.
    UsedFile,
    /// Behind a dot. The flag tells that a type is wanted.
    Member {
        is_type: bool,
    },
    /// `procedure TFoo.|`, with the token of the keyword.
    MethodOfClass(TokenIndex),
    /// Behind `procedure`, `function`, ..., with the token of the keyword.
    RoutineName(TokenIndex),
    /// Between the members of a structure.
    MemberStart,
    /// Behind `class` between the members of a structure, or in front of a method's body.
    ClassMember,
    /// Behind `strict`.
    StrictVisibility,
    PropertyName,
    PropertySpecifier(DeclarationId),
    Accessor(DeclarationId, Accessor),
    /// Behind the semicolon of a routine's header.
    RoutineDirective(DeclarationId),
    Type(TypeUse),
    /// Behind `packed`, `reference to`, `array`, ...: only words of the language, which are given.
    Words(&'static [&'static str]),
    ParameterStart,
    DeclarationStart,
    Expression,
    /// The name of a field or a value in a constant: `(X: 1; |`.
    FieldOrValue,
    Statement,
    /// Behind an operand. The flag tells that this is on a new line, where a semicolon may be
    /// missing.
    Operator {
        is_new_line: bool,
    },
    CaseLabel(StatementId),
    Label,
    Inherited,
    Address,
    /// `procedure IFoo.Bar = |`
    ResolutionTarget,
}

pub(super) struct Context<'a> {
    pub tree: &'a ParsedUnit,
    pub text: &'a str,
    pub file: FileIndex,
    /// The word around the position, in bytes. Empty when there is none.
    pub word: Range<u32>,
    pub offset: u32,
    /// The token of the word.
    pub current: Option<TokenIndex>,
    /// The token of the word, or the one behind the position.
    pub next: TokenIndex,
    pub previous: Option<TokenIndex>,
    pub kind: ContextKind,
    pub place: Place,
}

/// The innermost construct around a position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Place {
    /// In the statements of a routine or program.
    Statements(StatementId),
    /// Between the first token of a routine and the end of its header.
    Header(DeclarationId),
    Structure(TypeId),
    /// Between the declarations of a section or a routine.
    Section,
}

pub(super) fn is_word_character(character: char) -> bool {
    character == '_' || character.is_alphanumeric()
}

impl<'a> Context<'a> {
    pub fn new(view: &'a FileView, offset: u32) -> Self {
        let tree = &*view.parsed;
        let text = &*view.source.text;
        let word = word_around(text, offset);
        let (next, is_inside) = token_behind(tree, view.file, word.start);
        let current = (is_inside && !word.is_empty())
            .then_some(next)
            .filter(|token| {
                tree.token(*token)
                    .is_some_and(|token| is_word(token.kind) && token.end >= word.end)
            });
        let mut context = Self {
            tree,
            text,
            file: view.file,
            word,
            offset,
            current,
            next,
            previous: next.0.checked_sub(1).map(TokenIndex),
            kind: ContextKind::Nothing,
            place: Place::Section,
        };
        context.place = context.find_place();
        context.kind = context.classify();
        context
    }

    /// The part of the word in front of the position.
    pub fn prefix(&self) -> &'a str {
        self.text
            .get(self.word.start as usize..self.offset as usize)
            .unwrap_or_default()
    }

    pub fn kind_of(&self, token: TokenIndex) -> TokenKind {
        self.tree
            .token(token)
            .map_or(TokenKind::EndOfFile, |token| token.kind)
    }

    pub fn name_of(&self, token: TokenIndex) -> Name {
        self.tree
            .token(token)
            .map_or(Name::EMPTY, |token| token.name)
    }

    /// The token before another one, `EndOfFile` in front of the first.
    fn kind_before(&self, token: TokenIndex) -> TokenKind {
        token
            .0
            .checked_sub(1)
            .map_or(TokenKind::EndOfFile, |token| {
                self.kind_of(TokenIndex(token))
            })
    }

    fn name_before(&self, token: TokenIndex) -> Name {
        token
            .0
            .checked_sub(1)
            .map_or(Name::EMPTY, |token| self.name_of(TokenIndex(token)))
    }

    /// Whether only blanks and comments stand between the position and the end of its line.
    pub fn is_at_end_of_line(&self) -> bool {
        let rest = self.text.get(self.word.end as usize..).unwrap_or_default();
        let line = rest.lines().next().unwrap_or_default().trim_start();
        line.is_empty() || line.starts_with("//")
    }

    /// The opening bracket around the position, if it is behind `start`.
    pub fn open_bracket(&self, start: TokenIndex, end: TokenIndex) -> Option<TokenIndex> {
        let mut depth = 0;
        for index in (start.0..end.0).rev() {
            match self.kind_of(TokenIndex(index)) {
                TokenKind::RightParen | TokenKind::RightBracket => depth += 1,
                TokenKind::LeftParen | TokenKind::LeftBracket if depth > 0 => depth -= 1,
                TokenKind::LeftParen | TokenKind::LeftBracket => return Some(TokenIndex(index)),
                _ => {}
            }
        }
        None
    }

    // -----------------------------------------------------------------------------------------
    // Text without tokens
    // -----------------------------------------------------------------------------------------

    fn directive_start(&self) -> Option<u32> {
        let before = self.text.get(..self.offset as usize)?;
        let line_start = before.rfind('\n').map_or(0, |end| end + 1);
        let line = before.get(line_start..)?;
        let (position, length) = [("{$", 2), ("(*$", 3)]
            .into_iter()
            .filter_map(|(opening, length)| Some((line.rfind(opening)?, length)))
            .max()?;
        let rest = line.get(position + length..)?;
        if rest.contains('}') || rest.contains("*)") {
            return None;
        }
        Some((line_start + position + length) as u32)
    }

    fn is_in_comment(&self) -> bool {
        self.tree.comments.iter().any(|comment| {
            let range = comment.range;
            if range.file != self.file || self.offset <= range.start || self.offset > range.end {
                return false;
            }
            let text = || self.tree.text(range);
            self.offset < range.end
                || match comment.kind {
                    CommentKind::Line => true,
                    CommentKind::Brace => !text().ends_with('}'),
                    CommentKind::Parenthesis => !text().ends_with("*)"),
                }
        })
    }

    fn is_in_literal(&self) -> bool {
        let starts_with_digit = self
            .text
            .get(self.word.start as usize..)
            .is_some_and(|word| word.starts_with(|character: char| character.is_ascii_digit()));
        if !self.word.is_empty() && starts_with_digit {
            return true;
        }
        let before = self.text.get(..self.word.start as usize);
        if before.is_some_and(|before| before.ends_with(['$', '#', '%'])) {
            return true;
        }
        [Some(self.next), self.previous]
            .into_iter()
            .flatten()
            .filter_map(|token| self.tree.token(token))
            .any(|token| self.is_literal_open(token))
    }

    fn is_literal_open(&self, token: &Token) -> bool {
        if token.file != self.file || self.offset <= token.start || self.offset > token.end {
            return false;
        }
        match token.kind {
            TokenKind::String => {
                self.offset < token.end
                    || self.tree.text(token.range()).matches('\'').count() % 2 == 1
            }
            TokenKind::Float | TokenKind::Integer => self.offset <= token.end,
            _ => false,
        }
    }

    // -----------------------------------------------------------------------------------------
    // The surrounding construct
    // -----------------------------------------------------------------------------------------

    fn find_place(&self) -> Place {
        let Some(previous) = self.previous else {
            return Place::Section;
        };
        let mut place = Place::Section;
        // Where the innermost construct starts. The nested ones start later.
        let mut start = None;
        let mut consider = |span_start: TokenIndex, found: Place| {
            if start.is_none_or(|start| start <= span_start) {
                start = Some(span_start);
                place = found;
            }
        };
        for (id, declaration) in self.tree.declarations.iter() {
            let DeclarationKind::Procedure(routine) = &declaration.kind else {
                continue;
            };
            if declaration.span.start > previous {
                continue;
            }
            if previous < routine.header_end {
                consider(declaration.span.start, Place::Header(id));
            } else if let Some(body) = &routine.body
                && self.is_block_open(body.block)
                && let Some(block) = self.tree.statements.get(body.block)
            {
                consider(block.span.start, Place::Statements(body.block));
            }
        }
        for block in [self.tree.initialization, self.tree.finalization]
            .into_iter()
            .flatten()
        {
            if self.is_block_open(block)
                && let Some(statement) = self.tree.statements.get(block)
            {
                consider(statement.span.start, Place::Statements(block));
            }
        }
        for (id, node) in self.tree.types.iter() {
            if let TypeKind::Structure(structure) = &node.kind
                && node.span.contains(previous)
                && structure.end_token.is_none_or(|end| previous < end)
                && !(structure.end_token.is_none()
                    && self.kind_of(previous) == TokenKind::Semicolon
                    && node.span.end.0 == previous.0 + 1)
            {
                consider(node.span.start, Place::Structure(id));
            }
        }
        place
    }

    fn is_block_open(&self, block: StatementId) -> bool {
        let (Some(statement), Some(previous)) = (self.tree.statements.get(block), self.previous)
        else {
            return false;
        };
        let span = statement.span;
        if previous < span.start {
            return false;
        }
        let last = TokenIndex(span.end.0.saturating_sub(1));
        let is_closed = self.kind_of(last) == TokenKind::Keyword(Keyword::End);
        if is_closed {
            previous < last
        } else {
            previous <= last || previous.0 == last.0 + 1 && self.is_separator(previous)
        }
    }

    fn is_separator(&self, token: TokenIndex) -> bool {
        matches!(self.kind_of(token), TokenKind::Semicolon | TokenKind::Dot)
    }

    /// The innermost declaration which the position is in and which is not finished.
    pub fn unfinished_declaration(&self) -> Option<DeclarationId> {
        let previous = self.previous?;
        let mut result: Option<(DeclarationId, TokenSpan)> = None;
        for (id, declaration) in self.tree.declarations.iter() {
            let span = declaration.span;
            let is_finished =
                previous.0 + 1 >= span.end.0 && self.kind_of(previous) == TokenKind::Semicolon;
            if span.contains(previous)
                && !is_finished
                && result.is_none_or(|(_, best)| {
                    best.start < span.start || best.start == span.start && span.end <= best.end
                })
            {
                result = Some((id, span));
            }
        }
        result.map(|(id, _)| id)
    }

    /// The innermost of some statements around the position.
    fn innermost_statement(&self, filter: impl Fn(&StatementKind) -> bool) -> Option<StatementId> {
        let previous = self.previous?;
        self.tree
            .statements
            .iter()
            .filter(|(_, statement)| statement.span.contains(previous) && filter(&statement.kind))
            .max_by_key(|(id, statement)| {
                (
                    statement.span.start,
                    std::cmp::Reverse(statement.span.end),
                    *id,
                )
            })
            .map(|(id, _)| id)
    }

    /// The `case` statement whose labels can stand at the position.
    fn surrounding_case(&self) -> Option<StatementId> {
        let previous = self.previous?;
        let id = self.innermost_statement(|kind| {
            matches!(
                kind,
                StatementKind::Case { .. }
                    | StatementKind::Compound(_)
                    | StatementKind::Repeat { .. }
                    | StatementKind::TryExcept { .. }
                    | StatementKind::TryFinally { .. }
            )
        })?;
        let statement = self.tree.statements.get(id)?;
        let StatementKind::Case { else_branch, .. } = &statement.kind else {
            return None;
        };
        let is_in_else = else_branch
            .and_then(|branch| self.tree.statements.get(branch))
            .is_some_and(|branch| branch.span.start.0 <= previous.0 + 1);
        let is_closed = previous.0 + 1 == statement.span.end.0
            && self.kind_of(previous) == TokenKind::Keyword(Keyword::End);
        (!is_in_else && !is_closed).then_some(id)
    }

    // -----------------------------------------------------------------------------------------
    // Classification
    // -----------------------------------------------------------------------------------------

    fn classify(&self) -> ContextKind {
        if self.is_in_literal() && self.directive_start().is_none() {
            return ContextKind::Nothing;
        }
        if let Some(start) = self.directive_start()
            && !self.is_in_line_comment()
        {
            return ContextKind::Directive(start);
        }
        if self.is_in_comment() {
            return ContextKind::Nothing;
        }
        let Some(previous) = self.previous else {
            return ContextKind::DeclarationStart;
        };
        let kind = self.kind_of(previous);
        if let Some(context) = self.uses_clause(previous) {
            return context;
        }
        match kind {
            TokenKind::Dot => return self.behind_dot(previous),
            TokenKind::Keyword(Keyword::Unit | Keyword::Program | Keyword::Library) => {
                return ContextKind::SourceName;
            }
            TokenKind::AsmText | TokenKind::Keyword(Keyword::Asm) => return ContextKind::Nothing,
            _ => {}
        }
        match self.place {
            Place::Statements(_) => self.in_statements(previous),
            Place::Header(routine) => self.in_header(previous, routine),
            Place::Structure(structure) => self.in_structure(previous, structure),
            Place::Section => self.in_section(previous),
        }
    }

    fn is_in_line_comment(&self) -> bool {
        self.tree.comments.iter().any(|comment| {
            comment.kind == CommentKind::Line
                && comment.range.file == self.file
                && comment.range.start < self.offset
                && self.offset <= comment.range.end
        })
    }

    fn uses_clause(&self, previous: TokenIndex) -> Option<ContextKind> {
        let mut first_part = self.next;
        let mut can_be_dotted = true;
        let mut index = previous;
        loop {
            match self.kind_of(index) {
                TokenKind::Keyword(Keyword::Uses) => break,
                TokenKind::Dot if can_be_dotted => {
                    first_part = TokenIndex(index.0.checked_sub(1)?);
                    index = first_part;
                }
                TokenKind::Identifier
                    if [names::REQUIRES, names::CONTAINS].contains(&self.name_of(index)) =>
                {
                    break;
                }
                TokenKind::Dot
                | TokenKind::Comma
                | TokenKind::Identifier
                | TokenKind::String
                | TokenKind::Keyword(Keyword::In) => can_be_dotted = false,
                _ => return None,
            }
            index = TokenIndex(index.0.checked_sub(1)?);
        }
        Some(match self.kind_of(previous) {
            TokenKind::Keyword(Keyword::Uses) | TokenKind::Comma | TokenKind::Dot => {
                ContextKind::UsedUnit(first_part)
            }
            TokenKind::Identifier if index == previous => ContextKind::UsedUnit(first_part),
            TokenKind::Identifier => ContextKind::UsedFile,
            _ => ContextKind::Nothing,
        })
    }

    fn behind_dot(&self, dot: TokenIndex) -> ContextKind {
        if matches!(
            self.kind_before(dot),
            TokenKind::Integer | TokenKind::Float | TokenKind::EndOfFile
        ) || self.kind_before(dot) == TokenKind::Keyword(Keyword::End)
        {
            return ContextKind::Nothing;
        }
        // Over the names and generic arguments in front of the dot.
        let mut index = dot;
        let mut depth = 0;
        while let Some(before) = index.0.checked_sub(1).map(TokenIndex) {
            match self.kind_of(before) {
                TokenKind::Greater => depth += 1,
                TokenKind::Less if depth > 0 => depth -= 1,
                TokenKind::ShiftRight => depth += 2,
                TokenKind::Dot | TokenKind::Identifier => {}
                _ if depth > 0 => {}
                _ => break,
            }
            index = before;
            if dot.0 - index.0 > 200 {
                break;
            }
        }
        let first = index;
        match self.kind_before(first) {
            TokenKind::Keyword(Keyword::Unit | Keyword::Program | Keyword::Library) => {
                return ContextKind::Nothing;
            }
            TokenKind::Keyword(
                Keyword::Procedure | Keyword::Function | Keyword::Constructor | Keyword::Destructor,
            ) => return ContextKind::MethodOfClass(TokenIndex(first.0 - 1)),
            _ => {}
        }
        // `operator` is an identifier itself.
        if self.name_of(first) == names::OPERATOR && matches!(self.place, Place::Header(_)) {
            return ContextKind::Nothing;
        }
        let behind_name = if first == self.next {
            None
        } else {
            first.0.checked_sub(1)
        };
        let is_type = behind_name.is_some_and(|token| self.expects_type(TokenIndex(token)));
        ContextKind::Member { is_type }
    }

    /// Whether what follows a token has to be a type.
    fn expects_type(&self, token: TokenIndex) -> bool {
        let without = Self {
            next: TokenIndex(token.0 + 1),
            previous: Some(token),
            current: None,
            word: self.word.clone(),
            ..*self
        };
        let kind = match without.kind_of(token) {
            TokenKind::Dot => return false,
            _ => match self.place {
                Place::Statements(_) => without.in_statements(token),
                Place::Header(routine) => without.in_header(token, routine),
                Place::Structure(structure) => without.in_structure(token, structure),
                Place::Section => without.in_section(token),
            },
        };
        matches!(kind, ContextKind::Type(usage) if usage != TypeUse::Index)
    }

    fn in_statements(&self, previous: TokenIndex) -> ContextKind {
        use Keyword::*;
        match self.kind_of(previous) {
            TokenKind::Semicolon => match self.surrounding_case() {
                Some(case) => ContextKind::CaseLabel(case),
                None => ContextKind::Statement,
            },
            TokenKind::Keyword(
                Begin | Then | Else | Do | Repeat | Try | Except | Finally | Initialization
                | Finalization,
            ) => ContextKind::Statement,
            TokenKind::Keyword(Of) => {
                let is_type = matches!(
                    self.kind_before(previous),
                    TokenKind::Keyword(Array | Set | Class | File) | TokenKind::RightBracket
                ) && !self.is_selector_end(previous);
                match self.surrounding_case() {
                    Some(case) if !is_type => ContextKind::CaseLabel(case),
                    _ if is_type => ContextKind::Type(TypeUse::Any),
                    _ => ContextKind::Statement,
                }
            }
            TokenKind::Colon => self.behind_colon_in_statement(previous),
            TokenKind::Comma => {
                if self.is_inline_declaration(previous) {
                    return ContextKind::Nothing;
                }
                match self.surrounding_case() {
                    Some(case) if self.is_label_list(previous) => ContextKind::CaseLabel(case),
                    _ => ContextKind::Expression,
                }
            }
            TokenKind::Keyword(Goto) => ContextKind::Label,
            TokenKind::Keyword(Keyword::Inherited) => ContextKind::Inherited,
            TokenKind::Keyword(Is | As) => ContextKind::Type(TypeUse::ClassTest),
            TokenKind::Keyword(Var | Const) => ContextKind::Nothing,
            TokenKind::Keyword(Procedure | Function) => ContextKind::Nothing,
            TokenKind::Keyword(Array) => ContextKind::Words(&["of"]),
            TokenKind::At => ContextKind::Address,
            TokenKind::Identifier => {
                let name = self.name_of(previous);
                let before = self.kind_before(previous);
                if name == "on"
                    && matches!(before, TokenKind::Semicolon | TokenKind::Keyword(Except))
                {
                    ContextKind::Type(TypeUse::Exception)
                } else if name == "otherwise" && before == TokenKind::Semicolon {
                    ContextKind::Statement
                } else if name == "specialize" {
                    ContextKind::Type(TypeUse::Any)
                } else {
                    self.behind_operand(previous)
                }
            }
            TokenKind::RightParen
            | TokenKind::RightBracket
            | TokenKind::Integer
            | TokenKind::Float
            | TokenKind::String
            | TokenKind::Keyword(Nil | End | Keyword::String | File) => {
                self.behind_operand(previous)
            }
            TokenKind::Caret if self.is_behind_operand(previous) => self.behind_operand(previous),
            _ => ContextKind::Expression,
        }
    }

    /// `case X[0] of`, unlike `array[0..1] of`.
    fn is_selector_end(&self, of: TokenIndex) -> bool {
        self.tree.statements.iter().any(|(_, statement)| {
            matches!(&statement.kind, StatementKind::Case { selector, .. }
                if self
                    .tree
                    .expressions
                    .get(*selector)
                    .is_some_and(|selector| selector.span.end == of))
        })
    }

    fn is_behind_operand(&self, token: TokenIndex) -> bool {
        matches!(
            self.kind_before(token),
            TokenKind::Identifier
                | TokenKind::RightParen
                | TokenKind::RightBracket
                | TokenKind::Caret
        )
    }

    fn behind_operand(&self, previous: TokenIndex) -> ContextKind {
        ContextKind::Operator {
            is_new_line: self.is_line_break_behind(previous),
        }
    }

    fn is_line_break_behind(&self, previous: TokenIndex) -> bool {
        self.tree.token(previous).is_some_and(|token| {
            token.file != self.file
                || self
                    .text
                    .get(token.end as usize..self.word.start as usize)
                    .is_some_and(|text| text.contains('\n'))
        })
    }

    /// The tokens of the statement in front of the position, from the last to the first.
    fn statement_tokens(&self, previous: TokenIndex) -> impl Iterator<Item = TokenIndex> {
        (0..=previous.0)
            .rev()
            .map(TokenIndex)
            .take_while(|token| {
                !matches!(
                    self.kind_of(*token),
                    TokenKind::Semicolon
                        | TokenKind::Keyword(
                            Keyword::Begin
                                | Keyword::Then
                                | Keyword::Else
                                | Keyword::Do
                                | Keyword::Of
                                | Keyword::Repeat
                                | Keyword::Try
                                | Keyword::Except
                                | Keyword::Finally
                                | Keyword::End
                        )
                )
            })
            .take(400)
    }

    fn is_inline_declaration(&self, previous: TokenIndex) -> bool {
        for token in self.statement_tokens(previous) {
            match self.kind_of(token) {
                TokenKind::Comma | TokenKind::Colon | TokenKind::Identifier => {}
                TokenKind::Keyword(Keyword::Var | Keyword::Const) => return true,
                _ => return false,
            }
        }
        false
    }

    fn is_label_list(&self, previous: TokenIndex) -> bool {
        let mut depth = 0;
        for token in self.statement_tokens(previous) {
            match self.kind_of(token) {
                TokenKind::RightParen | TokenKind::RightBracket => depth += 1,
                TokenKind::LeftParen | TokenKind::LeftBracket if depth == 0 => return false,
                TokenKind::LeftParen | TokenKind::LeftBracket => depth -= 1,
                TokenKind::Assign | TokenKind::Keyword(_) => return false,
                TokenKind::Colon if depth == 0 => return false,
                _ => {}
            }
        }
        true
    }

    fn behind_colon_in_statement(&self, previous: TokenIndex) -> ContextKind {
        if self.is_inline_declaration(previous) {
            return ContextKind::Type(TypeUse::Any);
        }
        let on = previous.0.checked_sub(2).map(TokenIndex);
        if on.is_some_and(|on| self.name_of(on) == "on") {
            return ContextKind::Type(TypeUse::Exception);
        }
        let start = self.statement_tokens(previous).last().unwrap_or(previous);
        if self.open_bracket(start, previous).is_some() {
            return ContextKind::Expression;
        }
        ContextKind::Statement
    }

    /// In a list of parameters.
    fn in_parameters(&self, previous: TokenIndex) -> ContextKind {
        match self.kind_of(previous) {
            TokenKind::LeftParen | TokenKind::LeftBracket | TokenKind::Semicolon => {
                ContextKind::ParameterStart
            }
            TokenKind::Colon => ContextKind::Type(TypeUse::Any),
            TokenKind::Equal => ContextKind::Expression,
            _ => self.in_type(previous),
        }
    }

    /// Between the tokens of a type.
    fn in_type(&self, previous: TokenIndex) -> ContextKind {
        match self.kind_of(previous) {
            TokenKind::Keyword(Keyword::Of) => ContextKind::Type(TypeUse::Any),
            TokenKind::Keyword(Keyword::Array) => ContextKind::Words(&["of"]),
            TokenKind::Keyword(Keyword::Set | Keyword::File) => ContextKind::Words(&["of"]),
            TokenKind::Keyword(Keyword::Packed) => {
                ContextKind::Words(&["array", "record", "class", "object", "set"])
            }
            TokenKind::Keyword(Keyword::Type) => ContextKind::Type(TypeUse::Any),
            TokenKind::Keyword(Keyword::To) => ContextKind::Words(&["function", "procedure"]),
            TokenKind::Caret => ContextKind::Type(TypeUse::Any),
            TokenKind::Less => ContextKind::Type(TypeUse::Any),
            TokenKind::LeftBracket => {
                if self.kind_before(previous) == TokenKind::Keyword(Keyword::String) {
                    ContextKind::Expression
                } else {
                    ContextKind::Type(TypeUse::Index)
                }
            }
            TokenKind::DotDot => ContextKind::Expression,
            TokenKind::Identifier => match self.name_of(previous) {
                names::SPECIALIZE => ContextKind::Type(TypeUse::Any),
                names::REFERENCE => ContextKind::Words(&["to"]),
                names::BITPACKED => ContextKind::Words(&["array", "record", "set"]),
                _ => ContextKind::Nothing,
            },
            TokenKind::RightBracket => ContextKind::Words(&["of"]),
            TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Keyword(Keyword::Div | Keyword::Mod | Keyword::Shl | Keyword::Shr) => {
                ContextKind::Expression
            }
            _ => ContextKind::Nothing,
        }
    }

    fn in_header(&self, previous: TokenIndex, routine: DeclarationId) -> ContextKind {
        let Some(declaration) = self.tree.declarations.get(routine) else {
            return ContextKind::Nothing;
        };
        if let Some(bracket) = self.open_bracket(declaration.span.start, TokenIndex(previous.0 + 1))
        {
            if bracket < declaration.name_token {
                return ContextKind::Expression;
            }
            return self.in_parameters(previous);
        }
        if previous > declaration.name_token
            && let DeclarationKind::Procedure(procedure) = &declaration.kind
            && let Some(directive) = procedure
                .directives
                .iter()
                .find(|directive| directive.span.contains(previous))
            && self.kind_of(previous) != TokenKind::Semicolon
        {
            let has_value = [names::MESSAGE, names::DISPID, names::EXTERNAL, names::NAME]
                .contains(&directive.name);
            return if has_value {
                ContextKind::Expression
            } else {
                ContextKind::Nothing
            };
        }
        match self.kind_of(previous) {
            TokenKind::Keyword(
                Keyword::Procedure | Keyword::Function | Keyword::Constructor | Keyword::Destructor,
            ) => ContextKind::RoutineName(previous),
            TokenKind::Keyword(Keyword::Class) => ContextKind::ClassMember,
            TokenKind::Semicolon => ContextKind::RoutineDirective(routine),
            TokenKind::Colon => ContextKind::Type(TypeUse::Any),
            TokenKind::Equal => ContextKind::ResolutionTarget,
            TokenKind::Identifier if previous == declaration.span.start => {
                // `generic |`
                ContextKind::Words(&["function", "procedure"])
            }
            _ => self.in_type(previous),
        }
    }

    fn in_structure(&self, previous: TokenIndex, structure: TypeId) -> ContextKind {
        let Some(node) = self.tree.types.get(structure) else {
            return ContextKind::Nothing;
        };
        let start = node.span.start;
        let end = TokenIndex(previous.0 + 1);
        let bracket = self.open_bracket(start, end);
        if let Some(bracket) = bracket
            && self.is_heritage(start, bracket)
        {
            return match self.kind_of(previous) {
                TokenKind::LeftParen | TokenKind::Comma => ContextKind::Type(TypeUse::Heritage),
                _ => self.in_type(previous),
            };
        }
        match self.kind_of(previous) {
            TokenKind::Keyword(Keyword::Class) if previous > start => {
                return ContextKind::ClassMember;
            }
            TokenKind::Keyword(
                Keyword::Class | Keyword::Object | Keyword::Record | Keyword::Interface,
            ) if !self.is_line_break_behind(previous) => {
                return if self.kind_of(previous) == TokenKind::Keyword(Keyword::Class) {
                    ContextKind::Words(&["of", "helper", "sealed", "abstract"])
                } else {
                    ContextKind::Words(&["helper", "end"])
                };
            }
            TokenKind::Keyword(Keyword::For) => {
                return ContextKind::Type(TypeUse::Extended);
            }
            TokenKind::Identifier if self.name_of(previous) == names::HELPER => {
                return ContextKind::Words(&["for"]);
            }
            TokenKind::Identifier if self.name_of(previous) == names::STRICT => {
                return ContextKind::StrictVisibility;
            }
            _ => {}
        }
        let TypeKind::Structure(body) = &node.kind else {
            return ContextKind::Nothing;
        };
        let is_visibility = body.sections.iter().any(|section| {
            section.explicit
                && section.span.start <= previous
                && previous.0 <= section.span.start.0 + 1
                && self.name_of(previous) != names::STRICT
        }) && is_visibility_word(self.name_of(previous));
        if is_visibility {
            return ContextKind::MemberStart;
        }
        match self.unfinished_declaration() {
            Some(id)
                if self
                    .tree
                    .declarations
                    .get(id)
                    .is_some_and(|member| member.span.start > start) =>
            {
                self.in_declaration(previous, id)
            }
            _ => ContextKind::MemberStart,
        }
    }

    fn is_heritage(&self, start: TokenIndex, bracket: TokenIndex) -> bool {
        (start.0..bracket.0).all(|token| {
            let token = TokenIndex(token);
            matches!(
                self.kind_of(token),
                TokenKind::Keyword(
                    Keyword::Class
                        | Keyword::Object
                        | Keyword::Interface
                        | Keyword::DispInterface
                        | Keyword::Record
                        | Keyword::Type
                        | Keyword::Packed
                )
            ) || [
                names::HELPER,
                names::SEALED,
                names::ABSTRACT,
                names::OBJCCLASS,
                names::CPPCLASS,
            ]
            .contains(&self.name_of(token))
        })
    }

    fn in_section(&self, previous: TokenIndex) -> ContextKind {
        match self.kind_of(previous) {
            TokenKind::Keyword(
                Keyword::Type
                | Keyword::Var
                | Keyword::Const
                | Keyword::ThreadVar
                | Keyword::ResourceString
                | Keyword::Label,
            ) if !self.is_distinct_type(previous) => return ContextKind::Nothing,
            TokenKind::Keyword(Keyword::Class) => {
                if self.kind_before(previous) != TokenKind::Equal {
                    return ContextKind::ClassMember;
                }
                return ContextKind::Words(&["of", "helper", "sealed", "abstract"]);
            }
            TokenKind::Keyword(Keyword::Procedure | Keyword::Function)
                if self.kind_before(previous) != TokenKind::Equal =>
            {
                return ContextKind::RoutineName(previous);
            }
            _ => {}
        }
        match self.unfinished_declaration() {
            Some(id) => self.in_declaration(previous, id),
            None => ContextKind::DeclarationStart,
        }
    }

    /// `TFoo = type |`
    fn is_distinct_type(&self, token: TokenIndex) -> bool {
        self.kind_before(token) == TokenKind::Equal
    }

    fn in_declaration(&self, previous: TokenIndex, id: DeclarationId) -> ContextKind {
        let Some(declaration) = self.tree.declarations.get(id) else {
            return ContextKind::Nothing;
        };
        let start = declaration.span.start;
        let end = TokenIndex(previous.0 + 1);
        let bracket = self.open_bracket(start, end);
        match &declaration.kind {
            DeclarationKind::Property(_) => self.in_property(previous, id, bracket),
            DeclarationKind::Procedure(_) => match self.kind_of(previous) {
                // Between the header and the body.
                TokenKind::Semicolon => ContextKind::DeclarationStart,
                _ => ContextKind::Nothing,
            },
            DeclarationKind::Type(_) => {
                if let Some(bracket) = bracket {
                    return self.in_brackets_of_type(previous, bracket);
                }
                match self.kind_of(previous) {
                    TokenKind::Equal => ContextKind::Type(TypeUse::Definition),
                    TokenKind::Colon => ContextKind::Type(TypeUse::Any),
                    TokenKind::Comma if self.is_in_generic_arguments(start, previous) => {
                        ContextKind::Type(TypeUse::Any)
                    }
                    TokenKind::Less if previous.0 == declaration.name_token.0 + 1 => {
                        ContextKind::Nothing
                    }
                    TokenKind::Semicolon => ContextKind::DeclarationStart,
                    _ => self.in_type(previous),
                }
            }
            DeclarationKind::Constant(_)
            | DeclarationKind::Variable(_)
            | DeclarationKind::EnumerationValue { .. } => {
                self.in_variable(previous, start, bracket, &declaration.kind)
            }
            DeclarationKind::Parameter(_) => self.in_parameters(previous),
            DeclarationKind::TypeParameter(_) => match self.kind_of(previous) {
                TokenKind::Colon | TokenKind::Comma => ContextKind::Type(TypeUse::Any),
                _ => ContextKind::Nothing,
            },
            DeclarationKind::Label => ContextKind::Nothing,
        }
    }

    fn is_in_generic_arguments(&self, start: TokenIndex, previous: TokenIndex) -> bool {
        let mut depth = 0;
        for index in (start.0..previous.0).rev() {
            match self.kind_of(TokenIndex(index)) {
                TokenKind::Greater => depth += 1,
                TokenKind::ShiftRight => depth += 2,
                TokenKind::Less if depth == 0 => return true,
                TokenKind::Less => depth -= 1,
                TokenKind::Equal | TokenKind::Semicolon => return false,
                _ => {}
            }
        }
        false
    }

    fn in_brackets_of_type(&self, previous: TokenIndex, bracket: TokenIndex) -> ContextKind {
        if self.kind_of(bracket) == TokenKind::LeftBracket {
            return match self.kind_of(previous) {
                TokenKind::Comma => ContextKind::Type(TypeUse::Index),
                _ => self.in_type(previous),
            };
        }
        let is_procedural = matches!(
            self.kind_before(bracket),
            TokenKind::Keyword(Keyword::Procedure | Keyword::Function)
        );
        if is_procedural {
            return self.in_parameters(previous);
        }
        match self.kind_of(previous) {
            // `(Red = |, Green)`
            TokenKind::Equal | TokenKind::Assign => ContextKind::Expression,
            _ => ContextKind::Nothing,
        }
    }

    fn in_variable(
        &self,
        previous: TokenIndex,
        start: TokenIndex,
        bracket: Option<TokenIndex>,
        kind: &DeclarationKind,
    ) -> ContextKind {
        let mut depth = 0;
        let has_value = (start.0..=previous.0).any(|token| {
            match self.kind_of(TokenIndex(token)) {
                TokenKind::LeftParen | TokenKind::LeftBracket => depth += 1,
                TokenKind::RightParen | TokenKind::RightBracket => depth -= 1,
                TokenKind::Equal | TokenKind::Assign => return depth == 0,
                _ => {}
            }
            false
        });
        if has_value {
            return match self.kind_of(previous) {
                TokenKind::LeftParen | TokenKind::Semicolon if bracket.is_some() => {
                    ContextKind::FieldOrValue
                }
                TokenKind::At => ContextKind::Address,
                TokenKind::Identifier
                | TokenKind::RightParen
                | TokenKind::RightBracket
                | TokenKind::Integer
                | TokenKind::Float
                | TokenKind::String
                | TokenKind::Keyword(Keyword::Nil) => ContextKind::Operator { is_new_line: false },
                _ => ContextKind::Expression,
            };
        }
        if let Some(bracket) = bracket {
            return self.in_brackets_of_type(previous, bracket);
        }
        match self.kind_of(previous) {
            TokenKind::Colon => ContextKind::Type(TypeUse::Any),
            TokenKind::Comma if self.is_in_generic_arguments(start, previous) => {
                ContextKind::Type(TypeUse::Any)
            }
            TokenKind::Comma | TokenKind::Keyword(_) if previous < start => ContextKind::Nothing,
            TokenKind::Identifier if self.name_of(previous) == names::ABSOLUTE => {
                ContextKind::Expression
            }
            TokenKind::Identifier
                if matches!(
                    self.kind_before(previous),
                    TokenKind::Colon | TokenKind::Dot | TokenKind::Keyword(Keyword::Of)
                ) && matches!(kind, DeclarationKind::Variable(variable)
                    if variable.kind == VariableKind::Variable) =>
            {
                ContextKind::Words(&["absolute"])
            }
            _ => self.in_type(previous),
        }
    }

    fn in_property(
        &self,
        previous: TokenIndex,
        id: DeclarationId,
        bracket: Option<TokenIndex>,
    ) -> ContextKind {
        if bracket.is_some() {
            return self.in_parameters(previous);
        }
        let accessor = match self.name_of(previous) {
            names::READ => Some(Accessor::Read),
            names::WRITE => Some(Accessor::Write),
            names::STORED => Some(Accessor::Stored),
            names::DEFAULT => Some(Accessor::Default),
            names::INDEX => Some(Accessor::Index),
            names::IMPLEMENTS => Some(Accessor::Implements),
            _ => None,
        };
        let is_specifier = !matches!(
            self.kind_before(previous),
            TokenKind::Keyword(Keyword::Property) | TokenKind::Colon | TokenKind::Dot
        );
        match (self.kind_of(previous), accessor) {
            (TokenKind::Keyword(Keyword::Property), _) => ContextKind::PropertyName,
            (TokenKind::Identifier, Some(accessor)) if is_specifier => {
                ContextKind::Accessor(id, accessor)
            }
            (TokenKind::Colon, _) => ContextKind::Type(TypeUse::Any),
            (TokenKind::Keyword(Keyword::Of) | TokenKind::Less | TokenKind::Caret, _) => {
                self.in_type(previous)
            }
            (TokenKind::Comma, _) => ContextKind::Accessor(id, Accessor::Implements),
            (TokenKind::Semicolon, _) => ContextKind::MemberStart,
            (TokenKind::Keyword(Keyword::Class), _) => ContextKind::ClassMember,
            (TokenKind::Minus | TokenKind::LeftBracket, _) => ContextKind::Expression,
            (TokenKind::Identifier, _)
                if matches!(self.name_before(previous), names::SPECIALIZE) =>
            {
                ContextKind::Words(&[])
            }
            _ => ContextKind::PropertySpecifier(id),
        }
    }
}

fn is_visibility_word(name: Name) -> bool {
    [
        names::PRIVATE,
        names::PROTECTED,
        names::PUBLIC,
        names::PUBLISHED,
        names::AUTOMATED,
        names::REQUIRED,
        names::OPTIONAL,
    ]
    .contains(&name)
}

pub(super) fn is_word(kind: TokenKind) -> bool {
    matches!(kind, TokenKind::Identifier | TokenKind::Keyword(_))
}

fn word_around(text: &str, offset: u32) -> Range<u32> {
    let position = offset as usize;
    let before = text.get(..position).unwrap_or_default();
    let behind = text.get(position..).unwrap_or_default();
    let start = before
        .char_indices()
        .rev()
        .take_while(|(_, character)| is_word_character(*character))
        .last()
        .map_or(before.len(), |(index, _)| index);
    let length = behind
        .find(|character| !is_word_character(character))
        .unwrap_or(behind.len());
    start as u32..(position + length) as u32
}

/// The token which contains the offset or starts behind it, and whether it contains the offset.
/// Tokens of an include file which ends in front of the offset belong to the ones before.
fn token_behind(tree: &ParsedUnit, file: FileIndex, offset: u32) -> (TokenIndex, bool) {
    let mut behind_last = None;
    for (index, token) in tree.tokens.iter().enumerate() {
        if token.file != file {
            continue;
        }
        let index = TokenIndex(index as u32);
        if token.kind == TokenKind::EndOfFile {
            return (index, false);
        }
        if token.end > offset {
            return (index, token.start <= offset);
        }
        behind_last = Some(TokenIndex(index.0 + 1));
    }
    if let Some(index) = behind_last {
        return (index, false);
    }
    let included_at = tree
        .files
        .get(file.0 as usize)
        .and_then(|file| file.included_at);
    match included_at {
        // Files are listed in the order of their inclusion, so this ends.
        Some(directive) if directive.file < file => {
            (token_behind(tree, directive.file, directive.start).0, false)
        }
        _ => (
            TokenIndex(tree.tokens.len().saturating_sub(1) as u32),
            false,
        ),
    }
}
