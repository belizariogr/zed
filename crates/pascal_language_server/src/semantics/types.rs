//! The type model. Types are values: named types refer to their declaration, everything else is
//! described structurally, so substituting generic parameters needs no copies of declarations.

use std::sync::Arc;

use smallvec::SmallVec;

use crate::{
    syntax::ast::{DeclarationId, ExpressionId, ParameterModifier, TypeId},
    workspace::UnitKey,
};

/// A declaration of some unit. Stays valid as long as the tokens of the section it is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeclarationRef {
    pub unit: UnitKey,
    pub id: DeclarationId,
}

impl DeclarationRef {
    pub fn new(unit: UnitKey, id: DeclarationId) -> Self {
        Self { unit, id }
    }
}

/// A type node of some unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TypeRef {
    pub unit: UnitKey,
    pub id: TypeId,
}

/// Types which exist without a declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Primitive {
    Int8,
    UInt8,
    Int16,
    UInt16,
    Int32,
    UInt32,
    Int64,
    UInt64,
    /// The type of integer constants for display. Otherwise the same as `Int32`.
    Integer,
    Single,
    Double,
    Extended,
    Real48,
    Currency,
    Comp,
    Boolean,
    Boolean16,
    Boolean32,
    Boolean64,
    ByteBool,
    WordBool,
    LongBool,
    QWordBool,
    AnsiChar,
    WideChar,
    /// `Char` where it stands for `AnsiChar`.
    CharAsAnsi,
    /// `Char` where it stands for `WideChar`.
    CharAsWide,
    ShortString,
    AnsiString,
    WideString,
    UnicodeString,
    /// The keyword `string` where it stands for one of the types above.
    StringAsShort,
    StringAsAnsi,
    StringAsUnicode,
    Pointer,
    Variant,
    OleVariant,
    Text,
}

/// Groups of types with the same operators and conversions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrimitiveClass {
    Integer,
    Real,
    Boolean,
    Character,
    String,
    Pointer,
    Variant,
    File,
}

impl Primitive {
    /// The type without the name under which it was used.
    pub fn canonical(self) -> Self {
        match self {
            Primitive::Integer => Primitive::Int32,
            Primitive::CharAsAnsi => Primitive::AnsiChar,
            Primitive::CharAsWide => Primitive::WideChar,
            Primitive::StringAsShort => Primitive::ShortString,
            Primitive::StringAsAnsi => Primitive::AnsiString,
            Primitive::StringAsUnicode => Primitive::UnicodeString,
            other => other,
        }
    }

    pub fn class(self) -> PrimitiveClass {
        match self.canonical() {
            Primitive::Int8
            | Primitive::UInt8
            | Primitive::Int16
            | Primitive::UInt16
            | Primitive::Int32
            | Primitive::UInt32
            | Primitive::Int64
            | Primitive::UInt64 => PrimitiveClass::Integer,
            Primitive::Single
            | Primitive::Double
            | Primitive::Extended
            | Primitive::Real48
            | Primitive::Currency
            | Primitive::Comp => PrimitiveClass::Real,
            Primitive::Boolean
            | Primitive::Boolean16
            | Primitive::Boolean32
            | Primitive::Boolean64
            | Primitive::ByteBool
            | Primitive::WordBool
            | Primitive::LongBool
            | Primitive::QWordBool => PrimitiveClass::Boolean,
            Primitive::AnsiChar | Primitive::WideChar => PrimitiveClass::Character,
            Primitive::ShortString
            | Primitive::AnsiString
            | Primitive::WideString
            | Primitive::UnicodeString => PrimitiveClass::String,
            Primitive::Variant | Primitive::OleVariant => PrimitiveClass::Variant,
            Primitive::Text => PrimitiveClass::File,
            _ => PrimitiveClass::Pointer,
        }
    }

    pub fn is_integer(self) -> bool {
        self.class() == PrimitiveClass::Integer
    }

    pub fn is_real(self) -> bool {
        self.class() == PrimitiveClass::Real
    }

