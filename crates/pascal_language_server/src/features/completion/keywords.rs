//! The words of the language that can stand at a position.

use super::context::{Context, ContextKind, Place, TypeUse};
use crate::syntax::{
    ast::{DeclarationKind, ModeSwitches, StructureKind, TypeKind, UnitKind},
    names,
    token::{Keyword, TokenIndex, TokenKind},
};

/// The innermost open block in front of a position, found without the syntax tree because the code
/// around the position is often incomplete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OpenBlock {
    opener: Keyword,
    /// `except`, `finally` or `else` between the opener and the position.
    part: Option<Keyword>,
}

/// Statements which need another word behind their expression.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    Then,
    Do,
    Of,
    ForVariable,
    ForStart,
    Raise,
    None,
}

const DECLARATION_DIRECTIVES: &[&str] = &[
    "overload",
    "inline",
    "stdcall",
    "cdecl",
    "register",
    "pascal",
    "safecall",
    "deprecated",
    "platform",
    "experimental",
    "unimplemented",
];

impl Context<'_> {
    pub(super) fn keywords(&self) -> Vec<&'static str> {
        match self.kind {
            ContextKind::Statement => self.statement_keywords(),
            ContextKind::CaseLabel(_) => {
                let mut words = vec!["end"];
                if self
                    .previous
                    .is_some_and(|previous| self.kind_of(previous) == TokenKind::Semicolon)
                {
                    words.push("else");
                }
                words
            }
            ContextKind::Expression | ContextKind::FieldOrValue => self.expression_keywords(),
            ContextKind::Operator { is_new_line } => {
                let mut words = self.operator_keywords();
                if is_new_line && matches!(self.place, Place::Statements(_)) {
                    words.extend(self.statement_keywords());
                }
                words
            }
            ContextKind::Type(usage) => self.type_keywords(usage),
            ContextKind::ParameterStart => {
                let mut words = vec!["const", "var", "out"];
                if !self.is_delphi() {
                    words.push("constref");
                }
                words
            }
            ContextKind::MemberStart => self.member_keywords(),
            ContextKind::ClassMember => match self.place {
                Place::Structure(_) => vec![
                    "procedure",
                    "function",
                    "constructor",
                    "destructor",
                    "property",
                    "var",
                    "threadvar",
                    "operator",
                ],
                _ => vec![
                    "procedure",
                    "function",
                    "constructor",
                    "destructor",
                    "operator",
                ],
            },
            ContextKind::StrictVisibility => vec!["private", "protected"],
            ContextKind::Words(words) => words.to_vec(),
            ContextKind::UsedFile => vec!["in"],
            ContextKind::DeclarationStart => self.declaration_keywords(),
            ContextKind::RoutineDirective(_) => {
                let mut words = match self.place {
                    Place::Header(_) if self.is_member_header() => self.member_keywords(),
                    _ => self.declaration_keywords(),
                };
                words.extend(self.routine_directives());
                words
            }
            ContextKind::PropertySpecifier(id) => self.property_specifiers(id),
            ContextKind::Inherited => Vec::new(),
            _ => Vec::new(),
        }
    }

    pub(super) fn is_delphi(&self) -> bool {
        use crate::syntax::ast::CompilerMode;
        matches!(
            self.tree.switches_at(self.next).mode,
            CompilerMode::Delphi | CompilerMode::DelphiUnicode
        )
    }

    pub(super) fn has_switch(&self, switch: ModeSwitches) -> bool {
        self.tree.switches_at(self.next).switches.contains(switch)
    }

    fn open_block(&self) -> Option<OpenBlock> {
        let Place::Statements(block) = self.place else {
            return None;
        };
        let start = self.tree.statements.get(block)?.span.start;
        let previous = self.previous?;
        let mut depth = 0usize;
        let mut part = None;
        for index in (start.0..=previous.0).rev() {
            let TokenKind::Keyword(keyword) = self.kind_of(TokenIndex(index)) else {
                continue;
            };
            match keyword {
                Keyword::End | Keyword::Until => depth += 1,
                Keyword::Begin | Keyword::Case | Keyword::Try | Keyword::Asm | Keyword::Repeat => {
                    match depth.checked_sub(1) {
                        Some(outer) => depth = outer,
                        None => {
                            return Some(OpenBlock {
                                opener: keyword,
                                part,
                            });
                        }
                    }
                }
                Keyword::Except | Keyword::Finally if depth == 0 => {
                    part = part.or(Some(keyword));
                }
                _ => {}
            }
        }
        None
    }

    /// The words which end the innermost block or a part of it.
    fn closing_keywords(&self) -> Vec<&'static str> {
        match self.open_block() {
            Some(OpenBlock {
                opener: Keyword::Repeat,
                ..
            }) => vec!["until"],
            Some(OpenBlock {
                opener: Keyword::Try,
                part: None,
            }) => vec!["finally", "except"],
            Some(OpenBlock {
                opener: Keyword::Try,
                part: Some(Keyword::Except),
            }) => {
                if self.previous.is_some_and(|previous| {
                    matches!(
                        self.kind_of(previous),
                        TokenKind::Semicolon | TokenKind::Keyword(Keyword::Except)
                    )
                }) {
                    vec!["end", "on"]
                } else {
                    vec!["end"]
                }
            }
            Some(_) => vec!["end"],
            None if self.is_in_program_code() => vec!["end", "finalization"],
            None => vec!["end"],
        }
    }

    fn is_in_program_code(&self) -> bool {
        matches!(self.place, Place::Statements(block)
            if self.tree.initialization == Some(block) && self.tree.kind == UnitKind::Unit)
    }

    fn statement_keywords(&self) -> Vec<&'static str> {
        let mut words = vec![
            "if",
            "for",
            "while",
            "repeat",
            "case",
            "with",
            "try",
            "begin",
            "raise",
            "inherited",
            "goto",
            "asm",
        ];
        if self.has_switch(ModeSwitches::INLINE_VARIABLES) {
            words.extend(["var", "const"]);
        }
        words.extend(self.closing_keywords());
        if self
            .previous
            .is_some_and(|previous| self.kind_of(previous) == TokenKind::Keyword(Keyword::Then))
        {
            words.push("else");
        }
        words
    }

    fn expression_keywords(&self) -> Vec<&'static str> {
        let mut words = vec!["nil", "not"];
        if matches!(self.place, Place::Statements(_)) {
            words.push("inherited");
            if self.has_switch(ModeSwitches::ANONYMOUS_FUNCTIONS) {
                words.extend(["procedure", "function"]);
            }
        }
        if !self.is_delphi() {
            words.push("specialize");
        }
        words
    }

    fn pending(&self) -> Pending {
        let Some(previous) = self.previous else {
            return Pending::None;
        };
        let mut has_assignment = false;
        let mut has_in = false;
        for index in (0..=previous.0).rev().take(400) {
            match self.kind_of(TokenIndex(index)) {
                TokenKind::Assign => has_assignment = true,
                TokenKind::Keyword(keyword) => match keyword {
                    Keyword::If => return Pending::Then,
                    Keyword::While | Keyword::With | Keyword::To | Keyword::DownTo => {
                        return Pending::Do;
                    }
                    Keyword::In => has_in = true,
                    Keyword::Case => return Pending::Of,
                    Keyword::Raise => return Pending::Raise,
                    Keyword::For => {
                        return if has_assignment {
                            Pending::ForStart
                        } else if has_in {
                            Pending::Do
                        } else {
                            Pending::ForVariable
                        };
                    }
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
                    | Keyword::Until => return Pending::None,
                    _ => {}
                },
                TokenKind::Semicolon => return Pending::None,
                TokenKind::Identifier if self.name_of(TokenIndex(index)) == names::ON => {
                    return Pending::Do;
                }
                _ => {}
            }
        }
        Pending::None
    }

    /// Whether the statement in front of the position is a branch of `if`.
    fn can_be_followed_by_else(&self) -> bool {
        let Some(previous) = self.previous else {
            return false;
        };
        for index in (0..=previous.0).rev().take(400) {
            match self.kind_of(TokenIndex(index)) {
                TokenKind::Keyword(Keyword::Then | Keyword::End) => return true,
                TokenKind::Semicolon
                | TokenKind::Keyword(
                    Keyword::Begin | Keyword::Else | Keyword::Do | Keyword::Repeat | Keyword::Try,
                ) => return false,
                _ => {}
            }
        }
        false
    }

    fn operator_keywords(&self) -> Vec<&'static str> {
        let mut words = Vec::new();
        if self
            .previous
            .is_some_and(|previous| self.kind_of(previous) != TokenKind::Keyword(Keyword::End))
        {
            words.extend([
                "and", "or", "xor", "div", "mod", "shl", "shr", "in", "is", "as",
            ]);
        }
        if !matches!(self.place, Place::Statements(_)) {
            return words;
        }
        match self.pending() {
            Pending::Then => words.push("then"),
            Pending::Do => words.push("do"),
            Pending::Of => words.push("of"),
            Pending::ForStart => words.extend(["to", "downto"]),
            Pending::ForVariable => {}
            Pending::Raise => words.push("at"),
            Pending::None => {
                if self.can_be_followed_by_else() {
                    words.push("else");
                }
                words.extend(self.closing_keywords());
            }
        }
        words
    }

    fn type_keywords(&self, usage: TypeUse) -> Vec<&'static str> {
        let is_delphi = self.is_delphi();
        let mut words = Vec::new();
        match usage {
            TypeUse::Any => {
                words.extend(["string", "array", "set", "file", "procedure", "function"]);
                if matches!(self.place, Place::Structure(_) | Place::Section) {
                    words.extend(["record", "packed"]);
                }
            }
            TypeUse::Definition => {
                words.extend([
                    "class",
                    "record",
                    "interface",
                    "object",
                    "array",
                    "set",
                    "file",
                    "string",
                    "packed",
                    "procedure",
                    "function",
                    "type",
                ]);
                if is_delphi || self.has_switch(ModeSwitches::FUNCTION_REFERENCES) {
                    words.push("reference");
                }
            }
            TypeUse::Extended => words.push("string"),
            TypeUse::Index
            | TypeUse::Heritage
            | TypeUse::ClassTest
            | TypeUse::Exception
            | TypeUse::Interface => {}
        }
        if !is_delphi && usage != TypeUse::Exception {
            words.push("specialize");
        }
        words
    }

    fn structure_kind(&self) -> Option<StructureKind> {
        let previous = self.previous?;
        self.tree
            .types
            .iter()
            .filter_map(|(_, node)| match &node.kind {
                TypeKind::Structure(structure) if node.span.contains(previous) => {
                    Some((node.span.start, structure.kind))
                }
                _ => None,
            })
            .max_by_key(|(start, _)| *start)
            .map(|(_, kind)| kind)
    }

    fn is_member_header(&self) -> bool {
        let Place::Header(routine) = self.place else {
            return false;
        };
        self.tree
            .declarations
            .get(routine)
            .and_then(|routine| routine.parent)
            .and_then(|parent| self.tree.declarations.get(parent))
            .is_some_and(|parent| matches!(parent.kind, DeclarationKind::Type(_)))
    }

    fn member_keywords(&self) -> Vec<&'static str> {
        let kind = self.structure_kind().unwrap_or(StructureKind::Class);
        if kind.is_interface() {
            return vec!["procedure", "function", "property", "end"];
        }
        let mut words = vec![
            "procedure",
            "function",
            "property",
            "constructor",
            "private",
            "protected",
            "public",
            "strict",
            "class",
            "const",
            "type",
            "var",
            "end",
        ];
        if kind != StructureKind::Record {
            words.push("destructor");
        }
        if kind == StructureKind::Class {
            words.push("published");
        }
        if kind == StructureKind::Record {
            words.push("case");
        }
        if !self.is_delphi() {
            words.push("generic");
        }
        words
    }

    fn declaration_keywords(&self) -> Vec<&'static str> {
        let has_header = self.tree.name.is_some() || self.tree.interface.is_some();
        let Some(previous) = self.previous else {
            return vec!["unit", "program", "library", "uses", "type", "const", "var"];
        };
        let mut words = vec!["const", "type", "var", "procedure", "function"];
        if self.is_in_routine() {
            words.extend(["label", "begin"]);
            return words;
        }
        words.extend(["resourcestring", "threadvar"]);
        if !self.is_delphi() {
            words.extend(["operator", "generic"]);
        }
        let in_interface = self
            .tree
            .interface
            .as_ref()
            .is_some_and(|section| previous < section.span.end);
        if in_interface {
            if self.tree.implementation.is_none() {
                words.push("implementation");
            }
        } else if self.tree.interface.is_none() && self.tree.kind == UnitKind::Unit && has_header {
            return vec!["interface"];
        } else {
            words.extend(["class", "constructor", "destructor", "begin"]);
            if self.tree.kind != UnitKind::Program {
                words.extend(["initialization", "finalization", "end"]);
            }
        }
        let is_start_of_section =
            matches!(
                self.kind_of(previous),
                TokenKind::Keyword(Keyword::Interface | Keyword::Implementation)
            ) || self.tree.kind != UnitKind::Unit
                && self.tree.implementation.as_ref().is_some_and(|section| {
                    section.uses.is_empty() && section.declarations.is_empty()
                });
        if is_start_of_section {
            words.push("uses");
        }
        words
    }

    /// Whether the position is between the header of a routine and its `begin`.
    fn is_in_routine(&self) -> bool {
        let Some(previous) = self.previous else {
            return false;
        };
        self.tree.declarations.iter().any(|(_, declaration)| {
            matches!(&declaration.kind, DeclarationKind::Procedure(routine)
                if routine.header_end.0 <= previous.0 + 1
                    && declaration.span.contains(previous)
                    && routine
                        .body
                        .as_ref()
                        .and_then(|body| self.tree.statements.get(body.block))
                        .is_some_and(|block| previous < block.span.start))
        })
    }

    fn routine_directives(&self) -> Vec<&'static str> {
        let ContextKind::RoutineDirective(id) = self.kind else {
            return Vec::new();
        };
        let Some(declaration) = self.tree.declarations.get(id) else {
            return Vec::new();
        };
        let DeclarationKind::Procedure(routine) = &declaration.kind else {
            return Vec::new();
        };
        let mut words = DECLARATION_DIRECTIVES.to_vec();
        if self.is_member_header() {
            words.extend([
                "virtual",
                "dynamic",
                "override",
                "abstract",
                "reintroduce",
                "message",
            ]);
            if routine.is_class_member {
                words.push("static");
            }
            if self.is_delphi() {
                words.push("final");
            }
        } else {
            words.extend(["external", "assembler", "varargs"]);
            let in_implementation = self
                .tree
                .implementation
                .as_ref()
                .is_some_and(|section| section.span.start < declaration.span.start);
            if in_implementation {
                words.push("forward");
            }
        }
        words.retain(|word| !routine.has_directive(word));
        words
    }

    fn property_specifiers(&self, id: crate::syntax::ast::DeclarationId) -> Vec<&'static str> {
        let Some(DeclarationKind::Property(property)) = self
            .tree
            .declarations
            .get(id)
            .map(|declaration| &declaration.kind)
        else {
            return Vec::new();
        };
        let mut words = Vec::new();
        let mut add = |word, is_missing: bool| {
            if is_missing {
                words.push(word);
            }
        };
        add("read", property.read.is_none());
        add("write", property.write.is_none());
        add("stored", property.stored.is_none());
        add(
            "default",
            property.default.is_none() && !property.no_default,
        );
        add(
            "nodefault",
            property.default.is_none() && !property.no_default,
        );
        add("index", property.index.is_none() && property.read.is_none());
        add("implements", property.implements.is_empty());
        words
    }
}

