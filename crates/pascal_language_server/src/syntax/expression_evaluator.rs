//! Evaluates the conditions of `{$IF ...}` and `{$ELSEIF ...}`.
//!
//! Parts which depend on declarations of other units can not always be computed. They evaluate to
//! [`Value::Unknown`], which `and` and `or` treat like SQL's `NULL`, so that
//! `defined(FPC) and (SomeConstant > 3)` is still false for Delphi.

use std::{cell::Cell, sync::Arc};

/// What the expression can ask about the state of the compilation.
pub trait EvaluationContext {
    fn is_defined(&self, name: &str) -> bool;
    /// The text of a macro, or of a predefined constant such as `CompilerVersion`.
    fn macro_value(&self, name: &str) -> Option<Arc<str>>;
    /// The source text of a constant that is visible at the directive.
    fn constant_value(&self, name: &str) -> Option<Arc<str>>;
    fn is_declared(&self, name: &str) -> bool;
    fn is_switch_enabled(&self, letter: char) -> bool;
    fn size_of(&self, type_name: &str) -> Option<i64>;
    fn include_file_exists(&self, name: &str) -> bool;
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Boolean(bool),
    Integer(i64),
    Real(f64),
    String(Arc<str>),
    Set(Vec<i64>),
    Unknown,
}

impl Value {
    pub fn truth(&self) -> Option<bool> {
        match self {
            Value::Boolean(value) => Some(*value),
            Value::Integer(value) => Some(*value != 0),
            _ => None,
        }
    }

    fn number(&self) -> Option<f64> {
        match self {
            Value::Integer(value) => Some(*value as f64),
            Value::Real(value) => Some(*value),
            Value::Boolean(value) => Some(*value as i64 as f64),
            _ => None,
        }
    }

    fn integer(&self) -> Option<i64> {
        match self {
            Value::Integer(value) => Some(*value),
            Value::Boolean(value) => Some(*value as i64),
            _ => None,
        }
    }
}

/// The expression is not well-formed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidExpression;

type Result<T> = std::result::Result<T, InvalidExpression>;

pub fn evaluate(text: &str, context: &dyn EvaluationContext) -> Result<Value> {
    thread_local! {
        static DEPTH: Cell<usize> = const { Cell::new(0) };
    }
    DEPTH.with(|depth| {
        if depth.get() >= 16 {
            return Ok(Value::Unknown);
        }
        depth.set(depth.get() + 1);
        let result = (|| {
            let mut evaluator = Evaluator {
                tokens: tokenize(text)?,
                position: 0,
                context,
                depth: 0,
            };
            // Anything behind a complete expression is a comment for the compiler.
            evaluator.comparison()
        })();
        depth.set(depth.get().saturating_sub(1));
        result
    })
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Word(String),
    Integer(i64),
    Real(f64),
    String(Arc<str>),
    Symbol(&'static str),
}

fn tokenize(text: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut rest = text;
    loop {
        rest = rest.trim_start_matches(|character: char| character <= ' ');
        let Some(first) = rest.chars().next() else {
            return Ok(tokens);
        };
        let length = match first {
            _ if first == '_' || first.is_alphabetic() => {
                let length = rest
                    .find(|character: char| !(character == '_' || character.is_alphanumeric()))
                    .unwrap_or(rest.len());
                tokens.push(Token::Word(
                    rest.get(..length).unwrap_or_default().to_lowercase(),
                ));
                length
            }
            '0'..='9' | '$' | '%' | '&' => {
                let (token, length) = number(rest).ok_or(InvalidExpression)?;
                tokens.push(token);
                length
            }
            '\'' => {
                let content = rest.get(1..).unwrap_or_default();
                let end = content.find('\'').ok_or(InvalidExpression)?;
                tokens.push(Token::String(content.get(..end).unwrap_or_default().into()));
                end + 2
            }
            _ => {
                const SYMBOLS: &[&str] = &[
                    "<=", ">=", "<>", "(", ")", "[", "]", ",", ".", "+", "-", "*", "/", "=", "<",
                    ">",
                ];
                let symbol = SYMBOLS.iter().find(|symbol| rest.starts_with(**symbol));
                match symbol {
                    Some(symbol) => {
                        tokens.push(Token::Symbol(symbol));
                        symbol.len()
                    }
                    // Free text behind the condition, unless the condition itself is broken.
                    None if !tokens.is_empty() => return Ok(tokens),
                    None => return Err(InvalidExpression),
                }
            }
        };
        rest = rest.get(length..).unwrap_or_default();
    }
}

fn number(text: &str) -> Option<(Token, usize)> {
    let (radix, prefix) = match text.as_bytes().first()? {
        b'$' => (16, 1),
        b'%' => (2, 1),
        b'&' => (8, 1),
        _ => (10, 0),
    };
    let digits = text.get(prefix..)?;
    let length = digits
        .find(|character: char| !(character.is_digit(radix) || character == '_'))
        .unwrap_or(digits.len());
    let mut end = prefix + length;
    if radix == 10 {
        let mut is_real = false;
        let bytes = text.as_bytes();
        let digit_at = |position: usize| bytes.get(position).is_some_and(u8::is_ascii_digit);
        if bytes.get(end) == Some(&b'.') && digit_at(end + 1) {
            is_real = true;
            end += 1;
            while digit_at(end) {
                end += 1;
            }
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let sign = matches!(bytes.get(end + 1), Some(b'+' | b'-')) as usize;
            if digit_at(end + 1 + sign) {
                is_real = true;
                end += 1 + sign;
                while digit_at(end) {
                    end += 1;
                }
            }
        }
        if is_real {
            let value = text.get(..end)?.replace('_', "").parse().ok()?;
            return Some((Token::Real(value), end));
        }
    }
    let digits = digits.get(..length)?.replace('_', "");
    let value = u64::from_str_radix(&digits, radix).ok()?;
    Some((Token::Integer(value as i64), end))
}

struct Evaluator<'a> {
    tokens: Vec<Token>,
    position: usize,
    context: &'a dyn EvaluationContext,
    depth: u32,
}