    pub fn is_string(self) -> bool {
        self.class() == PrimitiveClass::String
    }

    pub fn is_character(self) -> bool {
        self.class() == PrimitiveClass::Character
    }

    pub fn is_boolean(self) -> bool {
        self.class() == PrimitiveClass::Boolean
    }

    pub fn is_variant(self) -> bool {
        self.class() == PrimitiveClass::Variant
    }

    /// Whether a string or character type has 16 bit characters.
    pub fn is_wide(self) -> bool {
        matches!(
            self.canonical(),
            Primitive::WideChar | Primitive::WideString | Primitive::UnicodeString
        )
    }

    /// Smallest and largest value of an integer type.
    pub fn integer_range(self) -> Option<(i128, i128)> {
        Some(match self.canonical() {
            Primitive::Int8 => (i8::MIN as i128, i8::MAX as i128),
            Primitive::UInt8 => (0, u8::MAX as i128),
            Primitive::Int16 => (i16::MIN as i128, i16::MAX as i128),
            Primitive::UInt16 => (0, u16::MAX as i128),
            Primitive::Int32 => (i32::MIN as i128, i32::MAX as i128),
            Primitive::UInt32 => (0, u32::MAX as i128),
            Primitive::Int64 => (i64::MIN as i128, i64::MAX as i128),
            Primitive::UInt64 => (0, u64::MAX as i128),
            _ => return None,
        })
    }

    /// The name in Free Pascal and Delphi.
    pub fn name(self) -> &'static str {
        match self {
            Primitive::Int8 => "ShortInt",
            Primitive::UInt8 => "Byte",
            Primitive::Int16 => "SmallInt",
            Primitive::UInt16 => "Word",
            Primitive::Int32 => "LongInt",
            Primitive::UInt32 => "LongWord",
            Primitive::Int64 => "Int64",
            Primitive::UInt64 => "QWord",
            Primitive::Integer => "Integer",
            Primitive::Single => "Single",
            Primitive::Double => "Double",
            Primitive::Extended => "Extended",
            Primitive::Real48 => "Real48",
            Primitive::Currency => "Currency",
            Primitive::Comp => "Comp",
            Primitive::Boolean => "Boolean",
            Primitive::Boolean16 => "Boolean16",
            Primitive::Boolean32 => "Boolean32",
            Primitive::Boolean64 => "Boolean64",
            Primitive::ByteBool => "ByteBool",
            Primitive::WordBool => "WordBool",
            Primitive::LongBool => "LongBool",
            Primitive::QWordBool => "QWordBool",
            Primitive::AnsiChar => "AnsiChar",
            Primitive::WideChar => "WideChar",
            Primitive::CharAsAnsi | Primitive::CharAsWide => "Char",
            Primitive::ShortString => "ShortString",
            Primitive::AnsiString => "AnsiString",
            Primitive::WideString => "WideString",
            Primitive::UnicodeString => "UnicodeString",
            Primitive::StringAsShort | Primitive::StringAsAnsi | Primitive::StringAsUnicode => {
                "string"
            }
            Primitive::Pointer => "Pointer",
            Primitive::Variant => "Variant",
            Primitive::OleVariant => "OleVariant",
            Primitive::Text => "Text",
        }
    }
}

/// What the parameters of generic types and routines stand for.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Environment(Option<Arc<Vec<(DeclarationRef, Type)>>>);

impl Environment {
    pub const EMPTY: Environment = Environment(None);

