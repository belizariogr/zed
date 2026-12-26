//! Highlighting by what an identifier stands for.

use lsp_types::{
    Position, Range, SemanticTokenModifier, SemanticTokenType, SemanticTokensLegend, Uri,
};

use super::{FeatureResult, FileView};
use crate::{
    semantics::{Access, BuiltinKind, DeclarationRef, Definition, Part, Semantics, Type},
    syntax::{
        ParsedUnit,
        ast::{
            DeclarationKind, ParameterModifier, ProcedureKind, StructureKind, VariableKind,
            Visibility,
        },
        token::{FileRange, TokenKind, TokenSpan},
    },
    workspace::{UnitKey, Workspace},
};

/// Indexes into this list are the [`HighlightedToken::token_type`].
pub const TOKEN_TYPES: &[SemanticTokenType] = &[
    SemanticTokenType::NAMESPACE,
    SemanticTokenType::CLASS,
    SemanticTokenType::INTERFACE,
    SemanticTokenType::STRUCT,
    SemanticTokenType::ENUM,
    SemanticTokenType::ENUM_MEMBER,
    SemanticTokenType::TYPE,
    SemanticTokenType::TYPE_PARAMETER,
    SemanticTokenType::PARAMETER,
    SemanticTokenType::VARIABLE,
    SemanticTokenType::PROPERTY,
    SemanticTokenType::EVENT,
    SemanticTokenType::FUNCTION,
    SemanticTokenType::METHOD,
    SemanticTokenType::MACRO,
    SemanticTokenType::new("label"),
    SemanticTokenType::KEYWORD,
    SemanticTokenType::COMMENT,
];

const TYPE_NAMESPACE: u32 = 0;
const TYPE_CLASS: u32 = 1;
const TYPE_INTERFACE: u32 = 2;
const TYPE_STRUCT: u32 = 3;
const TYPE_ENUM: u32 = 4;
const TYPE_ENUM_MEMBER: u32 = 5;
const TYPE_TYPE: u32 = 6;
const TYPE_TYPE_PARAMETER: u32 = 7;
const TYPE_PARAMETER: u32 = 8;
const TYPE_VARIABLE: u32 = 9;
const TYPE_PROPERTY: u32 = 10;
const TYPE_EVENT: u32 = 11;
const TYPE_FUNCTION: u32 = 12;
const TYPE_METHOD: u32 = 13;
const TYPE_MACRO: u32 = 14;
const TYPE_LABEL: u32 = 15;
const TYPE_COMMENT: u32 = 17;

/// The bit `1 << index` of [`HighlightedToken::modifiers`] stands for an entry. The editor has rules for
/// them in `crates/pascal/languages/pascal/semantic_token_rules.json`.
pub const TOKEN_MODIFIERS: &[SemanticTokenModifier] = &[
    SemanticTokenModifier::DECLARATION,
    SemanticTokenModifier::READONLY,
    SemanticTokenModifier::DEFAULT_LIBRARY,
    SemanticTokenModifier::DEPRECATED,
    SemanticTokenModifier::STATIC,
    SemanticTokenModifier::ABSTRACT,
    SemanticTokenModifier::MODIFICATION,
    SemanticTokenModifier::new("inactive"),
    SemanticTokenModifier::new("local"),
    SemanticTokenModifier::new("global"),
    SemanticTokenModifier::new("field"),
    SemanticTokenModifier::new("published"),
];

const MOD_DECLARATION: u32 = 1 << 0;
const MOD_READONLY: u32 = 1 << 1;
const MOD_DEFAULT_LIBRARY: u32 = 1 << 2;
const MOD_DEPRECATED: u32 = 1 << 3;
const MOD_STATIC: u32 = 1 << 4;
const MOD_ABSTRACT: u32 = 1 << 5;
const MOD_MODIFICATION: u32 = 1 << 6;
const MOD_INACTIVE: u32 = 1 << 7;
const MOD_LOCAL: u32 = 1 << 8;
const MOD_GLOBAL: u32 = 1 << 9;
const MOD_FIELD: u32 = 1 << 10;
const MOD_PUBLISHED: u32 = 1 << 11;