const MAX_DEPTH: u32 = 64;

impl Evaluator<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.position)
    }

    fn at_symbol(&self, symbol: &str) -> bool {
        matches!(self.peek(), Some(Token::Symbol(found)) if *found == symbol)
    }

    fn eat_symbol(&mut self, symbol: &str) -> bool {
        let found = self.at_symbol(symbol);
        if found {
            self.position += 1;
        }
        found
    }

    fn expect_symbol(&mut self, symbol: &str) -> Result<()> {
        if self.eat_symbol(symbol) {
            Ok(())
        } else {
            Err(InvalidExpression)
        }
    }

    /// Consumes the next token when it is one of the operators.
    fn operator(
        &mut self,
        symbols: &[&'static str],
        words: &[&'static str],
    ) -> Option<&'static str> {
        let operator = match self.peek()? {
            Token::Symbol(symbol) => symbols.iter().find(|candidate| *candidate == symbol),
            Token::Word(word) => words.iter().find(|candidate| *candidate == word),
            _ => None,
        }?;
        self.position += 1;
        Some(operator)
    }

    fn comparison(&mut self) -> Result<Value> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(InvalidExpression);
        }
        let mut left = self.sum()?;
        while let Some(operator) = self.operator(&["=", "<>", "<=", ">=", "<", ">"], &["in"]) {
            let right = self.sum()?;
            left = compare(operator, &left, &right);
        }
        self.depth -= 1;
        Ok(left)
    }

    fn sum(&mut self) -> Result<Value> {
        let mut left = self.product()?;
        while let Some(operator) = self.operator(&["+", "-"], &["or", "xor"]) {
            let right = self.product()?;
            left = arithmetic(operator, &left, &right);
        }
        Ok(left)
    }

    fn product(&mut self) -> Result<Value> {
        let mut left = self.factor()?;
        while let Some(operator) = self.operator(&["*", "/"], &["and", "div", "mod", "shl", "shr"])
        {
            let right = self.factor()?;
            left = arithmetic(operator, &left, &right);
        }
        Ok(left)
    }

    fn factor(&mut self) -> Result<Value> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(InvalidExpression);
        }
        let token = self.peek().cloned().ok_or(InvalidExpression)?;
        self.position += 1;
        let value = match token {
            Token::Integer(value) => Value::Integer(value),
            Token::Real(value) => Value::Real(value),
            Token::String(value) => Value::String(value),
            Token::Symbol("(") => {
                let value = self.comparison()?;
                self.expect_symbol(")")?;
                value
            }
            Token::Symbol("-") => match self.factor()? {
                Value::Integer(value) => Value::Integer(value.wrapping_neg()),
                Value::Real(value) => Value::Real(-value),
                _ => Value::Unknown,
            },
            Token::Symbol("+") => self.factor()?,
            Token::Symbol("[") => {
                let mut elements = Vec::new();
                let mut is_known = true;
                while !self.at_symbol("]") {
                    match self.sum()?.integer() {
                        Some(element) => elements.push(element),
                        None => is_known = false,
                    }
                    if !self.eat_symbol(",") {
                        break;
                    }
                }
                self.expect_symbol("]")?;
                if is_known {
                    Value::Set(elements)
                } else {
                    Value::Unknown
                }
            }
            Token::Symbol(_) => return Err(InvalidExpression),
            Token::Word(word) => self.word(&word)?,
        };
        self.depth -= 1;
        Ok(value)
    }

    fn word(&mut self, word: &str) -> Result<Value> {
        Ok(match word {
            "not" => match self.factor()? {
                Value::Boolean(value) => Value::Boolean(!value),
                Value::Integer(value @ (0 | 1)) => Value::Boolean(value == 0),
                Value::Integer(value) => Value::Integer(!value),
                _ => Value::Unknown,
            },
            "and" | "or" | "xor" | "in" | "div" | "mod" | "shl" | "shr" => {
                return Err(InvalidExpression);
            }
            "true" => Value::Boolean(true),
            "false" => Value::Boolean(false),
            "defined" => {
                Value::Boolean(self.optional_argument(|context, name| context.is_defined(name))?)
            }
            "undefined" => {
                Value::Boolean(!self.optional_argument(|context, name| context.is_defined(name))?)
            }
            "option" => Value::Boolean(self.optional_argument(|context, name| {
                name.chars()
                    .next()
                    .is_some_and(|letter| context.is_switch_enabled(letter))
            })?),
            "declared" => {
                self.expect_symbol("(")?;
                let name = self.dotted_name()?;
                self.skip_generic_arguments();
                self.expect_symbol(")")?;
                Value::Boolean(self.context.is_declared(&name))
            }
            "sizeof" => {
                self.expect_symbol("(")?;
                let name = self.dotted_name()?;
                self.expect_symbol(")")?;
                self.context
                    .size_of(&name)
                    .map_or(Value::Unknown, Value::Integer)
            }
            "high" | "low" | "ord" | "length" | "trunc" | "round" | "bitsizeof" | "chr" | "odd"
                if self.at_symbol("(") =>
            {
                self.expect_symbol("(")?;
                let value = self.comparison()?;
                self.expect_symbol(")")?;
                match (word, value) {
                    ("trunc", Value::Real(value)) => Value::Integer(value.trunc() as i64),
                    ("round", Value::Real(value)) => Value::Integer(value.round() as i64),
                    ("trunc" | "round" | "ord", Value::Integer(value)) => Value::Integer(value),
                    ("ord", Value::Boolean(value)) => Value::Integer(value as i64),
                    ("length", Value::String(value)) => Value::Integer(value.len() as i64),
                    _ => Value::Unknown,
                }
            }
            "fileexists" if self.at_symbol("(") => {
                self.expect_symbol("(")?;
                let Some(Token::String(name)) = self.peek().cloned() else {
                    return Err(InvalidExpression);
                };
                self.position += 1;
                self.expect_symbol(")")?;
                Value::Boolean(self.context.include_file_exists(&name))
            }
            _ => {
                let mut name = word.to_string();
                while self.at_symbol(".") {
                    self.position += 1;
                    let Some(Token::Word(part)) = self.peek() else {
                        return Err(InvalidExpression);
                    };
                    name = part.clone();
                    self.position += 1;
                }
                if self.eat_symbol("(") {
                    // A call or type cast of something unknown, whose value does not matter as long
                    // as the other operand of `and`/`or` decides.
                    if !self.at_symbol(")") {
                        self.comparison()?;
                        while self.eat_symbol(",") {
                            self.comparison()?;
                        }
                    }
                    self.expect_symbol(")")?;
                    return Ok(Value::Unknown);
                }
                self.identifier_value(&name)
            }
        })
    }

    /// `defined(X)`, and Mac Pascal's `defined X`.
    fn optional_argument(
        &mut self,
        predicate: impl Fn(&dyn EvaluationContext, &str) -> bool,
    ) -> Result<bool> {
        let has_parenthesis = self.eat_symbol("(");
        let name = self.dotted_name()?;
        if has_parenthesis {
            self.expect_symbol(")")?;
        }
        Ok(predicate(self.context, &name))
    }

    fn dotted_name(&mut self) -> Result<String> {
        let mut name = String::new();
        loop {
            let Some(Token::Word(part)) = self.peek() else {
                return Err(InvalidExpression);
            };
            name.push_str(part);
            self.position += 1;
            if !self.eat_symbol(".") {
                return Ok(name);
            }
            name.push('.');
        }
    }

    fn skip_generic_arguments(&mut self) {
        if self.eat_symbol("<>") || !self.eat_symbol("<") {
            return;
        }
        while !self.eat_symbol(">") && self.peek().is_some() {
            self.position += 1;
        }
    }

    fn identifier_value(&self, name: &str) -> Value {
        const MAX_SUBSTITUTIONS: usize = 16;

        let mut name = name.to_string();
        for _ in 0..MAX_SUBSTITUTIONS {
            let Some(text) = self
                .context
                .macro_value(&name)
                .or_else(|| self.context.constant_value(&name))
            else {
                return Value::Unknown;
            };
            let text = text.trim();
            let (negative, unsigned) = match text.strip_prefix('-') {
                Some(unsigned) => (true, unsigned.trim_start()),
                None => (false, text),
            };
            if let Some((token, length)) = number(unsigned)
                && length == unsigned.len()
            {
                return match token {
                    Token::Integer(value) if negative => Value::Integer(value.wrapping_neg()),
                    Token::Integer(value) => Value::Integer(value),
                    Token::Real(value) if negative => Value::Real(-value),
                    Token::Real(value) => Value::Real(value),
                    _ => Value::Unknown,
                };
            }
            if text.eq_ignore_ascii_case("true") {
                return Value::Boolean(true);
            }
            if text.eq_ignore_ascii_case("false") {
                return Value::Boolean(false);
            }
            if let Some(content) = text
                .strip_prefix('\'')
                .and_then(|text| text.strip_suffix('\''))
            {
                return Value::String(content.into());
            }
            if text.contains([' ', '+', '-', '*', '/', '(', ')', '<', '>', '='])
                && let Ok(value) = evaluate(text, self.context)
            {
                return value;
            }
            let lowercase = text.to_lowercase();
            if !self.context.is_defined(&lowercase)
                && self.context.constant_value(&lowercase).is_none()
            {
                return Value::String(text.into());
            }
            name = lowercase;
        }
        Value::Unknown
    }
}

