use super::{
    super::{
        ast::{
            Argument, BinaryOperator, ExpressionId, ExpressionKind, FieldValue, List, UnaryOperator,
        },
        name::{Name, names},
        token::{Keyword, TokenIndex, TokenKind},
    },
    MAX_LOOKAHEAD, Parser,
};

/// Binding strength of the binary operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Level {
    Comparison,
    Additive,
    Multiplicative,
    Power,
    /// An operand without any binary operator.
    Factor,
}

impl Level {
    fn next(self) -> Self {
        match self {
            Level::Comparison => Level::Additive,
            Level::Additive => Level::Multiplicative,
            Level::Multiplicative => Level::Power,
            Level::Power | Level::Factor => Level::Factor,
        }
    }
}

/// How far the scan for the end of generic arguments looks ahead.
const MAX_TYPE_ARGUMENT_TOKENS: usize = 500;

impl Parser {
    pub(super) fn expression(&mut self) -> ExpressionId {
        self.binary_expression(Level::Comparison)
    }

    /// `a` or `a..b`
    pub(super) fn range_expression(&mut self) -> ExpressionId {
        let start = self.position;
        let low = self.expression();
        if !self.eat(TokenKind::DotDot) {
            return low;
        }
        let high = self.expression();
        self.push_expression(start, ExpressionKind::Range { low, high })
    }

    /// The value of a typed constant or initialized variable, in which parentheses enclose the
    /// elements of an array or the fields of a record.
    pub(super) fn constant_value(&mut self, is_array: bool) -> ExpressionId {
        let is_constant_value = std::mem::replace(&mut self.is_constant_value, true);
        let start = self.position;
        let value = self.expression();
        self.is_constant_value = is_constant_value;

        // `(1)` is an array with a single element when the type says so.
        let single_element =
            self.expressions
                .get(value)
                .and_then(|expression| match expression.kind {
                    ExpressionKind::Parenthesized(element)
                        if is_array && expression.span.start.0 as usize == start =>
                    {
                        Some(element)
                    }
                    _ => None,
                });
        if let Some(element) = single_element
            && let Some(expression) = self.expressions.get_mut(value)
        {
            expression.kind = ExpressionKind::ArrayConstant(vec![element]);
        }
        value
    }

    pub(super) fn binary_expression(&mut self, minimum: Level) -> ExpressionId {
        let start = self.position;
        if !self.enter() {
            return self.push_expression(start, ExpressionKind::Error);
        }
        let mut left = self.prefix_expression();
        while let Some((operator, level, token_count)) = self.binary_operator() {
            if level < minimum {
                break;
            }
            for _ in 0..token_count {
                self.bump();
            }
            let right = self.binary_expression(level.next());
            left = self.push_expression(
                start,
                ExpressionKind::Binary {
                    operator,
                    left,
                    right,
                },
            );
        }
        self.leave();
        left
    }

    fn binary_operator(&self) -> Option<(BinaryOperator, Level, usize)> {
        let (operator, level) = match self.kind {
            TokenKind::Equal => (BinaryOperator::Equal, Level::Comparison),
            TokenKind::NotEqual => (BinaryOperator::NotEqual, Level::Comparison),
            TokenKind::Less => (BinaryOperator::Less, Level::Comparison),
            TokenKind::LessEqual => (BinaryOperator::LessEqual, Level::Comparison),
            TokenKind::GreaterEqual => (BinaryOperator::GreaterEqual, Level::Comparison),
            TokenKind::Greater => {
                if self.next_kind() == TokenKind::Greater && self.is_adjacent(self.position + 1) {
                    return Some((BinaryOperator::ShiftRight, Level::Multiplicative, 2));
                }
                (BinaryOperator::Greater, Level::Comparison)
            }
            TokenKind::Plus => (BinaryOperator::Add, Level::Additive),
            TokenKind::Minus => (BinaryOperator::Subtract, Level::Additive),
            TokenKind::Star => (BinaryOperator::Multiply, Level::Multiplicative),
            TokenKind::Slash => (BinaryOperator::Divide, Level::Multiplicative),
            TokenKind::Power => (BinaryOperator::Power, Level::Power),
            TokenKind::ShiftLeft => (BinaryOperator::ShiftLeft, Level::Multiplicative),
            TokenKind::ShiftRight => (BinaryOperator::ShiftRight, Level::Multiplicative),
            TokenKind::SymmetricDifference => {
                (BinaryOperator::SymmetricDifference, Level::Multiplicative)
            }
            TokenKind::Keyword(keyword) => match keyword {
                Keyword::And => (BinaryOperator::And, Level::Multiplicative),
                Keyword::Or => (BinaryOperator::Or, Level::Additive),
                Keyword::Xor => (BinaryOperator::Xor, Level::Additive),
                Keyword::Div => (BinaryOperator::IntegerDivide, Level::Multiplicative),
                Keyword::Mod => (BinaryOperator::Modulo, Level::Multiplicative),
                Keyword::Shl => (BinaryOperator::ShiftLeft, Level::Multiplicative),
                Keyword::Shr => (BinaryOperator::ShiftRight, Level::Multiplicative),
                Keyword::As => (BinaryOperator::As, Level::Multiplicative),
                Keyword::In => (BinaryOperator::In, Level::Comparison),
                Keyword::Is => {
                    if self.next_kind() == TokenKind::Keyword(Keyword::Not) {
                        return Some((BinaryOperator::IsNot, Level::Comparison, 2));
                    }
                    (BinaryOperator::Is, Level::Comparison)
                }
                Keyword::Not if self.next_kind() == TokenKind::Keyword(Keyword::In) => {
                    return Some((BinaryOperator::NotIn, Level::Comparison, 2));
                }
                _ => return None,
            },
            _ => return None,
        };
        Some((operator, level, 1))
    }