pub fn legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: TOKEN_TYPES.to_vec(),
        token_modifiers: TOKEN_MODIFIERS.to_vec(),
    }
}

/// A token never spans lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HighlightedToken {
    pub start: Position,
    /// In UTF-16 code units, like positions.
    pub length: u32,
    pub token_type: u32,
    pub modifiers: u32,
}

/// The tokens of a document, or of a part of it, in the order of their positions.
pub fn semantic_tokens(
    workspace: &Workspace,
    uri: &Uri,
    range: Option<Range>,
) -> FeatureResult<Vec<HighlightedToken>> {
    let Some(view) = FileView::new(workspace, uri)? else {
        return Ok(Vec::new());
    };
    let byte_range = range.map(|range| {
        let start = view.offset(range.start);
        let end = view.offset(range.end);
        start..end
    });

    let semantics = Semantics::new(workspace);
    let tree = &*view.parsed;
    let mut output = Vec::new();

    for part in semantics.parts(view.unit) {
        workspace.check_cancelled()?;
        if let Some(ref wanted) = byte_range
            && !part_overlaps(&view, part, wanted)
        {
            continue;
        }
        let resolution = semantics.resolution(view.unit, part)?;
        for &(token_index, reference) in &resolution.references {
            let Some(token) = tree.token(token_index) else {
                continue;
            };
            if token.file != view.file || token.start >= token.end {
                continue;
            }
            if !matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword(_)) {
                continue;
            }
            if let Some(ref wanted) = byte_range
                && (token.end <= wanted.start || token.start >= wanted.end)
            {
                continue;
            }
            let (token_type, modifiers) = if token.from_macro {
                (TYPE_MACRO, 0)
            } else {
                classify(
                    &semantics,
                    view.unit,
                    reference.definition,
                    reference.access,
                )
            };
            push_range(&view, token.range(), token_type, modifiers, &mut output);
        }
    }

    for &inactive in &tree.inactive_ranges {
        if inactive.file != view.file || inactive.start >= inactive.end {
            continue;
        }
        if let Some(ref wanted) = byte_range
            && (inactive.end <= wanted.start || inactive.start >= wanted.end)
        {
            continue;
        }
        push_multiline(
            &view,
            inactive,
            byte_range.as_ref(),
            TYPE_COMMENT,
            MOD_INACTIVE,
            &mut output,
        );
    }

    output.sort_by_key(|token| (token.start.line, token.start.character, token.length));
    // Remove duplicate or overlapping tokens at the same start position (e.g. macro expansions).
    let mut deduped: Vec<HighlightedToken> = Vec::with_capacity(output.len());
    for token in output {
        if let Some(previous) = deduped.last()
            && previous.start.line == token.start.line
            && previous.start.character + previous.length > token.start.character
        {
            continue;
        }
        deduped.push(token);
    }
    Ok(deduped)
}

fn part_overlaps(view: &FileView, part: Part, wanted: &std::ops::Range<u32>) -> bool {
    let tree = &*view.parsed;
    let span = match part {
        Part::Interface => tree.interface.as_ref().map(|section| section.span),
        Part::Implementation => tree.implementation.as_ref().map(|section| section.span),
        Part::Body(id) => tree
            .declarations
            .get(id)
            .map(|declaration| declaration.span),
        Part::Initialization => {
            let start = tree
                .initialization
                .and_then(|id| tree.statements.get(id))
                .map(|statement| statement.span.start);
            let end = tree
                .finalization
                .or(tree.initialization)
                .and_then(|id| tree.statements.get(id))
                .map(|statement| statement.span.end);
            match (start, end) {
                (Some(start), Some(end)) => Some(TokenSpan::new(start, end)),
                _ => return true,
            }
        }
    };
    let Some(span) = span else {
        return false;
    };
    let Some(range) = view.span_range(span) else {
        return false;
    };
    range.end >= wanted.start && range.start <= wanted.end
}

