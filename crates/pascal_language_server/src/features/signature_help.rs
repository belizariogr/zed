//! The parameters of the call around the cursor.

use lsp_types::{
    Documentation, MarkupContent, MarkupKind, ParameterInformation, ParameterLabel, SignatureHelp,
    SignatureHelpParams, SignatureInformation,
};

use super::{FeatureResult, cursor::Cursor, documentation::markdown};
use crate::{
    semantics::{
        Builtin, BuiltinKind, Call, DeclarationRef, Definition, Environment, Semantics, Signature,
        source_text,
    },
    syntax::{
        ParsedUnit,
        ast::DeclarationKind,
        token::{Keyword, TokenIndex, TokenKind},
    },
    workspace::Workspace,
};

/// Names such as `Create` can have many overloads, but nobody reads the documentation of all.
const MAX_DOCUMENTED: usize = 12;

pub fn signature_help(
    workspace: &Workspace,
    parameters: &SignatureHelpParams,
) -> FeatureResult<Option<SignatureHelp>> {
    let Some(cursor) = Cursor::new(workspace, &parameters.text_document_position_params)? else {
        return Ok(None);
    };
    let Some(bracket) = open_bracket(&cursor) else {
        return Ok(None);
    };
    let help = match cursor.tree().token(bracket.token).map(|token| token.kind) {
        Some(TokenKind::LeftBracket) => property_help(&cursor, &bracket)?,
        _ => call_help(&cursor, &bracket)?,
    };
    workspace.check_cancelled()?;
    Ok(help)
}

/// The innermost open bracket of a call or index in front of the cursor.
struct OpenBracket {
    token: TokenIndex,
    /// The number of commas behind it.
    argument: usize,
    /// The first token behind the cursor.
    next: TokenIndex,
    /// Nothing stands between the bracket and the cursor.
    is_empty: bool,
}

fn open_bracket(cursor: &Cursor) -> Option<OpenBracket> {
    let tree = cursor.tree();
    let offset = cursor.offset;
    let next = tree
        .tokens
        .iter()
        .position(|token| {
            token.file == cursor.view.file
                && (token.end > offset || token.kind == TokenKind::EndOfFile)
        })
        .unwrap_or(tree.tokens.len());
    // The cursor in the middle of a token is behind its start.
    let is_inside = tree
        .tokens
        .get(next)
        .is_some_and(|token| token.start < offset && token.file == cursor.view.file);
    let end = next + usize::from(is_inside);
    let mut depth = 0usize;
    let mut argument = 0;
    for index in (0..end).rev() {
        let kind = tree.tokens.get(index)?.kind;
        match kind {
            TokenKind::RightParen | TokenKind::RightBracket => depth += 1,
            TokenKind::LeftParen | TokenKind::LeftBracket if depth > 0 => depth -= 1,
            TokenKind::LeftParen | TokenKind::LeftBracket => {
                let previous = tree.tokens.get(index.checked_sub(1)?)?.kind;
                let is_call = matches!(
                    previous,
                    TokenKind::Identifier
                        | TokenKind::RightParen
                        | TokenKind::RightBracket
                        | TokenKind::Caret
                        | TokenKind::Greater
                );
                if is_call {
                    return Some(OpenBracket {
                        token: TokenIndex(index as u32),
                        argument,
                        next: TokenIndex(next as u32),
                        is_empty: index + 1 == end,
                    });
                }
                // Parentheses around an expression, or a set. What was counted belongs to them.
                argument = 0;
            }
            TokenKind::Comma if depth == 0 => argument += 1,
            TokenKind::Semicolon
            | TokenKind::Assign
            | TokenKind::Keyword(
                Keyword::Begin
                | Keyword::End
                | Keyword::Do
                | Keyword::Try
                | Keyword::Repeat
                | Keyword::Var
                | Keyword::Type,
            ) => return None,
            _ => {}
        }
    }
    None
}

fn call_help(cursor: &Cursor, bracket: &OpenBracket) -> FeatureResult<Option<SignatureHelp>> {
    let semantics = &cursor.semantics;
    // The call of unfinished code ends in front of the next token.
    let previous = TokenIndex(bracket.next.0.saturating_sub(1).max(bracket.token.0));
    for token in [bracket.next, previous] {
        let position = semantics.position(cursor.unit(), token)?;
        if let Some(call) = position.call
            && is_call_of(cursor.tree(), &call, bracket.token)
        {
            return Ok(match call.builtin {
                Some(builtin) => builtin_help(builtin, bracket.argument),
                None => routine_help(semantics, &call, bracket),
            });
        }
    }
    Ok(None)
}