    fn prefix_expression(&mut self) -> ExpressionId {
        let start = self.position;
        let (operator, level) = match self.kind {
            TokenKind::Identifier => return self.designator(),
            TokenKind::Minus => (UnaryOperator::Minus, Level::Power),
            TokenKind::Plus => (UnaryOperator::Plus, Level::Power),
            TokenKind::Keyword(Keyword::Not) => (UnaryOperator::Not, Level::Factor),
            TokenKind::At => {
                if self.next_kind() == TokenKind::At && self.is_adjacent(self.position + 1) {
                    self.bump();
                    (UnaryOperator::DoubleAddressOf, Level::Factor)
                } else {
                    (UnaryOperator::AddressOf, Level::Factor)
                }
            }
            TokenKind::Keyword(Keyword::If) => return self.conditional_expression(),
            _ => return self.designator(),
        };
        self.bump();
        // `@Foo` in a typed constant is not the start of a nested structure.
        let operand = self.binary_expression(level);
        self.push_expression(start, ExpressionKind::Unary { operator, operand })
    }

    /// `if Condition then A else B` of Delphi 13.
    fn conditional_expression(&mut self) -> ExpressionId {
        let start = self.position;
        self.bump();
        let condition = self.expression();
        self.expect_keyword(Keyword::Then);
        let then_value = self.expression();
        self.expect_keyword(Keyword::Else);
        let else_value = self.expression();
        self.push_expression(
            start,
            ExpressionKind::Conditional {
                condition,
                then_value,
                else_value,
            },
        )
    }

    /// An operand with everything that can follow it: `Foo.Bar[1]^(2)`.
    pub(super) fn designator(&mut self) -> ExpressionId {
        // `A.B.C` nests in the first operand, where the readers of the tree follow it recursively.
        const MAX_SUFFIXES: usize = 500;
        let start = self.position;
        let mut is_specialized = false;
        let mut base = self.primary(&mut is_specialized);
        for _ in 0..MAX_SUFFIXES {
            match self.kind {
                TokenKind::Dot => base = self.member(start, base, &mut is_specialized),
                TokenKind::LeftParen if self.is_callable(base) => {
                    let arguments = self.arguments();
                    base = self.push_expression(start, ExpressionKind::Call { base, arguments });
                }
                TokenKind::LeftBracket if self.is_indexable(base) => {
                    self.bump();
                    let arguments = self.elements();
                    base = self.push_expression(start, ExpressionKind::Index { base, arguments });
                }
                TokenKind::Caret => {
                    self.bump();
                    base = self.push_expression(start, ExpressionKind::Dereference(base));
                }
                TokenKind::Less
                    if is_specialized
                        || (self.may_have_type_arguments(base)
                            && self.looks_like_type_arguments(self.position, false)) =>
                {
                    is_specialized = false;
                    let arguments = self.type_arguments();
                    base =
                        self.push_expression(start, ExpressionKind::Specialize { base, arguments });
                }
                TokenKind::NotEqual
                    if (is_specialized
                        || (self.may_have_type_arguments(base)
                            && self.is_delphi_mode(self.position)))
                        && matches!(
                            self.next_kind(),
                            TokenKind::RightParen | TokenKind::Comma | TokenKind::Semicolon
                        ) =>
                {
                    // `TypeInfo(TFoo<>)`
                    is_specialized = false;
                    self.bump();
                    base = self.push_expression(
                        start,
                        ExpressionKind::Specialize {
                            base,
                            arguments: List::default(),
                        },
                    );
                }
                _ => return base,
            }
        }
        self.error(|_| "Too many nested levels".to_string());
        base
    }

