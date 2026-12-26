//! The macros of the Lazarus IDE, `$(TargetOS)`, `$Env(HOME)`, ..., and the small script language of
//! the `Conditionals` in build options.

use anyhow::{Result, bail};
use rustc_hash::FxHashMap;

/// Macros refer to other macros, possibly in a circle.
const MAXIMUM_MACRO_DEPTH: usize = 10;
const MAXIMUM_EXPANDED_LENGTH: usize = 1 << 20;
const MAXIMUM_SCRIPT_DEPTH: usize = 100;

pub trait MacroSource {
    /// `parameter` is empty for `$(Name)` and already expanded for `$Name(parameter)`. The result
    /// may contain macros again.
    fn macro_value(&self, name: &str, parameter: &str) -> Option<String>;
}

/// Macro names are case-insensitive.
#[derive(Clone, Debug, Default)]
pub struct MacroTable {
    values: FxHashMap<String, String>,
}

impl MacroTable {
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        self.values.insert(name.to_ascii_lowercase(), value.into());
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.values
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.values
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }
}

impl MacroSource for MacroTable {
    fn macro_value(&self, name: &str, parameter: &str) -> Option<String> {
        if parameter.is_empty() {
            self.get(name).map(str::to_owned)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Expansion {
    pub text: String,
    /// Names of macros without a value. They are replaced by nothing.
    pub unknown: Vec<String>,
}

pub fn expand_macros(text: &str, source: &dyn MacroSource) -> Expansion {
    let mut expansion = Expansion::default();
    expansion.text = expand(text, source, 0, &mut expansion.unknown);
    expansion
}

fn expand(text: &str, source: &dyn MacroSource, depth: usize, unknown: &mut Vec<String>) -> String {
    if depth > MAXIMUM_MACRO_DEPTH || !text.contains('$') {
        return text.to_owned();
    }
    let mut result = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('$') {
        let (before, tail) = rest.split_at(start);
        result.push_str(before);
        let after_dollar = tail.get(1..).unwrap_or_default();
        if let Some(after) = after_dollar.strip_prefix('$') {
            result.push('$');
            rest = after;
            continue;
        }
        let Some((name, parameter, after)) = split_macro(after_dollar) else {
            result.push('$');
            rest = after_dollar;
            continue;
        };
        let parameter = expand(parameter, source, depth + 1, unknown);
        match source.macro_value(name, &parameter) {
            Some(value) if result.len() + value.len() <= MAXIMUM_EXPANDED_LENGTH => {
                result.push_str(&expand(&value, source, depth + 1, unknown));
            }
            Some(_) => {}
            None => unknown.push(name.to_owned()),
        }
        rest = after;
    }
    result.push_str(rest);
    result
}

/// Splits what follows a `$` into macro name, parameter and remaining text.
fn split_macro(text: &str) -> Option<(&str, &str, &str)> {
    let name_end = text
        .find(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .unwrap_or(text.len());
    let (function, bracket) = text.split_at(name_end);
    let closing = match bracket.chars().next()? {
        '(' => ')',
        '{' => '}',
        _ => return None,
    };
    let mut depth = 0usize;
    let mut end = None;
    for (offset, character) in bracket.char_indices() {
        match character {
            '(' | '{' => depth += 1,
            ')' | '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && character == closing {
                    end = Some(offset);
                    break;
                }
            }
            _ => {}
        }
    }
    let end = end?;
    let argument = bracket.get(1..end)?;
    let after = bracket.get(end + 1..)?;
    if function.is_empty() {
        Some((argument, "", after))
    } else {
        Some((function, argument, after))
    }
}

/// The macro functions which only transform text. `parameter` is a path in host spelling.
pub fn text_function(name: &str, parameter: &str) -> Option<String> {
    let separator = parameter.rfind(['/', '\\']);
    let (directory, file) = match separator {
        Some(position) => parameter.split_at(position + 1),
        None => ("", parameter),
    };
    let extension_start = file.rfind('.').filter(|position| *position > 0);
    Some(match name.to_ascii_lowercase().as_str() {
        "ext" => extension_start
            .and_then(|position| file.get(position..))
            .unwrap_or_default()
            .to_owned(),
        "path" => directory.to_owned(),
        "name" => file.to_owned(),
        "nameonly" => extension_start
            .and_then(|position| file.get(..position))
            .unwrap_or(file)
            .to_owned(),
        "makedir" => {
            let trimmed = parameter.trim_end_matches(['/', '\\']);
            format!("{trimmed}{}", std::path::MAIN_SEPARATOR)
        }
        "makefile" => parameter.trim_end_matches(['/', '\\']).to_owned(),
        "trim" => parameter.trim().to_owned(),
        "enclosebracket" => format!("({parameter})"),
        _ => return None,
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum ScriptValue {
    #[default]
    None,
    Text(String),
    Number(i64),
}

impl ScriptValue {
    /// Only the number 0 and the text '0' are false, not the empty text or a missing value.
    fn is_true(&self) -> bool {
        match self {
            Self::None => true,
            Self::Text(text) => text != "0",
            Self::Number(number) => *number != 0,
        }
    }

    pub fn to_text(&self) -> String {
        match self {
            Self::None => String::new(),
            Self::Text(text) => text.clone(),
            Self::Number(number) => number.to_string(),
        }
    }

    fn to_number(&self) -> Option<i64> {
        match self {
            Self::None => None,
            Self::Number(number) => Some(*number),
            Self::Text(text) => parse_number(text),
        }
    }

    fn add(self, other: Self) -> Self {
        match (self, other) {
            (Self::None, value) | (value, Self::None) => value,
            (Self::Number(left), Self::Number(right)) => Self::Number(left.wrapping_add(right)),
            (left, right) => Self::Text(left.to_text() + &right.to_text()),
        }
    }

    /// `None` when one side has no value: every comparison with it is false.
    fn compare(&self, other: &Self) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (Self::None, _) | (_, Self::None) => None,
            (Self::Number(left), Self::Number(right)) => Some(left.cmp(right)),
            (left, right) => {
                if let (Some(left), Some(right)) = (left.to_number(), right.to_number())
                    && left == right
                {
                    return Some(std::cmp::Ordering::Equal);
                }
                Some(left.to_text().cmp(&right.to_text()))
            }
        }
    }

    fn from_boolean(value: bool) -> Self {
        Self::Number(value.into())
    }
}

fn parse_number(text: &str) -> Option<i64> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text),
    };
    let number = if let Some(digits) = digits.strip_prefix('$') {
        i64::from_str_radix(digits, 16)
    } else if let Some(digits) = digits.strip_prefix('%') {
        i64::from_str_radix(digits, 2)
    } else if let Some(digits) = digits.strip_prefix('&') {
        i64::from_str_radix(digits, 8)
    } else {
        digits.parse()
    }
    .ok()?;
    Some(if negative { -number } else { number })
}