/// Whether the call is the one with this parenthesis and not one around it. That happens when the
/// inner one is the cast to a type.
fn is_call_of(tree: &ParsedUnit, call: &Call, open: TokenIndex) -> bool {
    let kind = |index: u32| tree.token(TokenIndex(index)).map(|token| token.kind);
    let is_behind_name = open.0 > 0 && kind(open.0 - 1) == Some(TokenKind::Identifier);
    match call.name {
        Some(name) if is_behind_name => name.0 + 1 == open.0,
        // `Foo<Integer>(`
        Some(name) => name < open && kind(name.0 + 1) == Some(TokenKind::Less),
        None => true,
    }
}

fn routine_help(
    semantics: &Semantics,
    call: &Call,
    bracket: &OpenBracket,
) -> Option<SignatureHelp> {
    if call.candidates.is_empty() {
        return None;
    }
    let has_parameter = |signature: &Signature| {
        bracket.argument < signature.parameters.len() || signature.has_variable_arguments
    };
    let chosen = call
        .candidates
        .get(call.chosen)
        .filter(|chosen| has_parameter(chosen) && !bracket.is_empty)
        .and(Some(call.chosen));
    let active = chosen
        .or_else(|| {
            call.candidates
                .iter()
                .position(|candidate| has_parameter(candidate))
        })
        .unwrap_or(call.chosen);
    let signatures = call
        .candidates
        .iter()
        .enumerate()
        .map(|(index, signature)| {
            let (label, parameters) = render(semantics, signature);
            let documentation = signature
                .routine
                .filter(|_| index < MAX_DOCUMENTED || index == active)
                .and_then(|routine| semantics.documentation(routine));
            information(label, &parameters, documentation, bracket.argument)
        })
        .collect();
    Some(help(signatures, active, bracket.argument))
}

/// The header and its parameters, each with its own type. The types are written as in the source, which
/// also works for unknown ones, unless they are those of an instance of a generic.
fn render(semantics: &Semantics, signature: &Signature) -> (String, Vec<String>) {
    let written = signature
        .routine
        .filter(|routine| !semantics.signature(*routine).depends_on_parameters())
        .and_then(|routine| Some((routine, semantics.routine(routine)?)));
    let label = semantics.render_signature(signature);
    let Some((declaration, routine)) = written else {
        if !signature.depends_on_parameters()
            && !signature.parameters.is_empty()
            && let Some(open) = label.find('(')
            && let Some(close) = label.rfind(')')
        {
            let parameters: Vec<String> = signature
                .parameters
                .iter()
                .map(|parameter| {
                    let rendered = semantics.render_declaration(parameter.declaration);
                    if rendered.is_empty() {
                        semantics.render_parameter(parameter)
                    } else {
                        rendered
                    }
                })
                .collect();
            let prefix = label.get(..=open).unwrap_or_default();
            let suffix = label.get(close..).unwrap_or_default();
            return (
                format!("{prefix}{}{suffix}", parameters.join("; ")),
                parameters,
            );
        }
        let parameters = signature
            .parameters
            .iter()
            .map(|parameter| semantics.render_parameter(parameter))
            .collect();
        return (label, parameters);
    };
    let tree = semantics.tree_of(declaration);
    let parameters: Vec<String> = signature
        .parameters
        .iter()
        .map(|parameter| semantics.render_declaration(parameter.declaration))
        .collect();
    let result = routine
        .result
        .and_then(|result| tree.types.get(result))
        .map(|result| format!(": {}", source_text(tree, result.span)))
        .unwrap_or_default();
    let name = label.split(['(', ':']).next().unwrap_or_default();
    let list = match parameters.len() {
        0 => String::new(),
        _ => format!("({})", parameters.join("; ")),
    };
    (format!("{name}{list}{result}"), parameters)
}

fn help(signatures: Vec<SignatureInformation>, active: usize, argument: usize) -> SignatureHelp {
    SignatureHelp {
        signatures,
        active_signature: Some(active as u32),
        active_parameter: Some(argument as u32),
    }
}

/// `parameters` are parts of the label in the same order.
fn information(
    label: String,
    parameters: &[String],
    documentation: Option<String>,
    argument: usize,
) -> SignatureInformation {
    let mut offset = label.find(['(', '[']).map_or(0, |offset| offset + 1);
    let mut ranges = Vec::new();
    for parameter in parameters {
        let Some(found) = label
            .get(offset..)
            .and_then(|rest| rest.find(parameter.as_str()))
        else {
            continue;
        };
        let start = offset + found;
        offset = start + parameter.len();
        let units = |end: usize| {
            label
                .get(..end)
                .map_or(0, |text| text.encode_utf16().count() as u32)
        };
        ranges.push(ParameterInformation {
            label: ParameterLabel::LabelOffsets([units(start), units(offset)]),
            documentation: None,
        });
    }
    SignatureInformation {
        label,
        documentation: documentation.map(|text| {
            Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: markdown(&text),
            })
        }),
        parameters: Some(ranges),
        active_parameter: Some(argument as u32),
    }
}