    fn is_callable(&self, base: ExpressionId) -> bool {
        self.expressions.get(base).is_some_and(|expression| {
            matches!(
                expression.kind,
                ExpressionKind::Name(_)
                    | ExpressionKind::Member { .. }
                    | ExpressionKind::Index { .. }
                    | ExpressionKind::Call { .. }
                    | ExpressionKind::Dereference(_)
                    | ExpressionKind::Specialize { .. }
                    | ExpressionKind::Inherited { .. }
                    | ExpressionKind::Parenthesized(_)
                    | ExpressionKind::AnonymousProcedure(_)
                    | ExpressionKind::Type(_)
            )
        })
    }

    fn is_indexable(&self, base: ExpressionId) -> bool {
        self.expressions.get(base).is_some_and(|expression| {
            !matches!(
                expression.kind,
                ExpressionKind::Integer
                    | ExpressionKind::Float
                    | ExpressionKind::SetConstructor(_)
                    | ExpressionKind::Error
            )
        })
    }

    fn may_have_type_arguments(&self, base: ExpressionId) -> bool {
        self.expressions.get(base).is_some_and(|expression| {
            matches!(
                expression.kind,
                ExpressionKind::Name(_)
                    | ExpressionKind::Member { .. }
                    | ExpressionKind::Inherited { .. }
            )
        })
    }

    fn primary(&mut self, is_specialized: &mut bool) -> ExpressionId {
        let start = self.position;
        let kind = match self.kind {
            TokenKind::Identifier => {
                if self.next_kind() == TokenKind::Identifier && self.at_word(names::SPECIALIZE) {
                    self.bump();
                    *is_specialized = true;
                } else if self.next_kind() == TokenKind::Assign
                    && self
                        .statement_start
                        .is_some_and(|start| start != self.position)
                    && self.is_first_on_line(self.position)
                    && !matches!(
                        self.kind_at(self.position.saturating_sub(1)),
                        TokenKind::Keyword(Keyword::For)
                    )
                {
                    // `A := ` with the next assignment on the following line.
                    self.error_illegal_expression();
                    return self.push_expression(start, ExpressionKind::Error);
                }
                let name = self.name_at(self.position);
                self.bump();
                ExpressionKind::Name(name)
            }
            TokenKind::Integer => {
                self.bump();
                ExpressionKind::Integer
            }
            TokenKind::Float => {
                self.bump();
                ExpressionKind::Float
            }
            TokenKind::String => {
                self.bump();
                ExpressionKind::String
            }
            TokenKind::LeftParen => return self.parenthesized(),
            TokenKind::LeftBracket => {
                self.bump();
                ExpressionKind::SetConstructor(self.elements())
            }
            TokenKind::Caret => {
                let ty = self.type_expression();
                ExpressionKind::Type(ty)
            }
            TokenKind::Keyword(keyword) => match keyword {
                Keyword::Nil => {
                    self.bump();
                    ExpressionKind::Nil
                }
                Keyword::String | Keyword::File => {
                    self.bump();
                    ExpressionKind::Name(Name::of_keyword(keyword))
                }
                Keyword::Inherited => {
                    self.bump();
                    let mut name = None;
                    if self.kind == TokenKind::Identifier && !self.is_next_statement() {
                        if self.at_word(names::SPECIALIZE)
                            && self.next_kind() == TokenKind::Identifier
                        {
                            self.bump();
                            *is_specialized = true;
                        }
                        name = Some((self.name_at(self.position), self.index()));
                        self.bump();
                    }
                    ExpressionKind::Inherited { name }
                }
                Keyword::Procedure | Keyword::Function => {
                    if self.at_named_procedure() {
                        return self.missing_expression();
                    }
                    let declaration = self.anonymous_procedure();
                    ExpressionKind::AnonymousProcedure(declaration)
                }
                Keyword::Array
                | Keyword::Set
                | Keyword::Packed
                | Keyword::Record
                | Keyword::Class => {
                    let ty = self.type_expression();
                    ExpressionKind::Type(ty)
                }
                _ => return self.missing_expression(),
            },
            _ => return self.missing_expression(),
        };
        self.push_expression(start, kind)
    }