/// Words to repeat in the case the file uses for its reserved words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum KeywordCase {
    #[default]
    Lower,
    Upper,
    /// `Begin`
    Capitalized,
}

impl KeywordCase {
    pub fn of(context: &Context) -> Self {
        let mut counts = [0usize; 3];
        for token in &context.tree.tokens {
            if token.file != context.file || !matches!(token.kind, TokenKind::Keyword(_)) {
                continue;
            }
            let spelling = context.tree.text(token.range()).as_bytes();
            let (Some(first), Some(second)) = (spelling.first(), spelling.get(1)) else {
                continue;
            };
            let index = match (first.is_ascii_uppercase(), second.is_ascii_uppercase()) {
                (true, true) => 1,
                (true, false) => 2,
                _ => 0,
            };
            if let Some(count) = counts.get_mut(index) {
                *count += 1;
            }
            if counts.iter().sum::<usize>() > 400 {
                break;
            }
        }
        let [lower, upper, capitalized] = counts;
        if upper > lower && upper > capitalized {
            Self::Upper
        } else if capitalized > lower {
            Self::Capitalized
        } else {
            Self::Lower
        }
    }

    pub fn apply(self, word: &str) -> String {
        match self {
            Self::Lower => word.to_owned(),
            Self::Upper => word.to_ascii_uppercase(),
            Self::Capitalized => {
                let mut characters = word.chars();
                characters
                    .next()
                    .map(|first| first.to_ascii_uppercase().to_string() + characters.as_str())
                    .unwrap_or_default()
            }
        }
    }
}