    pub fn new(bindings: Vec<(DeclarationRef, Type)>) -> Self {
        if bindings.is_empty() {
            Self(None)
        } else {
            Self(Some(Arc::new(bindings)))
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub fn bindings(&self) -> &[(DeclarationRef, Type)] {
        self.0.as_ref().map_or(&[], |bindings| bindings.as_slice())
    }

    pub fn get(&self, parameter: DeclarationRef) -> Option<&Type> {
        self.bindings()
            .iter()
            .find(|(declaration, _)| *declaration == parameter)
            .map(|(_, ty)| ty)
    }

    /// The bindings of this environment and those of `outer` for other parameters.
    pub fn extended(&self, outer: &Environment) -> Environment {
        if outer.is_empty() {
            return self.clone();
        }
        if self.is_empty() {
            return outer.clone();
        }
        let mut bindings = self.bindings().to_vec();
        for (parameter, ty) in outer.bindings() {
            if self.get(*parameter).is_none() {
                bindings.push((*parameter, ty.clone()));
            }
        }
        Self::new(bindings)
    }
}

/// `Unknown` is the type of everything that could not be resolved. Code which meets it must neither
/// guess nor report errors.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum Type {
    #[default]
    Unknown,
    /// What a call of a procedure without a result returns.
    Nothing,
    Nil,
    /// An untyped parameter, `Pointer^`, the elements of `file`.
    Untyped,
    Primitive(Primitive),
    /// A type with a name. It can be an alias, see [`super::Semantics::resolve_alias`]. The
    /// environment binds the parameters of the declaration and of the types it is nested in.
    Declared(DeclarationRef, Environment),
    /// The `T` of a generic itself.
    Parameter(DeclarationRef),
    /// A record, class, enumeration, ... without a name, as in `var X: record ... end`. The
    /// declaration is the one with the type.
    Anonymous(TypeRef, DeclarationRef, Environment),
    /// `Low..High` with the type of its bounds.
    Subrange(TypeRef, Arc<Type>),
    Pointer(Arc<Type>),
    ClassReference(Arc<Type>),
    Set(Arc<Type>),
    Array(Arc<ArrayType>),
    /// `array of const`
    ArrayOfConst,
    /// `file`, `file of T`
    File(Option<Arc<Type>>),
    Procedure(Arc<Signature>),
    /// The value of an integer parameter of a generic.
    Constant(TypeRefOrExpression),
}

/// The argument for a `const N: Integer` parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TypeRefOrExpression {
    pub unit: UnitKey,
    pub expression: ExpressionId,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ArrayType {
    /// One type per dimension, empty for dynamic and open arrays.
    pub indexes: SmallVec<[Type; 1]>,
    pub element: Type,
}

/// The parameters and the result of a routine or a procedural type.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Signature {
    /// The routine, `None` for procedural types.
    pub routine: Option<DeclarationRef>,
    pub parameters: Vec<Parameter>,
    /// `None` for procedures. For constructors the type which declares them.
    pub result: Option<Type>,
    pub is_constructor: bool,
    /// A method, or a type `of object`.
    pub is_method: bool,
    /// `reference to`
    pub is_reference: bool,
    /// C style functions with any number of further arguments.
    pub has_variable_arguments: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Parameter {
    pub declaration: DeclarationRef,
    pub modifier: ParameterModifier,
    /// `Untyped` for parameters without a type.
    pub ty: Type,
    pub has_default: bool,
}

impl Signature {
    pub fn required_parameters(&self) -> usize {
        self.parameters
            .iter()
            .rposition(|parameter| !parameter.has_default)
            .map_or(0, |position| position + 1)
    }

    pub fn accepts_count(&self, count: usize) -> bool {
        count >= self.required_parameters()
            && (count <= self.parameters.len() || self.has_variable_arguments)
    }
}

impl Type {
    pub fn pointer_to(target: Type) -> Self {
        Type::Pointer(Arc::new(target))
    }

    pub fn class_reference(target: Type) -> Self {
        Type::ClassReference(Arc::new(target))
    }

    pub fn set_of(element: Type) -> Self {
        Type::Set(Arc::new(element))
    }

    pub fn array_of(element: Type) -> Self {
        Type::Array(Arc::new(ArrayType {
            indexes: SmallVec::new(),
            element,
        }))
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, Type::Unknown)
    }

    pub fn or_else(self, other: impl FnOnce() -> Type) -> Type {
        if self.is_unknown() { other() } else { self }
    }