    fn missing_expression(&mut self) -> ExpressionId {
        self.error_illegal_expression();
        self.push_expression(self.position, ExpressionKind::Error)
    }

    /// Whether the identifier behind an unfinished `Foo.` or `inherited` rather is the start of the
    /// next statement: it is on another line and not indented further.
    fn is_next_statement(&self) -> bool {
        let Some(statement_start) = self.statement_start else {
            return false;
        };
        if self.is_adjacent(self.position) {
            return false;
        }
        let is_statement = matches!(
            self.next_kind(),
            TokenKind::Assign
                | TokenKind::PlusAssign
                | TokenKind::MinusAssign
                | TokenKind::StarAssign
                | TokenKind::SlashAssign
                | TokenKind::Dot
                | TokenKind::LeftParen
                | TokenKind::LeftBracket
                | TokenKind::Caret
                | TokenKind::Semicolon
                | TokenKind::Colon
        );
        is_statement
            && self.is_outdented(self.position, self.line_indentation(statement_start))
            && self.position > statement_start
    }

    fn member(
        &mut self,
        start: usize,
        base: ExpressionId,
        is_specialized: &mut bool,
    ) -> ExpressionId {
        self.bump();
        if self.next_kind() == TokenKind::Identifier && self.at_word(names::SPECIALIZE) {
            self.bump();
            *is_specialized = true;
        }
        let name_token = self.index();
        let is_name = match self.kind {
            TokenKind::Identifier => !self.is_next_statement(),
            TokenKind::Keyword(keyword) => {
                self.is_adjacent(self.position)
                    && (keyword != Keyword::End
                        || !matches!(
                            self.next_kind(),
                            TokenKind::Semicolon | TokenKind::Dot | TokenKind::EndOfFile
                        ))
            }
            _ => false,
        };
        let name = if is_name {
            let name = self.name_at(self.position);
            self.bump();
            name
        } else {
            if self.kind == TokenKind::Identifier && self.next_kind() == TokenKind::LeftParen {
                // `Foo.` in front of a line with `Bar(1);` is valid code too, though rare. The tree
                // is made for the unfinished `Foo.`, without calling it an error.
                self.recovering = true;
            } else {
                self.error_expected("identifier");
            }
            Name::EMPTY
        };
        self.push_expression(
            start,
            ExpressionKind::Member {
                base,
                name,
                name_token,
            },
        )
    }

    /// `Name := value` is a named argument. On a new line it is one only when the value is
    /// followed by `,` or `)`, so that `Foo(a,` / `Baz := 1;` stays two statements.
    fn at_named_argument(&self) -> bool {
        if self.next_kind() != TokenKind::Assign
            || !matches!(self.kind, TokenKind::Identifier | TokenKind::Keyword(_))
        {
            return false;
        }
        if !self.is_first_on_line(self.position) {
            return true;
        }
        let mut depth = 0usize;
        let mut position = self.position + 2;
        loop {
            match self.kind_at(position) {
                TokenKind::LeftParen | TokenKind::LeftBracket => depth += 1,
                TokenKind::RightParen if depth == 0 => return true,
                TokenKind::RightParen | TokenKind::RightBracket => {
                    depth = depth.saturating_sub(1);
                }
                TokenKind::Comma if depth == 0 => return true,
                TokenKind::Semicolon | TokenKind::EndOfFile if depth == 0 => return false,
                TokenKind::EndOfFile => return false,
                _ => {}
            }
            position += 1;
        }
    }

