//! The result of resolving a part of a unit.

use rustc_hash::FxHashMap;

use super::{builtins::Builtin, queries::ExpressionInfo, types::DeclarationRef, types::Type};
use crate::{
    syntax::{
        ast::{DeclarationId, ExpressionId},
        token::TokenIndex,
    },
    workspace::UnitKey,
};

/// What an identifier stands for.
#[derive(Clone, Copy, Debug)]
pub enum Definition {
    /// Of several declarations of the same thing always the main one: the full class instead of
    /// `TFoo = class;`, and the header in the class or interface section instead of the body.
    Declaration(DeclarationRef),
    Unit(UnitKey),
    Builtin(&'static Builtin),
    /// `Result` in a function.
    Result(DeclarationRef),
    /// `Self` in a method of the type.
    SelfInstance(DeclarationRef),
}

impl PartialEq for Definition {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Definition::Declaration(left), Definition::Declaration(right))
            | (Definition::Result(left), Definition::Result(right))
            | (Definition::SelfInstance(left), Definition::SelfInstance(right)) => left == right,
            (Definition::Unit(left), Definition::Unit(right)) => left == right,
            (Definition::Builtin(left), Definition::Builtin(right)) => left.is(right),
            _ => false,
        }
    }
}

impl Eq for Definition {}

impl Definition {
    pub fn declaration(&self) -> Option<DeclarationRef> {
        match self {
            Definition::Declaration(declaration) => Some(*declaration),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Access {
    /// The name in the declaration itself.
    Declaration,
    /// The name in the header of a body whose declaration is elsewhere.
    Implementation,
    Read,
    Write,
    /// `Inc(X)`, or an argument for a `var` or `out` parameter.
    ReadWrite,
    Call,
    /// `@Foo`, and routines assigned to procedural variables.
    Address,
    /// The name of a type or unit.
    Name,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reference {
    pub definition: Definition,
    pub access: Access,
}

/// An identifier without a declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unresolved {
    pub token: TokenIndex,
    /// False when it may well be declared in something that is missing: a unit that was not found,
    /// an ancestor or the type in front of the dot. Do not report those as errors.
    pub is_certain: bool,
    /// The name of a unit that was not found, in front of the dot.
    pub is_unit: bool,
}

/// What is known about the tokens and expressions of a part of a unit.
#[derive(Debug, Default)]
pub struct Resolution {
    /// Sorted by token. Besides identifiers this contains the `inherited` of a call without a name,
    /// and the `[` which calls a default property.
    pub references: Vec<(TokenIndex, Reference)>,
    pub unresolved: Vec<Unresolved>,
    pub expressions: FxHashMap<ExpressionId, ExpressionInfo>,
    /// The types of inline variables without a written type.
    pub inferred_types: FxHashMap<DeclarationId, Type>,
}

impl Resolution {
    pub fn reference(&self, token: TokenIndex) -> Option<&Reference> {
        let index = self
            .references
            .binary_search_by_key(&token, |(token, _)| *token)
            .ok()?;
        self.references.get(index).map(|(_, reference)| reference)
    }

    pub fn definition(&self, token: TokenIndex) -> Option<Definition> {
        self.reference(token).map(|reference| reference.definition)
    }

    pub fn expression(&self, expression: ExpressionId) -> Option<&ExpressionInfo> {
        self.expressions.get(&expression)
    }
}