    /// The declaration behind a named type or a parameter of a generic.
    pub fn declaration(&self) -> Option<DeclarationRef> {
        match self {
            Type::Declared(declaration, _) | Type::Parameter(declaration) => Some(*declaration),
            _ => None,
        }
    }

    /// Whether [`Self::substitute`] could change the type.
    pub fn depends_on_parameters(&self) -> bool {
        match self {
            Type::Parameter(_) => true,
            Type::Declared(_, environment) | Type::Anonymous(_, _, environment) => environment
                .bindings()
                .iter()
                .any(|(_, ty)| ty.depends_on_parameters()),
            Type::Pointer(ty) | Type::ClassReference(ty) | Type::Set(ty) => {
                ty.depends_on_parameters()
            }
            Type::File(Some(ty)) => ty.depends_on_parameters(),
            Type::Array(array) => {
                array.element.depends_on_parameters()
                    || array.indexes.iter().any(Type::depends_on_parameters)
            }
            Type::Procedure(signature) => signature.depends_on_parameters(),
            _ => false,
        }
    }

    /// Replaces the parameters of generics by what they are bound to.
    pub fn substitute(&self, environment: &Environment) -> Type {
        if environment.is_empty() || !self.depends_on_parameters() {
            return self.clone();
        }
        self.substitute_within(environment, 0)
    }

    fn substitute_within(&self, environment: &Environment, depth: usize) -> Type {
        // `TFoo<T> = class(TFoo<TBar<T>>)` grows with every step.
        if depth > 12 {
            return Type::Unknown;
        }
        let substitute = |ty: &Type| ty.substitute_within(environment, depth + 1);
        let bind = |bound: &Environment| {
            Environment::new(
                bound
                    .bindings()
                    .iter()
                    .map(|(parameter, ty)| (*parameter, substitute(ty)))
                    .collect(),
            )
        };
        match self {
            Type::Parameter(declaration) => environment
                .get(*declaration)
                .cloned()
                .unwrap_or_else(|| self.clone()),
            Type::Declared(declaration, bound) if !bound.is_empty() => {
                Type::Declared(*declaration, bind(bound))
            }
            Type::Anonymous(node, owner, bound) if !bound.is_empty() => {
                Type::Anonymous(*node, *owner, bind(bound))
            }
            Type::Pointer(ty) => Type::Pointer(Arc::new(substitute(ty))),
            Type::ClassReference(ty) => Type::ClassReference(Arc::new(substitute(ty))),
            Type::Set(ty) => Type::Set(Arc::new(substitute(ty))),
            Type::File(Some(ty)) => Type::File(Some(Arc::new(substitute(ty)))),
            Type::Array(array) => Type::Array(Arc::new(ArrayType {
                indexes: array.indexes.iter().map(substitute).collect(),
                element: substitute(&array.element),
            })),
            Type::Procedure(signature) => {
                Type::Procedure(Arc::new(signature.map_types(&substitute)))
            }
            _ => self.clone(),
        }
    }
}

impl Signature {
    pub fn depends_on_parameters(&self) -> bool {
        self.parameters
            .iter()
            .any(|parameter| parameter.ty.depends_on_parameters())
            || self
                .result
                .as_ref()
                .is_some_and(Type::depends_on_parameters)
    }

    pub fn substitute(self: &Arc<Self>, environment: &Environment) -> Arc<Self> {
        if environment.is_empty() || !self.depends_on_parameters() {
            return self.clone();
        }
        Arc::new(self.map_types(&|ty| ty.substitute(environment)))
    }

    fn map_types(&self, map: &dyn Fn(&Type) -> Type) -> Self {
        Self {
            parameters: self
                .parameters
                .iter()
                .map(|parameter| Parameter {
                    ty: map(&parameter.ty),
                    ..parameter.clone()
                })
                .collect(),
            result: self.result.as_ref().map(map),
            ..self.clone()
        }
    }
}