fn builtin_help(builtin: &Builtin, argument: usize) -> Option<SignatureHelp> {
    let BuiltinKind::Routine { signatures, .. } = &builtin.kind else {
        return None;
    };
    let parameters: Vec<Vec<String>> = signatures
        .iter()
        .map(|signature| builtin_parameters(signature))
        .collect();
    let active = parameters
        .iter()
        .position(|parameters| argument < parameters.len())
        .unwrap_or_else(|| signatures.len().saturating_sub(1));
    let signatures = signatures
        .iter()
        .zip(&parameters)
        .map(|(signature, parameters)| {
            // `WriteLn` takes any number of arguments.
            let argument = argument.min(parameters.len().saturating_sub(1));
            let documentation =
                (!builtin.documentation.is_empty()).then(|| builtin.documentation.to_owned());
            information((*signature).to_owned(), parameters, documentation, argument)
        })
        .collect();
    let last = parameters
        .get(active)
        .map_or(0, |parameters| parameters.len());
    Some(help(
        signatures,
        active,
        argument.min(last.saturating_sub(1)),
    ))
}

/// The parts between the semicolons of a header such as `procedure Val(const S: string; var V)`.
fn builtin_parameters(signature: &str) -> Vec<String> {
    let content = signature
        .split_once('(')
        .and_then(|(_, rest)| rest.rsplit_once(')'))
        .map_or("", |(content, _)| content);
    content
        .split(';')
        .map(|parameter| parameter.trim_matches([' ', '[', ']']).to_owned())
        .filter(|parameter| !parameter.is_empty())
        .collect()
}