fn classify(
    semantics: &Semantics<'_>,
    current_unit: UnitKey,
    definition: Definition,
    access: Access,
) -> (u32, u32) {
    let mut modifiers = 0u32;
    if matches!(access, Access::Declaration | Access::Implementation) {
        modifiers |= MOD_DECLARATION;
    }
    if matches!(access, Access::Write | Access::ReadWrite) {
        modifiers |= MOD_MODIFICATION;
    }

    match definition {
        Definition::Unit(_) => (TYPE_NAMESPACE, modifiers),
        Definition::Builtin(builtin) => {
            modifiers |= MOD_DEFAULT_LIBRARY;
            let token_type = match &builtin.kind {
                BuiltinKind::Type(_) | BuiltinKind::PointerType(_) => TYPE_TYPE,
                BuiltinKind::Constant { .. } => {
                    modifiers |= MOD_READONLY;
                    TYPE_VARIABLE
                }
                BuiltinKind::Routine { .. } => TYPE_FUNCTION,
            };
            (token_type, modifiers)
        }
        Definition::Result(_) | Definition::SelfInstance(_) => {
            (TYPE_VARIABLE, modifiers | MOD_DEFAULT_LIBRARY)
        }
        Definition::Declaration(declaration) => {
            classify_declaration(semantics, current_unit, declaration, modifiers)
        }
    }
}