fn compare(operator: &str, left: &Value, right: &Value) -> Value {
    if operator == "in" {
        return match (left.integer(), right) {
            (Some(element), Value::Set(elements)) => Value::Boolean(elements.contains(&element)),
            _ => Value::Unknown,
        };
    }
    let ordering = match (left, right) {
        (Value::String(left), Value::String(right)) => {
            Some(left.to_lowercase().cmp(&right.to_lowercase()))
        }
        (Value::Integer(left), Value::Integer(right)) => Some(left.cmp(right)),
        (Value::Set(left), Value::Set(right)) => {
            let is_equal = left.iter().all(|element| right.contains(element))
                && right.iter().all(|element| left.contains(element));
            return match operator {
                "=" => Value::Boolean(is_equal),
                "<>" => Value::Boolean(!is_equal),
                _ => Value::Unknown,
            };
        }
        _ => match (left.number(), right.number()) {
            (Some(left), Some(right)) => left.partial_cmp(&right),
            _ => None,
        },
    };
    let Some(ordering) = ordering else {
        return Value::Unknown;
    };
    Value::Boolean(match operator {
        "=" => ordering.is_eq(),
        "<>" => ordering.is_ne(),
        "<" => ordering.is_lt(),
        "<=" => ordering.is_le(),
        ">" => ordering.is_gt(),
        _ => ordering.is_ge(),
    })
}