/// The indexes of `Lines.Strings[0]` and `Lines[0]`.
fn property_help(cursor: &Cursor, bracket: &OpenBracket) -> FeatureResult<Option<SignatureHelp>> {
    let semantics = &cursor.semantics;
    let Some(resolution) = cursor.resolution(bracket.token)? else {
        return Ok(None);
    };
    let has_parameters = |property: DeclarationRef| {
        let (full, _) = semantics.full_property(property);
        matches!(semantics.declaration(full).map(|found| &found.kind),
            Some(DeclarationKind::Property(property)) if !property.parameters.is_empty())
    };
    let named = resolution
        .definition(TokenIndex(bracket.token.0.saturating_sub(1)))
        .and_then(|definition| match definition {
            Definition::Declaration(declaration) => Some(declaration),
            _ => None,
        })
        .filter(|declaration| has_parameters(*declaration))
        .map(|property| (property, Environment::EMPTY));
    let property = named.or_else(|| {
        // The longest expression in front of the bracket.
        let (_, info) = resolution
            .expressions
            .iter()
            .filter_map(|(id, info)| {
                let span = cursor.tree().expressions.get(*id)?.span;
                (span.end == bracket.token).then_some((span.start, info))
            })
            .min_by_key(|(start, _)| *start)?;
        semantics.default_property_of(&semantics.resolve_alias(&info.ty))
    });
    let Some((property, environment)) = property else {
        return Ok(None);
    };
    let (full, _) = semantics.full_property(property);
    let Some(DeclarationKind::Property(found)) =
        semantics.declaration(full).map(|found| &found.kind)
    else {
        return Ok(None);
    };
    let parameters: Vec<String> = found
        .parameters
        .iter()
        .map(|id| semantics.render_declaration(DeclarationRef::new(full.unit, *id)))
        .collect();
    let ty = semantics.declared_type(property).substitute(&environment);
    let label = format!(
        "property {}[{}]: {}",
        semantics.qualified_name(property),
        parameters.join("; "),
        semantics.render_type(&ty)
    );
    let documentation = semantics.documentation(property);
    let information = information(label, &parameters, documentation, bracket.argument);
    Ok(Some(help(vec![information], 0, bracket.argument)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::test_support::{Fixture, no_progress};

    const UNIT: &str = "unit A;\n{$mode objfpc}{$H+}\ninterface\ntype\n\
         \x20 TCallback = procedure(Code: Integer; const Text: string) of object;\n\
         \x20 TList = class\n\
         \x20   constructor Create(AOwner: TObject; ACount: Integer = 0);\n\
         \x20   function Get(Index: Integer): string;\n\
         \x20   property Items[Index: Integer]: string read Get; default;\n\
         \x20   property Cells[Column, Row: Integer]: string;\n\
         \x20   generic function Map<T>(Item: T): T;\n\
         \x20 end;\n\
         function Add(A, B: Integer): Integer; overload;\n\
         // Joins\n\
         function Add(const A, B: string; Trim: Boolean = False): string; overload;\n\
         function Add(A: Double): Double; overload;\n\
         implementation\n\
         procedure Run(List: TList; Callback: TCallback);\nvar S: string; I: Integer;\nbegin\n";

    /// The active signature with the active parameter in angle brackets, and the number of signatures.
    #[track_caller]
    fn check(line: &str, expected: &str) {
        let text = format!("{UNIT}  {line}\nend;\nend.\n").replace('|', "«cursor»");
        let fixture = Fixture::new(&[("a.pas", &text)]);
        let parameters = SignatureHelpParams {
            context: None,
            text_document_position_params: fixture.position("cursor"),
            work_done_progress_params: no_progress(),
        };
        let help = signature_help(fixture.workspace(), &parameters).unwrap();
        let shown = help.map_or("nothing".to_owned(), |help| {
            let active = &help.signatures[help.active_signature.unwrap() as usize];
            let mut label = active.label.clone();
            let parameters = active.parameters.as_ref().unwrap();
            if let Some(parameter) = parameters.get(active.active_parameter.unwrap() as usize)
                && let ParameterLabel::LabelOffsets([start, end]) = parameter.label
            {
                label.insert(end as usize, '>');
                label.insert(start as usize, '<');
            }
            format!("{label} {}", help.signatures.len())
        });
        assert_eq!(shown, expected, "in {line}");
    }

    #[test]
    fn overloads_follow_the_arguments() {
        let integers = "function Add(<A: Integer>; B: Integer): Integer 3";
        check("Add(|);", integers);
        check("Add(|", integers);
        check(
            "Add(1, |);",
            "function Add(A: Integer; <B: Integer>): Integer 3",
        );
        check(
            "Add('a', |);",
            "function Add(const A: string; <const B: string>; Trim: Boolean = False): string 3",
        );
        check(
            "Add(S, |",
            "function Add(const A: string; <const B: string>; Trim: Boolean = False): string 3",
        );
        check(
            "Add(1, 2, |);",
            "function Add(const A: string; const B: string; <Trim: Boolean = False>): string 3",
        );
        check("Add(1.5|);", "function Add(<A: Double>): Double 3");
    }

    #[test]
    fn nested_calls() {
        check(
            "Add(Add(1, 2|), 3);",
            "function Add(A: Integer; <B: Integer>): Integer 3",
        );
        check(
            "Add(Add(1, 2), |3);",
            "function Add(A: Integer; <B: Integer>): Integer 3",
        );
        check(
            "I := Add((I + |1) * 2, 1);",
            "function Add(<A: Integer>; B: Integer): Integer 3",
        );
        check("Add(1, 2)|;", "nothing");
        check("Add|(1, 2);", "nothing");
        check("if (I = |1) then ;", "nothing");
    }

    #[test]
    fn methods_and_procedural_values() {
        check(
            "List := TList.Create(nil, |);",
            "constructor TList.Create(AOwner: TObject; <ACount: Integer = 0>) 1",
        );
        check(
            "Callback(1, |);",
            "procedure(Code: Integer; <const Text: string>) of object 1",
        );
        check("I := Integer(|S);", "nothing");
        check("Add(Integer(|S), 1);", "nothing");
    }

    #[test]
    fn properties() {
        check(
            "S := List.Items[|0];",
            "property TList.Items[<Index: Integer>]: string 1",
        );
        check(
            "S := List[|];",
            "property TList.Items[<Index: Integer>]: string 1",
        );
        check(
            "S := List.Cells[1, |2];",
            "property TList.Cells[Column: Integer; <Row: Integer>]: string 1",
        );
        check("S := S[|1];", "nothing");
    }

    #[test]
    fn routines_of_the_compiler() {
        check("Inc(I|);", "procedure Inc(<var X: Ordinal>) 2");
        check(
            "Inc(I, |1);",
            "procedure Inc(var X: Ordinal; <Increment: LongInt>) 2",
        );
        check(
            "WriteLn(I, I, I, |);",
            "procedure WriteLn([var F: Text;] <Args: arguments>) 1",
        );
    }

    #[test]
    fn declarations_are_no_calls() {
        check(
            "end;\nprocedure Other(A: Integer; |B: Integer);\nbegin",
            "nothing",
        );
        check("end;\nprocedure Other(|A: Integer);\nbegin", "nothing");
    }
}
