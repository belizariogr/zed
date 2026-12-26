//! The values of constants, for hovers.

use crate::{
    semantics::{
        Builtin, BuiltinKind, DeclarationRef, Definition, Primitive, PrimitiveClass, Resolution,
        Semantics, Type,
    },
    syntax::{
        ParsedUnit,
        ast::{
            Argument, BinaryOperator, DeclarationKind, ExpressionId, ExpressionKind, UnaryOperator,
        },
        token::TokenIndex,
    },
};

/// Nested expressions and constants which are defined by others.
const MAX_DEPTH: usize = 64;

/// Longer strings are of no use in a hover.
const MAX_STRING: usize = 4096;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Integer(i128),
    Real(f64),
    Boolean(bool),
    /// Characters too.
    String(String),
    /// A value of an enumeration and its number.
    Enumeration(DeclarationRef, i128),
}

impl Value {
    fn ordinal(&self) -> Option<i128> {
        match self {
            Value::Integer(value) | Value::Enumeration(_, value) => Some(*value),
            Value::Boolean(value) => Some(i128::from(*value)),
            Value::String(text) => {
                let mut characters = text.chars();
                let character = characters.next()?;
                characters
                    .next()
                    .is_none()
                    .then_some(i128::from(u32::from(character)))
            }
            Value::Real(_) => None,
        }
    }

    fn real(&self) -> Option<f64> {
        match self {
            Value::Integer(value) => Some(*value as f64),
            Value::Real(value) => Some(*value),
            _ => None,
        }
    }

    /// As it would be written in the source.
    pub fn render(&self, semantics: &Semantics) -> String {
        match self {
            Value::Integer(value) => value.to_string(),
            Value::Real(value) if value.fract() == 0.0 && value.abs() < 1e15 => {
                format!("{value:.1}")
            }
            Value::Real(value) => value.to_string(),
            Value::Boolean(value) => if *value { "True" } else { "False" }.to_owned(),
            Value::String(text) => quoted(text),
            Value::Enumeration(value, _) => semantics.spelled_name(*value),
        }
    }
}

/// `'it''s'#13#10`
fn quoted(text: &str) -> String {
    let mut result = String::new();
    let mut in_quotes = false;
    for character in text.chars() {
        if character.is_control() {
            if in_quotes {
                result.push('\'');
                in_quotes = false;
            }
            result.push_str(&format!("#{}", u32::from(character)));
            continue;
        }
        if !in_quotes {
            result.push('\'');
            in_quotes = true;
        }
        if character == '\'' {
            result.push('\'');
        }
        result.push(character);
    }
    if in_quotes || result.is_empty() {
        result.push('\'');
    }
    if text.is_empty() {
        result.push('\'');
    }
    result
}

/// The value of a constant or of an enumeration value. `None` for everything that is not constant or
/// not simple enough.
pub fn value_of(semantics: &Semantics, declaration: DeclarationRef) -> Option<Value> {
    Evaluator {
        semantics,
        depth: 0,
    }
    .declaration(declaration)
}

struct Evaluator<'a, 'w> {
    semantics: &'a Semantics<'w>,
    depth: usize,
}

/// Where the expressions being evaluated are.
#[derive(Clone, Copy)]
struct Place<'a> {
    tree: &'a ParsedUnit,
    unit: crate::workspace::UnitKey,
    resolution: &'a Resolution,
}