fn arithmetic(operator: &str, left: &Value, right: &Value) -> Value {
    if let ("and" | "or", Some(decided)) = (operator, short_circuit(operator, left, right)) {
        return Value::Boolean(decided);
    }
    match (left, right) {
        (Value::Boolean(left), Value::Boolean(right)) => {
            return match operator {
                "and" => Value::Boolean(*left && *right),
                "or" => Value::Boolean(*left || *right),
                "xor" => Value::Boolean(left != right),
                _ => Value::Unknown,
            };
        }
        (Value::String(left), Value::String(right)) if operator == "+" => {
            return Value::String(format!("{left}{right}").into());
        }
        _ => {}
    }
    if let (Some(left), Some(right)) = (left.integer(), right.integer()) {
        let shift = u32::try_from(right).unwrap_or(0);
        return match operator {
            "+" => Value::Integer(left.wrapping_add(right)),
            "-" => Value::Integer(left.wrapping_sub(right)),
            "*" => Value::Integer(left.wrapping_mul(right)),
            "/" if right != 0 => Value::Real(left as f64 / right as f64),
            "div" if right != 0 => Value::Integer(left.wrapping_div(right)),
            "mod" if right != 0 => Value::Integer(left.wrapping_rem(right)),
            "shl" => Value::Integer(left.wrapping_shl(shift)),
            "shr" => Value::Integer((left as u64).wrapping_shr(shift) as i64),
            "and" => Value::Integer(left & right),
            "or" => Value::Integer(left | right),
            "xor" => Value::Integer(left ^ right),
            _ => Value::Unknown,
        };
    }
    match (left.number(), right.number()) {
        (Some(left), Some(right)) => match operator {
            "+" => Value::Real(left + right),
            "-" => Value::Real(left - right),
            "*" => Value::Real(left * right),
            "/" => Value::Real(left / right),
            _ => Value::Unknown,
        },
        _ => Value::Unknown,
    }
}