fn classify_declaration(
    semantics: &Semantics<'_>,
    current_unit: UnitKey,
    declaration: DeclarationRef,
    mut modifiers: u32,
) -> (u32, u32) {
    let Some(found) = semantics.declaration(declaration) else {
        return (TYPE_VARIABLE, modifiers);
    };
    if found.hints.iter().any(|hint| hint.name == "deprecated") {
        modifiers |= MOD_DEPRECATED;
    }
    if found.visibility == Visibility::Published && found.parent.is_some() {
        modifiers |= MOD_PUBLISHED;
    }
    if declaration.unit != current_unit
        && semantics
            .tree_of(declaration)
            .name
            .as_ref()
            .is_some_and(|name| {
                name.parts.first().is_some_and(|part| {
                    semantics
                        .tree_of(declaration)
                        .token(*part)
                        .is_some_and(|t| t.name == "system")
                })
            })
    {
        modifiers |= MOD_DEFAULT_LIBRARY;
    }

    let tree = semantics.tree_of(declaration);
    let is_local = is_local_declaration(tree, found.parent);

    let token_type = match &found.kind {
        DeclarationKind::Type(_) => {
            let ty = semantics.type_of_declaration(declaration);
            match semantics.structure_kind(&ty) {
                Some(StructureKind::Class | StructureKind::Object) => TYPE_CLASS,
                Some(StructureKind::Interface | StructureKind::DispInterface) => TYPE_INTERFACE,
                Some(StructureKind::Record) => TYPE_STRUCT,
                _ if semantics.is_enumeration(&ty) => TYPE_ENUM,
                _ => TYPE_TYPE,
            }
        }
        DeclarationKind::TypeParameter(_) => TYPE_TYPE_PARAMETER,
        DeclarationKind::EnumerationValue { .. } => {
            modifiers |= MOD_READONLY;
            TYPE_ENUM_MEMBER
        }
        DeclarationKind::Constant(constant) => {
            modifiers |= MOD_READONLY;
            if constant.is_class_member {
                modifiers |= MOD_STATIC;
            } else if is_local {
                modifiers |= MOD_LOCAL;
            } else if found.parent.is_none() {
                modifiers |= MOD_GLOBAL;
            }
            TYPE_VARIABLE
        }
        DeclarationKind::Variable(variable) => {
            match variable.kind {
                VariableKind::Field => modifiers |= MOD_FIELD,
                VariableKind::ClassVariable => modifiers |= MOD_FIELD | MOD_STATIC,
                VariableKind::InlineConstant => {
                    modifiers |= MOD_READONLY | MOD_LOCAL;
                }
                VariableKind::Inline | VariableKind::ExceptionVariable => {
                    modifiers |= MOD_LOCAL;
                }
                VariableKind::Variable | VariableKind::ThreadVariable => {
                    if is_local {
                        modifiers |= MOD_LOCAL;
                    } else if found.parent.is_none() {
                        modifiers |= MOD_GLOBAL;
                    }
                }
            }
            TYPE_VARIABLE
        }
        DeclarationKind::Parameter(parameter) => {
            modifiers |= MOD_LOCAL;
            if matches!(
                parameter.modifier,
                ParameterModifier::Const | ParameterModifier::ConstRef
            ) {
                modifiers |= MOD_READONLY;
            }
            TYPE_PARAMETER
        }
        DeclarationKind::Property(property) => {
            if property.is_class_member {
                modifiers |= MOD_STATIC;
            }
            let full = semantics.property_with_accessors(declaration);
            if let Some(DeclarationKind::Property(full_property)) =
                semantics.declaration(full).map(|decl| &decl.kind)
                && full_property.write.is_none()
                && full_property.read.is_some()
            {
                modifiers |= MOD_READONLY;
            }
            let ty = semantics.declared_type(declaration);
            if matches!(
                semantics.resolve_alias(&ty),
                Type::Procedure(signature) if signature.is_method
            ) {
                TYPE_EVENT
            } else {
                TYPE_PROPERTY
            }
        }
        DeclarationKind::Procedure(routine) => {
            if routine.is_class_member {
                modifiers |= MOD_STATIC;
            }
            if routine.has_directive("abstract") {
                modifiers |= MOD_ABSTRACT;
            }
            if is_local {
                modifiers |= MOD_LOCAL;
            }
            let is_method = semantics.owner_of_routine(declaration).is_some()
                || matches!(
                    routine.kind,
                    ProcedureKind::Constructor | ProcedureKind::Destructor
                );
            if is_method {
                TYPE_METHOD
            } else {
                TYPE_FUNCTION
            }
        }
        DeclarationKind::Label => TYPE_LABEL,
    };

    (token_type, modifiers)
}

fn is_local_declaration(
    tree: &ParsedUnit,
    parent: Option<crate::syntax::ast::DeclarationId>,
) -> bool {
    parent.is_some_and(|parent| {
        tree.declarations
            .get(parent)
            .is_some_and(|declaration| matches!(declaration.kind, DeclarationKind::Procedure(_)))
    })
}

fn push_range(
    view: &FileView,
    range: FileRange,
    token_type: u32,
    modifiers: u32,
    output: &mut Vec<HighlightedToken>,
) {
    let lsp_range = view.range(range);
    if lsp_range.start.line != lsp_range.end.line {
        push_multiline(view, range, None, token_type, modifiers, output);
        return;
    }
    let length = lsp_range
        .end
        .character
        .saturating_sub(lsp_range.start.character);
    if length == 0 {
        return;
    }
    output.push(HighlightedToken {
        start: lsp_range.start,
        length,
        token_type,
        modifiers,
    });
}