impl<'a> Evaluator<'a, '_> {
    fn nested(&mut self, evaluate: impl FnOnce(&mut Self) -> Option<Value>) -> Option<Value> {
        if self.depth >= MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let result = evaluate(self);
        self.depth -= 1;
        result
    }

    fn declaration(&mut self, declaration: DeclarationRef) -> Option<Value> {
        let value = match &self.semantics.declaration(declaration)?.kind {
            DeclarationKind::Constant(constant) => constant.value?,
            DeclarationKind::EnumerationValue { .. } => {
                return self.enumeration_value(declaration);
            }
            _ => return None,
        };
        let resolution = self.semantics.declaration_resolution(declaration);
        let place = Place {
            tree: self.semantics.tree_of(declaration),
            unit: declaration.unit,
            resolution: &resolution,
        };
        let value = self.nested(|evaluator| evaluator.expression(place, value))?;
        // `const X: Double = 1` is no integer.
        let ty = self.semantics.declared_type(declaration);
        match (&value, self.semantics.base_type(&ty)) {
            (Value::Integer(number), Type::Primitive(primitive)) if primitive.is_real() => {
                Some(Value::Real(*number as f64))
            }
            _ => Some(value),
        }
    }

    fn enumeration_value(&mut self, declaration: DeclarationRef) -> Option<Value> {
        let ty = self.semantics.declared_type(declaration);
        self.enumeration(&ty, |value, _| value == declaration)
    }

    /// The first value for which the function returns true.
    fn enumeration(
        &mut self,
        ty: &Type,
        is_wanted: impl Fn(DeclarationRef, i128) -> bool,
    ) -> Option<Value> {
        let mut number = -1;
        for value in self.semantics.enumeration_values(ty)? {
            let explicit = match &self.semantics.declaration(value)?.kind {
                DeclarationKind::EnumerationValue { value } => *value,
                _ => None,
            };
            number = match explicit {
                Some(expression) => {
                    let resolution = self.semantics.declaration_resolution(value);
                    let place = Place {
                        tree: self.semantics.tree_of(value),
                        unit: value.unit,
                        resolution: &resolution,
                    };
                    self.nested(|evaluator| evaluator.expression(place, expression))?
                        .ordinal()?
                }
                None => number + 1,
            };
            if is_wanted(value, number) {
                return Some(Value::Enumeration(value, number));
            }
        }
        None
    }

    fn expression(&mut self, place: Place, expression: ExpressionId) -> Option<Value> {
        let node = place.tree.expressions.get(expression)?;
        match &node.kind {
            ExpressionKind::Integer => {
                integer(place.tree.token_text(node.span.start)).map(Value::Integer)
            }
            ExpressionKind::Float => place
                .tree
                .token_text(node.span.start)
                .replace('_', "")
                .parse()
                .ok()
                .map(Value::Real),
            ExpressionKind::String => {
                string(place.tree.token_text(node.span.start)).map(Value::String)
            }
            ExpressionKind::Parenthesized(inner) => {
                self.nested(|evaluator| evaluator.expression(place, *inner))
            }
            ExpressionKind::Name(_) => self.name(place, node.span.start),
            ExpressionKind::Member { name_token, .. } => self.name(place, *name_token),
            ExpressionKind::Unary { operator, operand } => {
                let operand = self.nested(|evaluator| evaluator.expression(place, *operand))?;
                match (operator, operand) {
                    (UnaryOperator::Plus, value) => Some(value),
                    (UnaryOperator::Minus, Value::Integer(value)) => Some(Value::Integer(-value)),
                    (UnaryOperator::Minus, Value::Real(value)) => Some(Value::Real(-value)),
                    (UnaryOperator::Not, Value::Integer(value)) => Some(Value::Integer(!value)),
                    (UnaryOperator::Not, Value::Boolean(value)) => Some(Value::Boolean(!value)),
                    _ => None,
                }
            }
            ExpressionKind::Binary { .. } => self.binary(place, expression),
            ExpressionKind::Call { base, arguments } => self.call(place, *base, arguments),
            _ => None,
        }
    }

    /// `A + B + C + ...` can have thousands of operands, so the left side is no recursion.
    fn binary(&mut self, place: Place, expression: ExpressionId) -> Option<Value> {
        let mut operations = Vec::new();
        let mut current = expression;
        while let ExpressionKind::Binary {
            operator,
            left,
            right,
        } = &place.tree.expressions.get(current)?.kind
        {
            operations.push((*operator, *right));
            current = *left;
        }
        let mut result = self.nested(|evaluator| evaluator.expression(place, current))?;
        for (operator, right) in operations.into_iter().rev() {
            let right = self.nested(|evaluator| evaluator.expression(place, right))?;
            result = combine(operator, result, right)?;
        }
        Some(result)
    }

    fn name(&mut self, place: Place, token: TokenIndex) -> Option<Value> {
        match place.resolution.definition(token)? {
            Definition::Declaration(declaration) => {
                self.nested(|evaluator| evaluator.declaration(declaration))
            }
            Definition::Builtin(Builtin {
                kind: BuiltinKind::Constant { ty, value },
                ..
            }) => {
                let number = value.parse().ok()?;
                Some(match ty.class() {
                    PrimitiveClass::Boolean => Value::Boolean(number != 0),
                    _ => Value::Integer(number),
                })
            }
            _ => None,
        }
    }

    /// Casts and the functions of the compiler which work with constants.
    fn call(&mut self, place: Place, base: ExpressionId, arguments: &[Argument]) -> Option<Value> {
        let [argument] = arguments else {
            return None;
        };
        let is_type = place
            .resolution
            .expression(base)
            .is_some_and(|info| info.is_type);
        if is_type {
            let ty = &place.resolution.expression(base)?.ty;
            let value = self.nested(|evaluator| evaluator.expression(place, argument.value))?;
            return self.cast(value, ty);
        }
        let token = match place.tree.expressions.get(base)?.kind {
            ExpressionKind::Name(_) => place.tree.expressions.get(base)?.span.start,
            ExpressionKind::Member { name_token, .. } => name_token,
            _ => return None,
        };
        let name = match place.resolution.definition(token)? {
            Definition::Builtin(builtin) => builtin.name.to_ascii_lowercase(),
            // The run-time library declares some of them, and `intrinsic` functions in Delphi.
            Definition::Declaration(declaration)
                if place.unit != declaration.unit
                    && self.semantics.parent(declaration).is_none() =>
            {
                self.semantics
                    .spelled_name(declaration)
                    .to_ascii_lowercase()
            }
            _ => return None,
        };
        if matches!(name.as_str(), "high" | "low" | "sizeof") {
            let info = place.resolution.expression(argument.value)?;
            return match name.as_str() {
                "sizeof" => self.size(&info.ty).map(Value::Integer),
                _ => self.bound(&info.ty, name == "high"),
            };
        }
        let value = self.nested(|evaluator| evaluator.expression(place, argument.value))?;
        let truncated = |value: f64| Value::Integer(value as i128);
        match (name.as_str(), &value) {
            ("ord", value) => value.ordinal().map(Value::Integer),
            ("chr", Value::Integer(code)) => {
                char::from_u32(u32::try_from(*code).ok()?).map(|code| Value::String(code.into()))
            }
            ("length", Value::String(text)) => Some(Value::Integer(
                text.chars().map(char::len_utf16).sum::<usize>() as i128,
            )),
            ("abs", Value::Integer(value)) => Some(Value::Integer(value.abs())),
            ("abs", Value::Real(value)) => Some(Value::Real(value.abs())),
            ("sqr", Value::Integer(value)) => value.checked_mul(*value).map(Value::Integer),
            ("sqr", Value::Real(value)) => Some(Value::Real(value * value)),
            ("odd", Value::Integer(value)) => Some(Value::Boolean(value % 2 != 0)),
            ("trunc", value) => value.real().map(|value| truncated(value.trunc())),
            ("round", value) => value.real().map(|value| truncated(value.round_ties_even())),
            ("int", Value::Real(value)) => Some(Value::Real(value.trunc())),
            ("succ", Value::Integer(value)) => Some(Value::Integer(value + 1)),
            ("pred", Value::Integer(value)) => Some(Value::Integer(value - 1)),
            ("lo", Value::Integer(value)) => Some(Value::Integer(value & 0xff)),
            ("hi", Value::Integer(value)) => Some(Value::Integer((value >> 8) & 0xff)),
            _ => None,
        }
    }

    fn cast(&mut self, value: Value, ty: &Type) -> Option<Value> {
        if self.semantics.is_enumeration(ty) {
            let wanted = value.ordinal()?;
            return self.enumeration(ty, |_, number| number == wanted);
        }
        let Type::Primitive(primitive) = self.semantics.base_type(ty) else {
            return None;
        };
        match primitive.class() {
            PrimitiveClass::Integer => {
                let (low, high) = primitive.integer_range()?;
                let number = value.ordinal()?;
                Some(Value::Integer(
                    (number - low).rem_euclid(high - low + 1) + low,
                ))
            }
            PrimitiveClass::Real => value.real().map(Value::Real),
            PrimitiveClass::Boolean => Some(Value::Boolean(value.ordinal()? != 0)),
            PrimitiveClass::Character => {
                let code = u32::try_from(value.ordinal()?).ok()?;
                char::from_u32(code).map(|character| Value::String(character.into()))
            }
            PrimitiveClass::String => match value {
                Value::String(_) => Some(value),
                _ => None,
            },
            _ => None,
        }
    }

    fn bound(&mut self, ty: &Type, is_high: bool) -> Option<Value> {
        let resolved = self.semantics.resolve_alias(ty);
        if let Some(values) = self.semantics.enumeration_values(&resolved) {
            let value = if is_high {
                values.last()
            } else {
                values.first()
            };
            return self.enumeration_value(*value?);
        }
        match &resolved {
            Type::Array(array) => {
                let index = array.indexes.first()?.clone();
                self.nested(|evaluator| evaluator.bound(&index, is_high))
            }
            Type::Set(element) => self.nested(|evaluator| evaluator.bound(element, is_high)),
            Type::Subrange(node, _) => {
                let (low, high) = self.semantics.subrange_bounds(*node)?;
                let tree = self.semantics.tree(node.unit);
                // The scope of the bounds is not known here, so only literals and signs work.
                let place = Place {
                    tree,
                    unit: node.unit,
                    resolution: &Resolution::default(),
                };
                let bound = if is_high { high } else { low };
                self.nested(|evaluator| evaluator.expression(place, bound))
            }
            Type::Primitive(primitive) => match primitive.class() {
                PrimitiveClass::Integer => primitive
                    .integer_range()
                    .map(|(low, high)| Value::Integer(if is_high { high } else { low })),
                PrimitiveClass::Boolean => Some(Value::Boolean(is_high)),
                _ => None,
            },
            _ => None,
        }
    }

    /// Only of types whose size is the same for all targets and settings.
    fn size(&mut self, ty: &Type) -> Option<i128> {
        match self.semantics.base_type(ty) {
            Type::Primitive(primitive) => Some(match primitive.canonical() {
                Primitive::Int8
                | Primitive::UInt8
                | Primitive::Boolean
                | Primitive::ByteBool
                | Primitive::AnsiChar => 1,
                Primitive::Int16
                | Primitive::UInt16
                | Primitive::Boolean16
                | Primitive::WordBool
                | Primitive::WideChar => 2,
                Primitive::Int32
                | Primitive::UInt32
                | Primitive::Single
                | Primitive::Boolean32
                | Primitive::LongBool => 4,
                Primitive::Real48 => 6,
                Primitive::Int64
                | Primitive::UInt64
                | Primitive::Double
                | Primitive::Currency
                | Primitive::Comp
                | Primitive::Boolean64
                | Primitive::QWordBool => 8,
                _ => return None,
            }),
            Type::Array(array) => {
                let mut size = self.size(&array.element)?;
                if array.indexes.is_empty() {
                    return None;
                }
                for index in &array.indexes {
                    let low = self.bound(index, false)?.ordinal()?;
                    let high = self.bound(index, true)?.ordinal()?;
                    size = size.checked_mul(high.checked_sub(low)?.checked_add(1)?)?;
                }
                Some(size)
            }
            _ => None,
        }
    }
}