/// The result of `and`/`or` when one operand decides it whatever the other one is.
fn short_circuit(operator: &str, left: &Value, right: &Value) -> Option<bool> {
    let deciding = operator == "or";
    let decides = |value: &Value| matches!(value, Value::Boolean(value) if *value == deciding);
    (decides(left) || decides(right)).then_some(deciding)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestContext;

    impl EvaluationContext for TestContext {
        fn is_defined(&self, name: &str) -> bool {
            ["fpc", "linux", "fpc_fullversion", "alias"].contains(&name)
        }

        fn macro_value(&self, name: &str) -> Option<Arc<str>> {
            match name {
                "fpc_fullversion" => Some("30301".into()),
                "alias" => Some("FPC_FULLVERSION".into()),
                "compilerversion" => Some("36.0".into()),
                _ => None,
            }
        }

        fn constant_value(&self, name: &str) -> Option<Arc<str>> {
            (name == "lcl_fullversion").then(|| "4990000".into())
        }

        fn is_declared(&self, name: &str) -> bool {
            name == "rawbytestring" || name == "system.tlist"
        }

        fn is_switch_enabled(&self, letter: char) -> bool {
            letter.eq_ignore_ascii_case(&'i')
        }

        fn size_of(&self, type_name: &str) -> Option<i64> {
            (type_name == "pointer").then_some(8)
        }

        fn include_file_exists(&self, name: &str) -> bool {
            name == "a.inc"
        }
    }

    #[track_caller]
    fn check(text: &str, expected: Option<bool>) {
        let value = evaluate(text, &TestContext).expect("expression should be valid");
        assert_eq!(value.truth(), expected, "{text}");
    }

    #[test]
    fn evaluates_conditions() {
        check("defined(FPC)", Some(true));
        check("defined(FPC) and not defined(WINDOWS)", Some(true));
        check("not (defined(FPC) or defined(WINDOWS))", Some(false));
        check("defined FPC", Some(true));
        check("undefined DELPHI", Some(true));
        check("FPC_FULLVERSION >= 30200", Some(true));
        check("Alias = 30301", Some(true));
        check("CompilerVersion >= 30", Some(true));
        check("CompilerVersion < 36.0", Some(false));
        check("lcl_fullversion > 2000000", Some(true));
        check("SizeOf(Pointer) = 8", Some(true));
        check("declared(RawByteString)", Some(true));
        check("Declared(System.TList<,>)", Some(true));
        check("option(I) and not option(R)", Some(true));
        check("3 in [1, 2, 3]", Some(true));
        check("(1 + 2) * 3 = 9", Some(true));
        check("7 div 2 = 3", Some(true));
        check("'a' = 'A'", Some(true));
        check("fileexists('a.inc')", Some(true));
        check("1", Some(true));
        check("0", Some(false));
        check("defined(FPC)) garbage behind the condition", Some(true));
    }

    #[test]
    fn unknown_values_only_matter_when_they_decide() {
        check("SomethingElse > 3", None);
        check("defined(DELPHI) and (SomethingElse > 3)", Some(false));
        check("(SomethingElse > 3) and defined(DELPHI)", Some(false));
        check("defined(FPC) or Foo(1, 2)", Some(true));
        check("defined(FPC) and Foo", None);
    }

    #[test]
    fn rejects_broken_expressions() {
        for text in ["", "defined(", "and", "(1 + 2", "1 +", "'abc"] {
            assert_eq!(
                evaluate(text, &TestContext),
                Err(InvalidExpression),
                "{text}"
            );
        }
        let nested = "(".repeat(100_000);
        assert_eq!(evaluate(&nested, &TestContext), Err(InvalidExpression));
        let negated = "not ".repeat(100_000);
        assert_eq!(evaluate(&negated, &TestContext), Err(InvalidExpression));
    }
}