    /// `(a, Name := b, c:10:2)`
    fn arguments(&mut self) -> Vec<Argument> {
        let is_constant_value = std::mem::take(&mut self.is_constant_value);
        self.bump();
        let mut arguments = Vec::new();
        loop {
            if self.kind == TokenKind::RightParen && arguments.is_empty() {
                break;
            }
            if arguments.is_empty() && self.at_arguments_end() {
                break;
            }
            let mut name = None;
            if self.at_named_argument() {
                name = Some(self.index());
                self.bump();
                self.bump();
            }
            let value = if self.kind == TokenKind::Comma {
                // `Open(FileName, , True)`: OLE automation allows leaving out arguments.
                self.push_expression(self.position, ExpressionKind::Error)
            } else {
                self.expression()
            };
            let mut format = Vec::new();
            while self.eat(TokenKind::Colon) {
                format.push(self.expression());
            }
            arguments.push(Argument {
                name,
                value,
                format: format.into(),
            });
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.closing_parenthesis();
        self.is_constant_value = is_constant_value;
        arguments
    }

    /// The code ends inside of the parentheses.
    fn at_arguments_end(&self) -> bool {
        matches!(
            self.kind,
            TokenKind::Semicolon
                | TokenKind::EndOfFile
                | TokenKind::Keyword(
                    Keyword::Begin
                        | Keyword::End
                        | Keyword::Then
                        | Keyword::Do
                        | Keyword::Else
                        | Keyword::Until
                        | Keyword::Except
                        | Keyword::Finally
                )
        )
    }

    /// Expects the `)` behind arguments. When something else is in the way, skips it if the
    /// parenthesis still follows in the same statement.
    fn closing_parenthesis(&mut self) {
        if self.expect(TokenKind::RightParen) {
            return;
        }
        let mut level = 0usize;
        for position in self.position..self.position + MAX_LOOKAHEAD {
            match self.kind_at(position) {
                TokenKind::LeftParen | TokenKind::LeftBracket => level += 1,
                TokenKind::RightParen if level == 0 => {
                    self.move_to(position + 1);
                    return;
                }
                TokenKind::RightParen | TokenKind::RightBracket => {
                    level = level.saturating_sub(1);
                }
                TokenKind::Semicolon | TokenKind::EndOfFile | TokenKind::Assign => return,
                TokenKind::Keyword(keyword)
                    if !matches!(
                        keyword,
                        Keyword::Nil
                            | Keyword::Not
                            | Keyword::And
                            | Keyword::Or
                            | Keyword::Xor
                            | Keyword::Div
                            | Keyword::Mod
                            | Keyword::Shl
                            | Keyword::Shr
                            | Keyword::In
                            | Keyword::Is
                            | Keyword::As
                            | Keyword::String
                    ) =>
                {
                    return;
                }
                _ => {}
            }
        }
    }

    /// `a, b..c]` behind the opening bracket.
    fn elements(&mut self) -> Vec<ExpressionId> {
        let mut elements = Vec::new();
        loop {
            if self.kind == TokenKind::RightBracket {
                break;
            }
            if elements.is_empty() && self.at_arguments_end() {
                break;
            }
            let start = self.position;
            let mut element = self.range_expression();
            if self.eat(TokenKind::Colon) {
                // `MemL[$40:$6C]`: a real mode address.
                let high = self.expression();
                let kind = ExpressionKind::Range { low: element, high };
                element = self.push_expression(start, kind);
            }
            elements.push(element);
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect(TokenKind::RightBracket);
        elements
    }

    fn parenthesized(&mut self) -> ExpressionId {
        let start = self.position;
        self.bump();
        if !self.is_constant_value {
            let expression = self.expression();
            self.closing_parenthesis();
            return self.push_expression(start, ExpressionKind::Parenthesized(expression));
        }

        if self.eat(TokenKind::RightParen) {
            return self.push_expression(start, ExpressionKind::ArrayConstant(Vec::new()));
        }
        if self.kind == TokenKind::Identifier && self.next_kind() == TokenKind::Colon {
            let fields = self.field_values();
            self.expect(TokenKind::RightParen);
            return self.push_expression(start, ExpressionKind::RecordConstant(fields));
        }
        let first = self.expression();
        if self.kind != TokenKind::Comma {
            self.closing_parenthesis();
            return self.push_expression(start, ExpressionKind::Parenthesized(first));
        }
        let mut elements = vec![first];
        while self.eat(TokenKind::Comma) {
            if self.kind == TokenKind::RightParen || self.at_arguments_end() {
                self.error_illegal_expression();
                break;
            }
            elements.push(self.expression());
        }
        self.closing_parenthesis();
        self.push_expression(start, ExpressionKind::ArrayConstant(elements))
    }

    /// `X: 1; Y: (1, 2)`
    fn field_values(&mut self) -> Vec<FieldValue> {
        let mut fields = Vec::new();
        while self.kind == TokenKind::Identifier {
            let name = self.name_at(self.position);
            let name_token: TokenIndex = self.index();
            self.bump();
            if !self.expect(TokenKind::Colon) {
                break;
            }
            let value = self.expression();
            fields.push(FieldValue {
                name,
                name_token,
                value,
            });
            // Mac Pascal separates the fields with commas.
            if !self.eat(TokenKind::Semicolon) && !self.eat(TokenKind::Comma) {
                break;
            }
        }
        fields
    }

    /// Decides whether the `<` at a position starts generic arguments or is a comparison. Like the
    /// Delphi compiler it looks for something that can be read as a list of types up to a `>`, and
    /// at the token behind it.
    pub(super) fn looks_like_type_arguments(&self, position: usize, is_declaration: bool) -> bool {
        match self.kind_at(position + 1) {
            TokenKind::Identifier
            | TokenKind::Integer
            | TokenKind::Caret
            | TokenKind::Keyword(Keyword::String | Keyword::Array | Keyword::File) => {}
            _ => return false,
        }
        let end = position + MAX_TYPE_ARGUMENT_TOKENS;
        let mut position = position + 1;
        let mut level = 1usize;
        let mut has_number = false;
        while position < end {
            // One argument.
            while matches!(self.kind_at(position), TokenKind::Caret) {
                position += 1;
            }
            match self.kind_at(position) {
                TokenKind::Identifier => {
                    if self.is_word(position, names::SPECIALIZE)
                        && self.kind_at(position + 1) == TokenKind::Identifier
                    {
                        position += 1;
                    }
                    position += 1;
                    while self.kind_at(position) == TokenKind::Dot
                        && matches!(
                            self.kind_at(position + 1),
                            TokenKind::Identifier | TokenKind::Keyword(_)
                        )
                    {
                        position += 2;
                    }
                }
                TokenKind::Integer => {
                    has_number = true;
                    position += 1;
                }
                TokenKind::Keyword(Keyword::String) => {
                    position += 1;
                    if self.kind_at(position) == TokenKind::LeftBracket
                        && self.kind_at(position + 2) == TokenKind::RightBracket
                    {
                        position += 3;
                    }
                }
                TokenKind::Keyword(Keyword::File) => position += 1,
                TokenKind::Keyword(Keyword::Array)
                    if self.kind_at(position + 1) == TokenKind::Keyword(Keyword::Of) =>
                {
                    position += 2;
                    continue;
                }
                _ => return false,
            }
            // What separates it from the next one.
            loop {
                match self.kind_at(position) {
                    TokenKind::Less => {
                        level += 1;
                        position += 1;
                        break;
                    }
                    TokenKind::Comma => {
                        position += 1;
                        break;
                    }
                    TokenKind::Colon | TokenKind::Semicolon if is_declaration => {
                        return true;
                    }
                    TokenKind::Greater => {
                        level -= 1;
                        position += 1;
                        if level == 0 {
                            return is_declaration
                                || self.can_follow_type_arguments(position, has_number);
                        }
                        while self.kind_at(position) == TokenKind::Dot
                            && self.kind_at(position + 1) == TokenKind::Identifier
                        {
                            position += 2;
                        }
                    }
                    TokenKind::GreaterEqual if is_declaration && level == 1 => return true,
                    _ => return false,
                }
            }
        }
        false
    }

    fn can_follow_type_arguments(&self, position: usize, has_number: bool) -> bool {
        match self.kind_at(position) {
            // `F(A < B, C > (D))` is ambiguous. Without generic calls it is a comparison.
            TokenKind::LeftParen | TokenKind::LeftBracket => {
                !has_number && self.is_delphi_mode(position)
            }
            TokenKind::Dot
            | TokenKind::RightParen
            | TokenKind::RightBracket
            | TokenKind::Comma
            | TokenKind::Semicolon
            | TokenKind::Colon
            | TokenKind::Equal
            | TokenKind::NotEqual
            | TokenKind::Caret
            | TokenKind::EndOfFile => true,
            TokenKind::Keyword(keyword) => !matches!(
                keyword,
                Keyword::Nil
                    | Keyword::Not
                    | Keyword::Inherited
                    | Keyword::String
                    | Keyword::Function
                    | Keyword::Procedure
                    | Keyword::If
            ),
            _ => false,
        }
    }
}