fn combine(operator: BinaryOperator, left: Value, right: Value) -> Option<Value> {
    use BinaryOperator as Operator;
    use Value::{Boolean, Integer, Real};
    let is_comparison = matches!(
        operator,
        Operator::Equal
            | Operator::NotEqual
            | Operator::Less
            | Operator::LessEqual
            | Operator::Greater
            | Operator::GreaterEqual
    );
    if is_comparison {
        let ordering = match (&left, &right) {
            (Value::String(left), Value::String(right)) => left.cmp(right),
            (left, right) => match (left.ordinal(), right.ordinal()) {
                (Some(left), Some(right)) => left.cmp(&right),
                _ => left.real()?.partial_cmp(&right.real()?)?,
            },
        };
        return Some(Boolean(match operator {
            Operator::Equal => ordering.is_eq(),
            Operator::NotEqual => ordering.is_ne(),
            Operator::Less => ordering.is_lt(),
            Operator::LessEqual => ordering.is_le(),
            Operator::Greater => ordering.is_gt(),
            _ => ordering.is_ge(),
        }));
    }
    match (left, right) {
        (Integer(left), Integer(right)) => Some(Integer(match operator {
            Operator::Add => left.checked_add(right)?,
            Operator::Subtract => left.checked_sub(right)?,
            Operator::Multiply => left.checked_mul(right)?,
            Operator::IntegerDivide => left.checked_div(right)?,
            Operator::Modulo => left.checked_rem(right)?,
            Operator::Power => left.checked_pow(u32::try_from(right).ok()?)?,
            Operator::And => left & right,
            Operator::Or => left | right,
            Operator::Xor => left ^ right,
            // The compiler computes with 64 bits.
            Operator::ShiftLeft => {
                i128::from((left as i64).wrapping_shl(u32::try_from(right).ok()?))
            }
            Operator::ShiftRight => {
                i128::from((left as i64 as u64).wrapping_shr(u32::try_from(right).ok()?))
            }
            Operator::Divide => return real(left as f64 / right as f64),
            _ => return None,
        })),
        (Boolean(left), Boolean(right)) => Some(Boolean(match operator {
            Operator::And => left && right,
            Operator::Or => left || right,
            Operator::Xor => left != right,
            _ => return None,
        })),
        (Value::String(left), Value::String(right)) if operator == Operator::Add => {
            (left.len() + right.len() <= MAX_STRING).then(|| Value::String(left + &right))
        }
        (left @ (Integer(_) | Real(_)), right @ (Integer(_) | Real(_))) => {
            let (left, right) = (left.real()?, right.real()?);
            real(match operator {
                Operator::Add => left + right,
                Operator::Subtract => left - right,
                Operator::Multiply => left * right,
                Operator::Divide => left / right,
                Operator::Power => left.powf(right),
                _ => return None,
            })
        }
        _ => None,
    }
}