/// Case-insensitive names.
#[derive(Clone, Debug, Default)]
pub struct ScriptVariables {
    values: FxHashMap<String, ScriptValue>,
}

impl ScriptVariables {
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        self.values
            .insert(name.to_ascii_lowercase(), ScriptValue::Text(value.into()));
    }

    /// The text of a variable, empty when it has no value.
    pub fn text(&self, name: &str) -> String {
        self.values
            .get(&name.to_ascii_lowercase())
            .map(ScriptValue::to_text)
            .unwrap_or_default()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(String::as_str)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum ScriptToken {
    Word(String),
    Text(String),
    Number(i64),
    Symbol(&'static str),
}

/// Runs a `Conditionals` script. `function` answers calls such as `GetIDEValue('OS')`; it receives
/// the lowercase function name and the argument.
pub fn run_script(
    script: &str,
    variables: &mut ScriptVariables,
    function: &dyn Fn(&str, &str) -> Option<String>,
) -> Result<()> {
    let tokens = tokenize_script(script)?;
    let mut runner = ScriptRunner {
        tokens: &tokens,
        position: 0,
        variables,
        function,
    };
    while runner.position < tokens.len() {
        if !runner.accept(";") {
            runner.statement(false, 0)?;
        }
    }
    Ok(())
}

fn tokenize_script(script: &str) -> Result<Vec<ScriptToken>> {
    const SYMBOLS: &[&str] = &[
        ":=", "+=", "<>", "<=", ">=", "=", "<", ">", "+", "-", "*", "/", "(", ")", ";", ",",
    ];
    let mut tokens = Vec::new();
    let mut rest = script.trim_start();
    while let Some(first) = rest.chars().next() {
        let comment_end = if rest.starts_with("//") {
            Some(rest.find('\n').unwrap_or(rest.len()))
        } else if first == '{' {
            Some(rest.find('}').map_or(rest.len(), |end| end + 1))
        } else if rest.starts_with("(*") {
            Some(rest.find("*)").map_or(rest.len(), |end| end + 2))
        } else {
            None
        };
        let length = if let Some(end) = comment_end {
            end
        } else if first.is_ascii_alphabetic() || first == '_' {
            let end = rest
                .find(|character: char| !character.is_ascii_alphanumeric() && character != '_')
                .unwrap_or(rest.len());
            tokens.push(ScriptToken::Word(
                rest.get(..end).unwrap_or_default().to_owned(),
            ));
            end
        } else if first == '\'' || first == '#' {
            let (text, length) = read_script_text(rest)?;
            tokens.push(ScriptToken::Text(text));
            length
        } else if first.is_ascii_digit() || matches!(first, '$' | '%' | '&') {
            let digits = rest
                .get(1..)
                .and_then(|tail| tail.find(|character: char| !character.is_ascii_hexdigit()))
                .map_or(rest.len(), |end| end + 1);
            let text = rest.get(..digits).unwrap_or_default();
            match parse_number(text) {
                Some(number) => tokens.push(ScriptToken::Number(number)),
                None => bail!("invalid number '{text}'"),
            }
            digits
        } else if let Some(symbol) = SYMBOLS.iter().find(|symbol| rest.starts_with(**symbol)) {
            tokens.push(ScriptToken::Symbol(symbol));
            symbol.len()
        } else {
            bail!("unexpected character '{first}'");
        };
        rest = rest.get(length..).unwrap_or_default().trim_start();
    }
    Ok(tokens)
}

/// Adjacent parts such as `'a'#10'b'` form one text. A doubled quote ends one part and starts the
/// next, it does not stand for a quote.
fn read_script_text(text: &str) -> Result<(String, usize)> {
    let mut result = String::new();
    let mut length = 0;
    loop {
        let rest = text.get(length..).unwrap_or_default();
        if let Some(content) = rest.strip_prefix('\'') {
            let Some(end) = content.find('\'') else {
                bail!("missing closing quote");
            };
            result.push_str(content.get(..end).unwrap_or_default());
            length += end + 2;
        } else if let Some(content) = rest.strip_prefix('#') {
            let end = content
                .find(|character: char| !character.is_ascii_digit())
                .unwrap_or(content.len());
            let code: u32 = content.get(..end).unwrap_or_default().parse()?;
            result.extend(char::from_u32(code));
            length += end + 1;
        } else {
            return Ok((result, length));
        }
    }
}

struct ScriptRunner<'a> {
    tokens: &'a [ScriptToken],
    position: usize,
    variables: &'a mut ScriptVariables,
    function: &'a dyn Fn(&str, &str) -> Option<String>,
}

impl ScriptRunner<'_> {
    fn peek(&self) -> Option<&ScriptToken> {
        self.tokens.get(self.position)
    }

    fn accept(&mut self, symbol: &str) -> bool {
        let found = matches!(self.peek(), Some(ScriptToken::Symbol(found)) if *found == symbol);
        self.position += usize::from(found);
        found
    }

    fn accept_word(&mut self, word: &str) -> bool {
        let found = matches!(self.peek(), Some(ScriptToken::Word(found)) if found.eq_ignore_ascii_case(word));
        self.position += usize::from(found);
        found
    }

    fn expect(&mut self, symbol: &str) -> Result<()> {
        if !self.accept(symbol) {
            bail!("expected '{symbol}'");
        }
        Ok(())
    }

    fn identifier(&mut self) -> Result<String> {
        match self.peek() {
            Some(ScriptToken::Word(name)) => {
                let name = name.clone();
                self.position += 1;
                Ok(name)
            }
            _ => bail!("expected an identifier"),
        }
    }

    fn statement(&mut self, skip: bool, depth: usize) -> Result<()> {
        if depth > MAXIMUM_SCRIPT_DEPTH {
            bail!("statements are nested too deeply");
        }
        if matches!(self.peek(), None | Some(ScriptToken::Symbol(";"))) {
            return Ok(());
        }
        if self.accept_word("begin") {
            while !self.accept_word("end") {
                if self.peek().is_none() {
                    bail!("begin without end");
                }
                if !self.accept(";") {
                    self.statement(skip, depth + 1)?;
                }
            }
            return Ok(());
        }
        if self.accept_word("if") {
            let condition = self.expression(depth + 1)?.is_true();
            if !self.accept_word("then") {
                bail!("expected 'then'");
            }
            self.statement(skip || !condition, depth + 1)?;
            if self.accept_word("else") {
                self.statement(skip || condition, depth + 1)?;
            }
            return Ok(());
        }
        if self.accept_word("undefine") {
            self.expect("(")?;
            let name = self.identifier()?;
            self.expect(")")?;
            if !skip {
                self.variables.values.remove(&name.to_ascii_lowercase());
            }
            return Ok(());
        }
        let name = self.identifier()?.to_ascii_lowercase();
        let is_addition = if self.accept(":=") {
            false
        } else if self.accept("+=") {
            true
        } else {
            bail!("expected ':=' after '{name}'");
        };
        let value = self.expression(depth + 1)?;
        if !skip {
            let variable = self.variables.values.entry(name).or_default();
            *variable = if is_addition {
                std::mem::take(variable).add(value)
            } else {
                value
            };
        }
        Ok(())
    }

    fn expression(&mut self, depth: usize) -> Result<ScriptValue> {
        let left = self.sum(depth)?;
        let mut result = left;
        while let Some(ScriptToken::Symbol(symbol)) = self.peek() {
            let symbol = *symbol;
            if !matches!(symbol, "=" | "<>" | "<" | "<=" | ">" | ">=") {
                break;
            }
            self.position += 1;
            let right = self.sum(depth)?;
            let ordering = result.compare(&right);
            result = ScriptValue::from_boolean(ordering.is_some_and(|ordering| match symbol {
                "=" => ordering.is_eq(),
                "<>" => ordering.is_ne(),
                "<" => ordering.is_lt(),
                "<=" => ordering.is_le(),
                ">" => ordering.is_gt(),
                _ => ordering.is_ge(),
            }));
        }
        Ok(result)
    }

    fn sum(&mut self, depth: usize) -> Result<ScriptValue> {
        let mut result = self.product(depth)?;
        loop {
            if self.accept("+") {
                let right = self.product(depth)?;
                result = result.add(right);
            } else if self.accept("-") {
                let right = self.product(depth)?;
                result = match (result.to_number(), right.to_number()) {
                    (Some(left), Some(right)) => ScriptValue::Number(left.wrapping_sub(right)),
                    _ => ScriptValue::None,
                };
            } else if self.accept_word("or") {
                let right = self.product(depth)?;
                result = ScriptValue::from_boolean(result.is_true() || right.is_true());
            } else if self.accept_word("xor") {
                let right = self.product(depth)?;
                result = ScriptValue::from_boolean(result.is_true() != right.is_true());
            } else {
                return Ok(result);
            }
        }
    }

    fn product(&mut self, depth: usize) -> Result<ScriptValue> {
        let mut result = self.operand(depth)?;
        loop {
            if self.accept_word("and") {
                let right = self.operand(depth)?;
                result = ScriptValue::from_boolean(result.is_true() && right.is_true());
            } else if self.accept("*") {
                let right = self.operand(depth)?;
                result = match (result.to_number(), right.to_number()) {
                    (Some(left), Some(right)) => ScriptValue::Number(left.wrapping_mul(right)),
                    _ => ScriptValue::None,
                };
            } else {
                return Ok(result);
            }
        }
    }

    fn operand(&mut self, depth: usize) -> Result<ScriptValue> {
        if depth > MAXIMUM_SCRIPT_DEPTH {
            bail!("the expression is nested too deeply");
        }
        if self.accept_word("not") {
            let value = self.operand(depth + 1)?;
            return Ok(ScriptValue::from_boolean(!value.is_true()));
        }
        if self.accept("(") {
            let value = self.expression(depth + 1)?;
            self.expect(")")?;
            return Ok(value);
        }
        let Some(token) = self.peek().cloned() else {
            bail!("the expression is incomplete");
        };
        self.position += 1;
        let name = match token {
            ScriptToken::Text(text) => return Ok(ScriptValue::Text(text)),
            ScriptToken::Number(number) => return Ok(ScriptValue::Number(number)),
            ScriptToken::Symbol("-") => {
                let value = self.operand(depth + 1)?;
                return Ok(value.to_number().map_or(ScriptValue::None, |number| {
                    ScriptValue::Number(number.wrapping_neg())
                }));
            }
            ScriptToken::Symbol(symbol) => bail!("unexpected '{symbol}'"),
            ScriptToken::Word(name) => name.to_ascii_lowercase(),
        };
        match name.as_str() {
            "true" => return Ok(ScriptValue::Number(1)),
            "false" => return Ok(ScriptValue::Number(0)),
            "then" | "else" | "begin" | "end" | "if" => bail!("unexpected '{name}'"),
            _ => {}
        }
        if !self.accept("(") {
            return Ok(self
                .variables
                .values
                .get(&name)
                .cloned()
                .unwrap_or_default());
        }
        if matches!(name.as_str(), "defined" | "undefined") {
            let variable = self.identifier()?.to_ascii_lowercase();
            self.expect(")")?;
            let is_defined = self.variables.values.contains_key(&variable);
            return Ok(ScriptValue::from_boolean(is_defined == (name == "defined")));
        }
        let argument = self.expression(depth + 1)?;
        self.expect(")")?;
        Ok(match name.as_str() {
            "string" => ScriptValue::Text(argument.to_text()),
            "integer" | "int64" => argument
                .to_number()
                .map_or(ScriptValue::None, ScriptValue::Number),
            _ => match (self.function)(&name, &argument.to_text()) {
                Some(result) => ScriptValue::Text(result),
                None => ScriptValue::None,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestMacros(MacroTable);

    impl MacroSource for TestMacros {
        fn macro_value(&self, name: &str, parameter: &str) -> Option<String> {
            if parameter.is_empty() {
                self.0.get(name).map(str::to_owned)
            } else {
                text_function(name, parameter)
            }
        }
    }

    fn table(values: &[(&str, &str)]) -> TestMacros {
        let mut table = MacroTable::default();
        for (name, value) in values {
            table.set(name, *value);
        }
        TestMacros(table)
    }

    #[test]
    fn macros_expand_recursively() {
        let macros = table(&[
            ("TargetOS", "linux"),
            ("Out", "lib/$(TargetOS)"),
            ("Loop", "x$(Loop)"),
            ("File", "/a/b/unit.pas"),
        ]);
        let expand = |text| expand_macros(text, &macros).text;
        assert_eq!(expand("$(out)/${targetos}"), "lib/linux/linux");
        assert_eq!(expand("$$(TargetOS) $ $x a$"), "$(TargetOS) $ $x a$");
        assert_eq!(expand("$NameOnly($(File))|$Path($(File))"), "unit|/a/b/");
        assert_eq!(expand("$(unclosed"), "$(unclosed");
        assert!(expand("$(Loop)").len() < 50);
        let expansion = expand_macros("a$(Nothing)b", &macros);
        assert_eq!(expansion.text, "ab");
        assert_eq!(expansion.unknown, ["Nothing"]);
    }

    fn run(script: &str, values: &[(&str, &str)]) -> Result<ScriptVariables> {
        let mut variables = ScriptVariables::default();
        for (name, value) in values {
            variables.set(name, *value);
        }
        run_script(script, &mut variables, &|name, argument| {
            (name == "getidevalue" && argument == "OS").then(|| "linux".to_owned())
        })?;
        Ok(variables)
    }

    #[test]
    fn scripts_select_options() -> Result<()> {
        let script = "// comment with 'quote'
if Widget+''='' then begin
  if GetIDEValue('OS')=TargetOS then Widget := 'gtk2'
  else Widget := 'win32';
end;
base := Widget+'/';
if Widget='gtk2' then
begin
  UnitPath := base + 'bindings;'
             +base+'other';
end else
if Widget='win32' then
  CustomOptions := '-dw'
else begin end;
if undefined(Nothing) and not defined(Nothing) then CustomOptions += ' -dx';";
        let variables = run(script, &[("TargetOS", "linux")])?;
        assert_eq!(variables.text("widget"), "gtk2");
        assert_eq!(variables.text("UNITPATH"), "gtk2/bindings;gtk2/other");
        assert_eq!(variables.text("CustomOptions"), " -dx");
        let variables = run(script, &[("TargetOS", "win64")])?;
        assert_eq!(variables.text("CustomOptions"), "-dw -dx");
        Ok(())
    }

    #[test]
    fn script_values_follow_lazarus() -> Result<()> {
        let evaluate = |expression: &str| -> Result<String> {
            Ok(run(&format!("R := {expression}"), &[("S", "a")])?.text("R"))
        };
        for (expression, expected) in [
            ("1+2", "3"),
            ("1+'2'", "12"),
            ("Missing+'x'", "x"),
            ("Missing<>'x'", "0"),
            ("30301>=30203", "1"),
            ("'10'=10", "1"),
            ("S='A'", "0"),
            ("not (1=1) or (2=2)", "1"),
            ("'a'#10'b'", "a\nb"),
            ("$ff", "255"),
            ("string(5)+1", "51"),
            ("integer('5')+1", "6"),
        ] {
            assert_eq!(evaluate(expression)?, expected, "{expression}");
        }
        Ok(())
    }

    #[test]
    fn broken_scripts_are_errors() {
        let nested = "if 1=1 then ".repeat(10_000);
        for script in [
            "if a then",
            "begin a := 1",
            "a = 1",
            "a := ",
            "a := 'x",
            "a := (1",
            "?",
            "a := defined(",
            nested.as_str(),
        ] {
            let result = run(script, &[]);
            assert!(result.is_err() || script == "if a then", "{script}");
        }
    }
}