fn push_multiline(
    view: &FileView,
    range: FileRange,
    clamp: Option<&std::ops::Range<u32>>,
    token_type: u32,
    modifiers: u32,
    output: &mut Vec<HighlightedToken>,
) {
    let text = &*view.source.text;
    let start = clamp
        .map_or(range.start, |clamp| range.start.max(clamp.start))
        .min(text.len() as u32) as usize;
    let end = clamp
        .map_or(range.end, |clamp| range.end.min(clamp.end))
        .min(text.len() as u32) as usize;
    if start >= end {
        return;
    }
    let mut offset = start;
    while offset < end {
        let rest = match text.get(offset..end) {
            Some(rest) => rest,
            None => break,
        };
        let line_len = rest.find('\n').unwrap_or(rest.len());
        let line = &rest[..line_len];
        let trimmed_end = line.trim_end_matches('\r').len();
        if trimmed_end > 0 {
            let lsp_range = view.source.range(offset, offset + trimmed_end);
            let length = lsp_range
                .end
                .character
                .saturating_sub(lsp_range.start.character);
            if length > 0 {
                output.push(HighlightedToken {
                    start: lsp_range.start,
                    length,
                    token_type,
                    modifiers,
                });
            }
        }
        offset += line_len + usize::from(line_len < rest.len());
    }
}

pub const NUMBERS_PER_TOKEN: usize = 5;

/// The relative encoding of the protocol.
pub fn encode(tokens: &[HighlightedToken]) -> Vec<u32> {
    let mut result = Vec::with_capacity(tokens.len() * NUMBERS_PER_TOKEN);
    let mut previous = Position::default();
    for token in tokens {
        if token.start < previous {
            log::error!("highlighted tokens are not sorted: {token:?}");
            continue;
        }
        let delta_line = token.start.line - previous.line;
        let delta_start = match delta_line {
            0 => token.start.character - previous.character,
            _ => token.start.character,
        };
        result.extend([
            delta_line,
            delta_start,
            token.length,
            token.token_type,
            token.modifiers,
        ]);
        previous = token.start;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::test_support::Fixture;

    #[test]
    fn positions_are_relative() {
        let token = |line, character| HighlightedToken {
            start: Position::new(line, character),
            length: 2,
            token_type: 3,
            modifiers: 4,
        };
        let tokens = [token(1, 5), token(1, 8), token(3, 2), token(2, 0)];
        assert_eq!(
            encode(&tokens),
            [[1, 5, 2, 3, 4], [0, 3, 2, 3, 4], [2, 2, 2, 3, 4]].concat()
        );
    }

    #[test]
    fn classifies_types_constants_methods_and_inactive_code() {
        let source = "\
unit Demo;
{$mode objfpc}{$H+}
interface
const
  MaxItems = 10;
type
  TColor = (clRed, clBlue);
  TBox = class
  private
    FWidth: Integer;
  public
    procedure Resize(NewWidth: Integer);
    property Width: Integer read FWidth;
  end;
implementation
procedure TBox.Resize(NewWidth: Integer);
begin
  FWidth := NewWidth + MaxItems;
{$IFDEF NEVER_DEFINED}
  FWidth := 0;
{$ENDIF}
end;
end.
";
        let fixture = Fixture::new(&[("Demo.pas", source)]);
        let tokens =
            semantic_tokens(fixture.workspace(), &fixture.files.uri("Demo.pas"), None).unwrap();
        assert!(
            tokens
                .iter()
                .any(|token| token.token_type == TYPE_CLASS
                    && token.modifiers & MOD_DECLARATION != 0),
            "expected class declaration token"
        );
        assert!(
            tokens
                .iter()
                .any(|token| token.token_type == TYPE_VARIABLE
                    && token.modifiers & MOD_READONLY != 0),
            "expected readonly constant token"
        );
        assert!(
            tokens
                .iter()
                .any(|token| token.token_type == TYPE_ENUM_MEMBER),
            "expected enum member token"
        );
        assert!(
            tokens.iter().any(|token| token.token_type == TYPE_VARIABLE
                && token.modifiers & MOD_MODIFICATION != 0),
            "expected write modification token"
        );
        assert!(
            tokens.iter().any(
                |token| token.token_type == TYPE_COMMENT && token.modifiers & MOD_INACTIVE != 0
            ),
            "expected inactive code token"
        );
    }
}