fn real(value: f64) -> Option<Value> {
    value.is_finite().then_some(Value::Real(value))
}

fn integer(text: &str) -> Option<i128> {
    let text = text.replace('_', "");
    let (digits, radix) = match text.as_bytes().first()? {
        b'$' => (text.get(1..)?, 16),
        b'&' => (text.get(1..)?, 8),
        b'%' => (text.get(1..)?, 2),
        _ => (text.as_str(), 10),
    };
    i128::from_str_radix(digits, radix).ok()
}

/// The content of a constant such as `'it''s'#13^J`.
fn string(text: &str) -> Option<String> {
    let mut result = String::new();
    let mut rest = text;
    // The strings of Delphi 12 with several lines.
    if text.starts_with("'''") && text.contains('\n') {
        return None;
    }
    while let Some(first) = rest.chars().next() {
        match first {
            '\'' => {
                let mut content = rest.get(1..)?;
                loop {
                    let end = content.find('\'')?;
                    result.push_str(content.get(..end)?);
                    content = content.get(end + 1..)?;
                    match content.strip_prefix('\'') {
                        Some(tail) => {
                            result.push('\'');
                            content = tail;
                        }
                        None => break,
                    }
                }
                rest = content;
            }
            '#' => {
                let content = rest.get(1..)?;
                let end = content
                    .char_indices()
                    .find(|(index, character)| {
                        !(character.is_ascii_hexdigit()
                            || *index == 0 && ['$', '&', '%'].contains(character))
                    })
                    .map_or(content.len(), |(index, _)| index);
                let code = integer(content.get(..end)?)?;
                result.push(char::from_u32(u32::try_from(code).ok()?)?);
                rest = content.get(end..)?;
            }
            '^' => {
                let letter = rest.chars().nth(1)?.to_ascii_uppercase();
                result.push(char::from_u32(u32::from(letter).checked_sub(64)?)?);
                rest = rest.get(1 + letter.len_utf8()..)?;
            }
            _ => return None,
        }
        if result.len() > MAX_STRING {
            return None;
        }
    }
    Some(result)
}
