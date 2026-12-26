use super::{
    super::{
        ast::{
            Argument, AssignmentOperator, CaseArm, CompilerMode, DeclarationKind, ExceptionHandler,
            ExpressionId, ExpressionKind, ForVariable, List, ModeSwitches, StatementId,
            StatementKind, VariableDeclaration, VariableKind,
        },
        name::names,
        token::{Keyword, TokenKind},
    },
    Parser,
};

impl Parser {
    pub(super) fn statement(&mut self) -> StatementId {
        let start = self.position;
        if !self.enter() {
            return self.push_statement(start, StatementKind::Error);
        }
        let outer_start = self.statement_start.replace(start);
        let kind = self.statement_kind();
        self.statement_start = outer_start;
        self.leave();
        self.push_statement(start, kind)
    }

    fn statement_kind(&mut self) -> StatementKind {
        match self.kind {
            TokenKind::Identifier => {
                if self.next_kind() == TokenKind::Colon {
                    return self.labeled_statement();
                }
                let is_return = self.at_word(names::RETURN)
                    && !matches!(self.next_kind(), TokenKind::Assign | TokenKind::Dot)
                    && self.switches_at(self.position).mode == CompilerMode::MacPascal;
                if is_return {
                    return self.return_statement();
                }
                self.simple_statement()
            }
            TokenKind::Keyword(keyword) => match keyword {
                Keyword::Begin => self.compound_statement(),
                Keyword::If => self.if_statement(),
                Keyword::Case => self.case_statement(),
                Keyword::While => {
                    self.bump();
                    let condition = self.expression();
                    self.expect_statement_keyword(Keyword::Do);
                    let body = self.statement();
                    StatementKind::While { condition, body }
                }
                Keyword::Repeat => self.repeat_statement(),
                Keyword::For => self.for_statement(),
                Keyword::With => {
                    self.bump();
                    let mut subjects = Vec::new();
                    loop {
                        subjects.push(self.expression());
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    self.expect_statement_keyword(Keyword::Do);
                    let body = self.statement();
                    StatementKind::With { subjects, body }
                }
                Keyword::Try => self.try_statement(),
                Keyword::Raise => self.raise_statement(),
                Keyword::Goto => {
                    self.bump();
                    let label = self.index();
                    if !self.eat(TokenKind::Integer) {
                        self.expect_identifier();
                    }
                    StatementKind::Goto { label }
                }
                Keyword::Asm => self.assembler_statement(),
                Keyword::Inline if self.next_kind() == TokenKind::LeftParen => {
                    // `inline($90/$90)`: machine code in Turbo Pascal.
                    self.bump();
                    self.skip_parentheses();
                    StatementKind::Assembler
                }
                Keyword::Var | Keyword::Const => self.inline_declaration(),
                Keyword::Inherited
                | Keyword::String
                | Keyword::File
                | Keyword::Not
                | Keyword::Procedure
                | Keyword::Function => self.simple_statement(),
                _ => StatementKind::Empty,
            },
            TokenKind::Integer if self.next_kind() == TokenKind::Colon => self.labeled_statement(),
            TokenKind::Semicolon | TokenKind::EndOfFile => StatementKind::Empty,
            TokenKind::LeftParen
            | TokenKind::At
            | TokenKind::Integer
            | TokenKind::Float
            | TokenKind::String
            | TokenKind::LeftBracket
            | TokenKind::Plus
            | TokenKind::Minus => self.simple_statement(),
            _ => {
                self.error_illegal_expression();
                StatementKind::Error
            }
        }
    }

    /// `procedure begin ... end();` as a statement.
    fn at_anonymous_procedure(&self) -> bool {
        matches!(
            self.next_kind(),
            TokenKind::LeftParen
                | TokenKind::Colon
                | TokenKind::Keyword(Keyword::Begin | Keyword::Var | Keyword::Const | Keyword::Asm)
        )
    }

    /// `return 1;` of Mac Pascal, which is an `exit(1)`.
    fn return_statement(&mut self) -> StatementKind {
        let start = self.position;
        self.bump();
        let base = self.push_expression(start, ExpressionKind::Name(names::EXIT));
        if matches!(self.kind, TokenKind::Semicolon | TokenKind::Keyword(_)) {
            return StatementKind::Expression(base);
        }
        let value = self.expression();
        let arguments = vec![Argument {
            name: None,
            value,
            format: Default::default(),
        }];
        let call = self.push_expression(start, ExpressionKind::Call { base, arguments });
        StatementKind::Expression(call)
    }

    fn labeled_statement(&mut self) -> StatementKind {
        let label = self.index();
        self.bump();
        self.bump();
        let statement = self.statement();
        StatementKind::Labeled { label, statement }
    }

    /// A call or an assignment.
    fn simple_statement(&mut self) -> StatementKind {
        let start = self.position;
        let target = self.expression();
        let operator = match self.kind {
            TokenKind::Assign => AssignmentOperator::Assign,
            TokenKind::PlusAssign => AssignmentOperator::Add,
            TokenKind::MinusAssign => AssignmentOperator::Subtract,
            TokenKind::StarAssign => AssignmentOperator::Multiply,
            TokenKind::SlashAssign => AssignmentOperator::Divide,
            _ => {
                if !self.is_statement_expression(target) && !self.recovering {
                    self.error_at(start, |_| "Illegal expression".to_string());
                }
                return StatementKind::Expression(target);
            }
        };
        self.bump();
        let value = self.expression();
        StatementKind::Assignment {
            operator,
            target,
            value,
        }
    }

    /// Whether an expression can be a statement of its own, which only calls can.
    fn is_statement_expression(&self, expression: ExpressionId) -> bool {
        self.expressions.get(expression).is_some_and(|expression| {
            !matches!(
                expression.kind,
                ExpressionKind::Binary { .. }
                    | ExpressionKind::Unary { .. }
                    | ExpressionKind::Integer
                    | ExpressionKind::Float
                    | ExpressionKind::String
                    | ExpressionKind::Nil
                    | ExpressionKind::SetConstructor(_)
            )
        })
    }

    // -----------------------------------------------------------------------------------------
    // Lists
    // -----------------------------------------------------------------------------------------

    fn compound_statement(&mut self) -> StatementKind {
        self.bump();
        let statements = self.statement_list();
        self.expect_end();
        StatementKind::Compound(statements)
    }

    fn expect_end(&mut self) {
        self.synchronized();
        self.expect_keyword(Keyword::End);
    }

    /// Statements up to a token which ends the enclosing construct.
    pub(super) fn statement_list(&mut self) -> Vec<StatementId> {
        let mut statements = Vec::new();
        loop {
            self.synchronized();
            while self.eat(TokenKind::Semicolon) {}
            if self.at_list_end() {
                if !self.skip_stray_token() {
                    return statements;
                }
                continue;
            }
            let start = self.position;
            statements.push(self.statement());
            if self.eat(TokenKind::Semicolon) || self.at_list_end() {
                continue;
            }
            self.error_expected(";");
            self.skip_to_statement(start);
        }
    }

    /// A token which can not start a statement but ends a list of them, or a whole procedure.
    fn at_list_end(&self) -> bool {
        match self.kind {
            TokenKind::EndOfFile => true,
            TokenKind::Keyword(keyword) => match keyword {
                Keyword::End
                | Keyword::Until
                | Keyword::Except
                | Keyword::Finally
                | Keyword::Else
                | Keyword::Finalization
                | Keyword::Initialization
                | Keyword::Implementation
                | Keyword::Interface
                | Keyword::Constructor
                | Keyword::Destructor
                | Keyword::Class
                | Keyword::Property
                | Keyword::Type
                | Keyword::Uses
                | Keyword::ThreadVar
                | Keyword::ResourceString
                | Keyword::Exports
                | Keyword::Label
                | Keyword::Unit
                | Keyword::Program
                | Keyword::Library => true,
                Keyword::Procedure | Keyword::Function => !self.at_anonymous_procedure(),
                // A declaration of the next procedure, because `end` is missing, rather than an
                // inline variable.
                Keyword::Var | Keyword::Const => {
                    (self.indentation_recovery || !self.allows_inline_declarations())
                        && self.is_outdented(self.position, self.block_column)
                }
                _ => false,
            },
            TokenKind::Identifier => {
                self.at_word(names::OTHERWISE) && self.next_kind() != TokenKind::Assign
            }
            _ => false,
        }
    }

    /// Skips a token that belongs to a construct which is not open, such as the `else` behind a
    /// semicolon. Returns false when the token does end an enclosing construct.
    fn skip_stray_token(&mut self) -> bool {
        let is_stray = match self.kind {
            TokenKind::Keyword(Keyword::Else) => {
                !self.is_outdented(self.position, self.enclosing_column())
            }
            TokenKind::Keyword(Keyword::Until) => self.open_repeats == 0,
            TokenKind::Keyword(Keyword::Except | Keyword::Finally) => self.open_tries == 0,
            _ => false,
        };
        if !is_stray {
            return false;
        }
        self.error_expected("END");
        self.bump();
        true
    }

    /// Lines indented less than this can not belong to the innermost block.
    fn enclosing_column(&self) -> usize {
        self.statement_start
            .map_or(0, |start| self.line_indentation(start))
            .saturating_sub(1)
    }

    /// Error recovery inside of a statement list. `start` is the start of the broken statement.
    fn skip_to_statement(&mut self, start: usize) {
        if self.position > start && self.at_statement_boundary() {
            return;
        }
        loop {
            self.bump();
            if self.eat(TokenKind::Semicolon) || self.at_statement_boundary() {
                return;
            }
        }
    }

    fn at_statement_boundary(&self) -> bool {
        match self.kind {
            TokenKind::Identifier | TokenKind::At | TokenKind::LeftParen | TokenKind::Integer => {
                self.is_first_on_line(self.position)
            }
            TokenKind::Keyword(keyword) => match keyword {
                Keyword::Begin
                | Keyword::Case
                | Keyword::Try
                | Keyword::Asm
                | Keyword::Repeat
                | Keyword::If
                | Keyword::For
                | Keyword::While
                | Keyword::With
                | Keyword::Raise
                | Keyword::Goto => true,
                Keyword::Inherited
                | Keyword::Var
                | Keyword::Const
                | Keyword::Procedure
                | Keyword::Function => self.is_first_on_line(self.position),
                _ => self.at_list_end(),
            },
            TokenKind::EndOfFile => true,
            _ => false,
        }
    }

    /// Expects `then`, `do` or `of`. When it is missing, looks for it in the rest of the statement
    /// so that the branches are not lost.
    fn expect_statement_keyword(&mut self, keyword: Keyword) {
        if self.expect_keyword(keyword) {
            self.synchronized();
            return;
        }
        while !self.at_statement_boundary() && self.kind != TokenKind::Semicolon {
            if self.eat_keyword(keyword) {
                self.synchronized();
                return;
            }
            self.bump();
        }
    }

    // -----------------------------------------------------------------------------------------
    // Structured statements
    // -----------------------------------------------------------------------------------------

    /// Chains of `else if` are parsed in a loop, since generated code has very long ones.
    fn if_statement(&mut self) -> StatementKind {
        let mut branches = Vec::new();
        let mut else_branch = None;
        loop {
            let start = self.position;
            self.bump();
            let condition = self.expression();
            self.expect_statement_keyword(Keyword::Then);
            let then_branch = self.statement();
            branches.push((start, condition, then_branch));
            if !self.eat_keyword(Keyword::Else) {
                break;
            }
            if !self.at_keyword(Keyword::If) {
                else_branch = Some(self.statement());
                break;
            }
        }
        let mut statement = StatementKind::Error;
        while let Some((start, condition, then_branch)) = branches.pop() {
            statement = StatementKind::If {
                condition,
                then_branch,
                else_branch,
            };
            if !branches.is_empty() {
                else_branch = Some(self.push_statement(
                    start,
                    std::mem::replace(&mut statement, StatementKind::Error),
                ));
            }
        }
        statement
    }

    fn case_statement(&mut self) -> StatementKind {
        self.bump();
        let selector = self.expression();
        self.expect_statement_keyword(Keyword::Of);
        let mut arms = Vec::new();
        let mut else_branch = None;
        loop {
            self.synchronized();
            while self.eat(TokenKind::Semicolon) {}
            let is_else = self.at_keyword(Keyword::Else)
                || (self.at_word(names::OTHERWISE)
                    && !matches!(self.next_kind(), TokenKind::Colon | TokenKind::Comma));
            if is_else {
                self.bump();
                else_branch = Some(self.compound_from_list());
                break;
            }
            if self.at_list_end() {
                break;
            }
            let start = self.position;
            arms.push(self.case_arm());
            if self.eat(TokenKind::Semicolon) || self.at_list_end() {
                continue;
            }
            self.error_expected(";");
            self.skip_to_statement(start);
        }
        self.expect_end();
        StatementKind::Case {
            selector,
            arms,
            else_branch,
        }
    }

    fn case_arm(&mut self) -> CaseArm {
        let start = self.position;
        let mut labels = Vec::new();
        loop {
            labels.push(self.range_expression());
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        let body = if self.expect(TokenKind::Colon) {
            self.statement()
        } else {
            while !self.at_statement_boundary()
                && !matches!(self.kind, TokenKind::Semicolon | TokenKind::Colon)
            {
                self.bump();
            }
            if self.eat(TokenKind::Colon) {
                self.synchronized();
                self.statement()
            } else {
                self.push_statement(self.position, StatementKind::Error)
            }
        };
        CaseArm {
            span: self.span_from(start),
            labels,
            body,
        }
    }

    fn repeat_statement(&mut self) -> StatementKind {
        self.bump();
        self.open_repeats += 1;
        let body = self.compound_from_list();
        self.open_repeats -= 1;
        self.synchronized();
        let condition = if self.expect_keyword(Keyword::Until) {
            self.expression()
        } else {
            self.push_expression(self.position, ExpressionKind::Error)
        };
        StatementKind::Repeat { body, condition }
    }

    fn for_statement(&mut self) -> StatementKind {
        self.bump();
        let is_inline = matches!(self.kind, TokenKind::Keyword(Keyword::Var | Keyword::Const));
        let variable = if is_inline {
            self.report_inline_declaration();
            let start = self.position;
            self.bump();
            let name_token = self.position;
            let name = self.name_at(name_token);
            if !self.eat(TokenKind::Identifier) {
                self.error_expected("identifier");
            }
            let mut variable = VariableDeclaration {
                kind: VariableKind::Inline,
                ty: None,
                value: None,
                absolute: None,
                directives: List::default(),
            };
            let kind = DeclarationKind::Variable(variable.clone());
            let id = self.push_declaration(start, name, name_token, kind);
            if self.eat(TokenKind::Colon) {
                variable.ty = Some(self.type_expression());
            }
            let kind = DeclarationKind::Variable(variable);
            self.finish_declaration(id, kind, List::default(), List::default());
            ForVariable::Inline(id)
        } else {
            ForVariable::Existing(self.designator())
        };

        if self.eat_keyword(Keyword::In) {
            let collection = self.expression();
            self.expect_statement_keyword(Keyword::Do);
            let body = self.statement();
            return StatementKind::ForIn {
                variable,
                collection,
                body,
            };
        }
        let mut down = false;
        let missing = |this: &mut Self| this.push_expression(this.position, ExpressionKind::Error);
        let (from, to);
        if self.expect(TokenKind::Assign) {
            from = self.expression();
            down = self.at_keyword(Keyword::DownTo);
            if down || self.at_keyword(Keyword::To) {
                self.bump();
                to = self.expression();
            } else {
                self.error_expected("TO");
                to = missing(self);
            }
        } else {
            from = missing(self);
            to = missing(self);
        }
        self.expect_statement_keyword(Keyword::Do);
        let body = self.statement();
        StatementKind::For {
            variable,
            from,
            to,
            down,
            body,
        }
    }

    fn try_statement(&mut self) -> StatementKind {
        let column = self.line_indentation(self.position);
        self.bump();
        self.open_tries += 1;
        let body = self.compound_from_list();
        self.open_tries -= 1;
        self.synchronized();
        if self.eat_keyword(Keyword::Finally) {
            let finally = self.compound_from_list();
            self.expect_end();
            return StatementKind::TryFinally { body, finally };
        }

        let mut handlers = Vec::new();
        let mut default_handler = None;
        let mut has_end = true;
        if self.expect_keyword(Keyword::Except) {
            while self.at_exception_handler() {
                self.synchronized();
                handlers.push(self.exception_handler());
                if !self.eat(TokenKind::Semicolon) {
                    if !self.at_exception_handler() && !self.at_list_end() {
                        self.error_expected(";");
                    }
                    if self.at_exception_handler() {
                        self.error_expected(";");
                    }
                }
                while self.eat(TokenKind::Semicolon) {}
            }
            self.synchronized();
            if !handlers.is_empty() && self.eat_keyword(Keyword::Else) {
                default_handler = Some(self.compound_from_list());
            } else if handlers.is_empty() || !self.at_keyword(Keyword::End) {
                default_handler = Some(self.compound_from_list());
            }
        } else if self.indentation_recovery {
            // An unfinished `try` must not take the `end` of the enclosing block.
            has_end = self.line_indentation(self.position) >= column;
        }
        if has_end {
            self.expect_end();
        }
        StatementKind::TryExcept {
            body,
            handlers,
            default_handler,
        }
    }

    fn at_exception_handler(&self) -> bool {
        self.at_word(names::ON) && self.next_kind() == TokenKind::Identifier
    }

    /// `on E: Exception do ...`
    fn exception_handler(&mut self) -> ExceptionHandler {
        let start = self.position;
        self.bump();
        let mut variable = None;
        if self.next_kind() == TokenKind::Colon {
            let name_token = self.position;
            let name = self.name_at(name_token);
            let declaration = VariableDeclaration {
                kind: VariableKind::ExceptionVariable,
                ty: None,
                value: None,
                absolute: None,
                directives: List::default(),
            };
            let kind = DeclarationKind::Variable(declaration.clone());
            let id = self.push_declaration(name_token, name, name_token, kind);
            self.bump();
            self.bump();
            variable = Some((id, declaration));
        }
        let exception_type = self.type_expression();
        let variable = variable.map(|(id, declaration)| {
            let kind = DeclarationKind::Variable(VariableDeclaration {
                ty: Some(exception_type),
                ..declaration
            });
            self.finish_declaration(id, kind, List::default(), List::default());
            id
        });
        self.expect_statement_keyword(Keyword::Do);
        let body = self.statement();
        ExceptionHandler {
            span: self.span_from(start),
            variable,
            exception_type,
            body,
        }
    }

    /// `raise E.Create('') at Address, Frame`
    fn raise_statement(&mut self) -> StatementKind {
        self.bump();
        let mut at = Vec::new();
        if self.kind == TokenKind::Semicolon || self.at_list_end() {
            return StatementKind::Raise {
                exception: None,
                at,
            };
        }
        let exception = Some(self.expression());
        if self.eat_word(names::AT) {
            loop {
                at.push(self.expression());
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
        }
        StatementKind::Raise { exception, at }
    }

    fn assembler_statement(&mut self) -> StatementKind {
        self.bump();
        while self.eat(TokenKind::AsmText) {}
        self.expect_keyword(Keyword::End);
        if self.kind == TokenKind::LeftBracket {
            // `asm ... end ['eax', 'ebx'];`: the registers which the code changes.
            self.skip_parentheses();
        }
        StatementKind::Assembler
    }

    pub(super) fn allows_inline_declarations(&self) -> bool {
        self.switches_at(self.position)
            .switches
            .contains(ModeSwitches::INLINE_VARIABLES)
    }

    fn report_inline_declaration(&mut self) {
        if !self.allows_inline_declarations() {
            self.error_illegal_expression();
            self.synchronized();
        }
    }

    /// `var A, B: Integer := 1;` as a statement.
    fn inline_declaration(&mut self) -> StatementKind {
        self.report_inline_declaration();
        let section_start = self.position;
        let kind = if self.at_keyword(Keyword::Const) {
            VariableKind::InlineConstant
        } else {
            VariableKind::Inline
        };
        self.bump();
        let mut variable = VariableDeclaration {
            kind,
            ty: None,
            value: None,
            absolute: None,
            directives: List::default(),
        };
        let mut declarations = Vec::new();
        loop {
            let start = if declarations.is_empty() {
                section_start
            } else {
                self.position
            };
            let Some((name, name_token)) = self.expect_identifier() else {
                break;
            };
            let kind = DeclarationKind::Variable(variable.clone());
            declarations.push(self.push_declaration(start, name, name_token, kind));
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        if self.eat(TokenKind::Colon) {
            variable.ty = Some(self.type_expression());
        }
        if self.eat(TokenKind::Assign) || self.eat(TokenKind::Equal) {
            variable.value = Some(self.expression());
        }
        for id in &declarations {
            self.finish_declaration(
                *id,
                DeclarationKind::Variable(variable.clone()),
                List::default(),
                List::default(),
            );
        }
        StatementKind::InlineDeclaration(declarations)
    }
}
