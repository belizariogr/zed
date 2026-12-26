//! What is shown when the mouse rests on an identifier.

use lsp_types::{Hover, HoverContents, MarkupContent, MarkupKind, TextDocumentPositionParams};

use super::{
    FeatureResult,
    constant_values::{self, Value},
    cursor::{Cursor, Named},
    documentation::markdown,
    forms::FormCursor,
    navigation::{declaration_of_type, type_at},
    uri_of_path,
};
use crate::{
    semantics::{DeclarationRef, Definition, Primitive, Semantics, Type, source_text},
    syntax::{
        ast::{
            DeclarationKind, ProcedureDirective, ProcedureKind, PropertyDeclaration, StructureKind,
            TypeKind, VariableKind, Visibility,
        },
        token::TokenIndex,
    },
    workspace::Workspace,
};

/// Whole manuals are cut.
const MAX_DOCUMENTATION: usize = 4_000;

/// Records with up to this number of lines are shown completely.
const MAX_RECORD_LINES: usize = 16;

pub fn hover(
    workspace: &Workspace,
    position: &TextDocumentPositionParams,
) -> FeatureResult<Option<Hover>> {
    if let Some(form) = FormCursor::new(workspace, position)? {
        return hover_form(workspace, &form);
    }
    let Some(cursor) = Cursor::new(workspace, position)? else {
        return Ok(None);
    };
    let Some(named) = cursor.named()? else {
        return Ok(None);
    };
    let semantics = &cursor.semantics;
    let mut parts = Vec::new();
    let mut code = Vec::new();
    match named.definition {
        Definition::Declaration(declaration) => {
            let ty = type_at(&cursor, &named)?;
            code.push(signature(semantics, declaration, &named, &cursor)?);
            code.extend(definition_of_value_type(&cursor, declaration, &ty));
            parts.push(description(semantics, declaration));
            parts.extend(hints(semantics, declaration));
            let documentation = semantics
                .documentation(declaration)
                .map(|text| markdown(&text));
            parts.extend(documentation.map(shortened));
        }
        Definition::Unit(unit) => {
            code.push(semantics.render_definition_of(named.definition));
            parts.push(format!("`{}`", workspace.unit_path(unit).display()));
            parts.extend(
                semantics
                    .unit_documentation(unit)
                    .and_then(|text| without_license(&text))
                    .map(|text| markdown(&text)),
            );
        }
        Definition::Builtin(builtin) => {
            code.push(builtin.render());
            if !builtin.documentation.is_empty() {
                parts.push(builtin.documentation.to_owned());
            }
        }
        Definition::Result(routine) => {
            code.push(semantics.render_definition_of(named.definition));
            parts.push(format!("Result of `{}`", semantics.qualified_name(routine)));
        }
        Definition::SelfInstance(ty) => {
            code.push(semantics.render_definition_of(named.definition));
            code.push(semantics.render_declaration(ty));
            parts.push(description(semantics, ty));
        }
    }
    workspace.check_cancelled()?;
    parts.insert(0, format!("```pascal\n{}\n```", code.join("\n")));
    Ok(Some(Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: parts.join("\n\n"),
        }),
        range: Some(cursor.view.range(named.range)),
    }))
}

fn hover_form(workspace: &Workspace, form: &FormCursor<'_>) -> FeatureResult<Option<Hover>> {
    let Some(reference) = form.reference()? else {
        return Ok(None);
    };
    let semantics = Semantics::new(workspace);
    let Some(declaration) = reference.definition.declaration() else {
        return Ok(None);
    };
    let Some(found) = semantics.declaration(declaration) else {
        return Ok(None);
    };
    let tree = semantics.tree_of(declaration);
    let Some(token) = tree.token(found.name_token) else {
        return Ok(None);
    };
    let Some((path, range)) = workspace.locate(tree, token.range()) else {
        return Ok(None);
    };
    let Some(uri) = uri_of_path(&path) else {
        return Ok(None);
    };
    hover(
        workspace,
        &TextDocumentPositionParams::new(lsp_types::TextDocumentIdentifier::new(uri), range.start),
    )
}

fn untyped_constant_type(
    semantics: &Semantics<'_>,
    declaration: DeclarationRef,
    value: Option<&Value>,
) -> Type {
    let declared = semantics.declared_type(declaration);
    let Some(Value::Integer(number)) = value else {
        return declared;
    };
    if !matches!(
        semantics.base_type(&declared),
        Type::Primitive(primitive) if primitive.is_integer()
    ) {
        return declared;
    }
    Type::Primitive(
        if *number >= i32::MIN as i128 && *number <= i32::MAX as i128 {
            Primitive::Integer
        } else if *number >= i64::MIN as i128 && *number <= i64::MAX as i128 {
            Primitive::Int64
        } else {
            Primitive::UInt64
        },
    )
}

fn shortened(mut text: String) -> String {
    if text.len() <= MAX_DOCUMENTATION {
        return text;
    }
    let end = text
        .char_indices()
        .map(|(index, _)| index)
        .take_while(|index| *index <= MAX_DOCUMENTATION)
        .last()
        .unwrap_or(0);
    let end = text
        .get(..end)
        .and_then(|text| text.rfind('\n'))
        .unwrap_or(end);
    text.truncate(end);
    // The cut must not leave a code block open.
    if text.matches("```").count() % 2 == 1 {
        text.push_str("\n```");
    }
    text.push_str("\n\n...");
    text
}

/// Many units start with a comment that is mostly about their license.
fn without_license(text: &str) -> Option<String> {
    const WORDS: [&str; 7] = [
        "copyright",
        "license",
        "licence",
        "warranty",
        "(c)",
        "redistribut",
        "author",
    ];
    let paragraphs: Vec<&str> = text
        .split("\n\n")
        .filter(|paragraph| {
            let paragraph = paragraph.to_lowercase();
            !WORDS.iter().any(|word| paragraph.contains(word))
        })
        .take(4)
        .collect();
    let text = paragraphs.join("\n\n");
    text.chars().any(char::is_alphabetic).then_some(text)
}

/// The declaration as Pascal, with what the compiler finds out about it behind `//`.
fn signature(
    semantics: &Semantics,
    declaration: DeclarationRef,
    named: &Named,
    cursor: &Cursor,
) -> FeatureResult<String> {
    let text = semantics.render_declaration(declaration);
    let Some(found) = semantics.declaration(declaration) else {
        return Ok(text);
    };
    Ok(match &found.kind {
        DeclarationKind::Constant(constant) => {
            let computed = constant_values::value_of(semantics, declaration);
            let value = computed
                .as_ref()
                .map(|value| value.render(semantics))
                .filter(|value| {
                    let written = constant
                        .value
                        .and_then(|value| semantics.tree_of(declaration).expressions.get(value))
                        .map(|value| source_text(semantics.tree_of(declaration), value.span));
                    written.is_none_or(|written| !written.eq_ignore_ascii_case(value))
                });
            let ty = constant
                .ty
                .is_none()
                .then(|| untyped_constant_type(semantics, declaration, computed.as_ref()))
                .filter(|ty| !ty.is_unknown() && !constant.is_resource_string)
                .map(|ty| semantics.render_type(&ty));
            match (ty, value) {
                (Some(ty), Some(value)) => format!("{text} // {ty} = {value}"),
                (Some(note), None) | (None, Some(note)) => format!("{text} // {note}"),
                (None, None) => text,
            }
        }
        DeclarationKind::EnumerationValue { .. } => {
            match constant_values::value_of(semantics, declaration) {
                Some(Value::Enumeration(_, number)) => format!("{text} // {number}"),
                _ => text,
            }
        }
        DeclarationKind::Property(_) => {
            let text = text + &accessors(semantics, declaration);
            match instance_type(semantics, declaration, named, cursor)? {
                Some(ty) => format!("{text} // {ty}"),
                None => text,
            }
        }
        DeclarationKind::Procedure(_) => {
            if !semantics.signature(declaration).depends_on_parameters() {
                return Ok(text);
            }
            // `function TList<T>.First: T` with the types of this list.
            let instance = named
                .token
                .map(|token| cursor.resolution(token))
                .transpose()?
                .flatten()
                .and_then(|resolution| {
                    resolution
                        .expressions
                        .values()
                        .find_map(|info| match &info.ty {
                            Type::Procedure(signature)
                                if signature.routine == Some(declaration)
                                    && !signature.depends_on_parameters() =>
                            {
                                Some(signature.clone())
                            }
                            _ => None,
                        })
                });
            match instance {
                Some(signature) => semantics.render_signature(&signature),
                None => text,
            }
        }
        DeclarationKind::Type(_) => whole_record(semantics, declaration).unwrap_or(text),
        _ => match instance_type(semantics, declaration, named, cursor)? {
            Some(ty) => format!("{text} // {ty}"),
            None => text,
        },
    })
}

/// What `T` stands for at this place in the type of a member.
fn instance_type(
    semantics: &Semantics,
    declaration: DeclarationRef,
    named: &Named,
    cursor: &Cursor,
) -> FeatureResult<Option<String>> {
    if !semantics.declared_type(declaration).depends_on_parameters() {
        return Ok(None);
    }
    let ty = type_at(cursor, named)?;
    Ok((!ty.is_unknown() && !ty.depends_on_parameters()).then(|| semantics.render_type(&ty)))
}

/// ` read FName write SetName default 0; default`
fn accessors(semantics: &Semantics, property: DeclarationRef) -> String {
    let source = semantics.property_with_accessors(property);
    let get = |declaration: DeclarationRef| -> Option<&PropertyDeclaration> {
        match &semantics.declaration(declaration)?.kind {
            DeclarationKind::Property(property) => Some(&**property),
            _ => None,
        }
    };
    let (Some(own), Some(found)) = (get(property), get(source)) else {
        return String::new();
    };
    let tree = semantics.tree_of(source);
    let mut text = String::new();
    let own_tree = semantics.tree_of(property);
    for (word, tree, expression) in [
        ("index", tree, found.index),
        ("read", tree, found.read),
        ("write", tree, found.write),
        ("stored", own_tree, own.stored),
        ("default", own_tree, own.default),
    ] {
        if let Some(expression) = expression.and_then(|id| tree.expressions.get(id)) {
            text.push_str(&format!(" {word} {}", source_text(tree, expression.span)));
        }
    }
    if own.no_default {
        text.push_str(" nodefault");
    }
    if found.is_default_array {
        text.push_str("; default");
    }
    text
}

/// The fields say what a record is for.
fn whole_record(semantics: &Semantics, declaration: DeclarationRef) -> Option<String> {
    let DeclarationKind::Type(ty) = &semantics.declaration(declaration)?.kind else {
        return None;
    };
    let tree = semantics.tree_of(declaration);
    let node = tree.types.get(ty.definition?)?;
    let TypeKind::Structure(structure) = &node.kind else {
        return None;
    };
    let has_only_fields = structure.members.iter().all(|member| {
        tree.declarations.get(*member).is_some_and(|member| {
            matches!(&member.kind, DeclarationKind::Variable(variable)
                if variable.kind == VariableKind::Field)
        })
    });
    if structure.kind != StructureKind::Record || !has_only_fields || structure.members.is_empty() {
        return None;
    }
    let first = tree.token(node.span.start)?;
    let last = tree.token(TokenIndex(node.span.end.0.checked_sub(1)?))?;
    let text = tree.files.get(first.file.0 as usize)?.text.clone();
    let line_start = text
        .get(..first.start as usize)?
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let line = text.get(line_start..)?;
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    if first.file != last.file {
        return None;
    }
    let lines: Vec<&str> = text
        .get(first.start as usize..last.end as usize)?
        .lines()
        .enumerate()
        .map(|(index, line)| {
            let blanks = line.len() - line.trim_start_matches([' ', '\t']).len();
            match index {
                0 => line,
                _ => line.get(indent.min(blanks)..).unwrap_or_default(),
            }
        })
        .map(str::trim_end)
        .collect();
    (lines.len() <= MAX_RECORD_LINES).then(|| {
        format!(
            "type {} = {}",
            semantics.qualified_name(declaration),
            lines.join("\n")
        )
    })
}

/// The definition of the type of a variable, parameter or property, unless everybody knows it.
fn definition_of_value_type(
    cursor: &Cursor,
    declaration: DeclarationRef,
    ty: &Type,
) -> Option<String> {
    let semantics = &cursor.semantics;
    let is_value = matches!(
        semantics.declaration(declaration)?.kind,
        DeclarationKind::Variable(_)
            | DeclarationKind::Parameter(_)
            | DeclarationKind::Property(_)
            | DeclarationKind::Constant(_)
    );
    if !is_value {
        return None;
    }
    let declaration = match ty {
        Type::Declared(declaration, _) => *declaration,
        _ => declaration_of_type(semantics, ty)?,
    };
    let is_well_known = cursor
        .workspace
        .implicit_units(cursor.unit())
        .contains(&declaration.unit);
    let is_type = matches!(
        semantics.declaration(declaration)?.kind,
        DeclarationKind::Type(_)
    );
    (is_type && !is_well_known).then(|| semantics.render_declaration(declaration))
}

/// `Protected method of TControl in unit Controls`
fn description(semantics: &Semantics, declaration: DeclarationRef) -> String {
    let Some(found) = semantics.declaration(declaration) else {
        return String::new();
    };
    let owner = semantics.owner_of_routine(declaration).or_else(|| {
        semantics.parent(declaration).filter(|parent| {
            semantics
                .structure_kind(&semantics.type_of_declaration(*parent))
                .is_some()
        })
    });
    let class_member = |is_class_member: bool, name: &str| {
        if is_class_member {
            format!("class {name}")
        } else {
            name.to_owned()
        }
    };
    let is_member = owner.is_some();
    let kind = match &found.kind {
        DeclarationKind::Type(_) => type_kind(semantics, declaration).to_owned(),
        DeclarationKind::TypeParameter(_) => "type parameter".to_owned(),
        DeclarationKind::Constant(constant) if constant.is_resource_string => {
            "resource string".to_owned()
        }
        DeclarationKind::Constant(_) => "constant".to_owned(),
        DeclarationKind::Variable(variable) => match variable.kind {
            VariableKind::Field => "field".to_owned(),
            VariableKind::ClassVariable => "class variable".to_owned(),
            VariableKind::ThreadVariable => "thread variable".to_owned(),
            VariableKind::InlineConstant => "local constant".to_owned(),
            _ if semantics.parent(declaration).is_some() => "local variable".to_owned(),
            VariableKind::Inline | VariableKind::ExceptionVariable => "local variable".to_owned(),
            VariableKind::Variable => "variable".to_owned(),
        },
        DeclarationKind::Parameter(_) => "parameter".to_owned(),
        DeclarationKind::EnumerationValue { .. } => "value".to_owned(),
        DeclarationKind::Procedure(routine) => class_member(
            routine.is_class_member,
            match routine.kind {
                ProcedureKind::Constructor => "constructor",
                ProcedureKind::Destructor => "destructor",
                ProcedureKind::Operator => "operator",
                _ if is_member => "method",
                ProcedureKind::Procedure => "procedure",
                ProcedureKind::Function => "function",
            },
        ),
        DeclarationKind::Property(property) => {
            let ty = semantics.resolve_alias(&semantics.declared_type(declaration));
            let is_event = matches!(ty, Type::Procedure(_));
            class_member(
                property.is_class_member,
                if is_event { "event" } else { "property" },
            )
        }
        DeclarationKind::Label => "label".to_owned(),
    };
    let visibility = match found.visibility {
        _ if !is_member => "",
        Visibility::StrictPrivate => "strict private ",
        Visibility::Private => "private ",
        Visibility::StrictProtected => "strict protected ",
        Visibility::Protected => "protected ",
        Visibility::Public => "public ",
        Visibility::Published => "published ",
        Visibility::Automated => "automated ",
        Visibility::Required => "required ",
        Visibility::Optional => "optional ",
    };
    let around = owner.or_else(|| semantics.parent(declaration));
    let around = match around {
        Some(owner) => format!(" of `{}`", semantics.qualified_name(owner)),
        None => String::new(),
    };
    let unit = semantics.workspace().unit_name(declaration.unit);
    let overloads = match overloads(semantics, declaration) {
        0 => String::new(),
        1 => " (+1 overload)".to_owned(),
        count => format!(" (+{count} overloads)"),
    };
    let text = format!("{visibility}{kind}{around} in unit `{unit}`{overloads}");
    let mut characters = text.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().chain(characters).collect(),
        None => text,
    }
}

pub(super) fn type_kind(semantics: &Semantics, declaration: DeclarationRef) -> &'static str {
    let ty = semantics.type_of_declaration(declaration);
    match semantics.structure_kind(&ty) {
        Some(StructureKind::Class | StructureKind::ObjectiveCClass | StructureKind::CppClass) => {
            "class"
        }
        Some(StructureKind::Object) => "object",
        Some(StructureKind::Record) => "record",
        Some(StructureKind::Interface | StructureKind::ObjectiveCProtocol) => "interface",
        Some(StructureKind::DispInterface) => "dispinterface",
        Some(StructureKind::ClassHelper | StructureKind::ObjectiveCCategory) => "class helper",
        Some(StructureKind::RecordHelper) => "record helper",
        Some(StructureKind::TypeHelper) => "type helper",
        None if semantics.is_enumeration(&ty) => "enumeration",
        None => "type",
    }
}

/// How many other routines with the same name there are beside this one.
fn overloads(semantics: &Semantics, declaration: DeclarationRef) -> usize {
    let Some(found) = semantics
        .routine(declaration)
        .and_then(|_| semantics.declaration(declaration))
    else {
        return 0;
    };
    let tree = semantics.tree_of(declaration);
    tree.declarations
        .iter()
        .filter(|(id, other)| {
            let other_declaration = DeclarationRef::new(declaration.unit, *id);
            other.name == found.name
                && other.parent == found.parent
                && *id != declaration.id
                && matches!(&other.kind, DeclarationKind::Procedure(routine)
                    if routine.qualifier.is_empty())
                && semantics.main_declaration(other_declaration) == other_declaration
        })
        .count()
}

/// `deprecated 'use Foo'`, `platform`, ...
fn hints(semantics: &Semantics, declaration: DeclarationRef) -> Vec<String> {
    let Some(found) = semantics.declaration(declaration) else {
        return Vec::new();
    };
    let tree = semantics.tree_of(declaration);
    let render = |hint: &ProcedureDirective| {
        let name = match hint.name.as_str() {
            "deprecated" => "Deprecated",
            "experimental" => "Experimental",
            "platform" => "Specific to a platform",
            "unimplemented" => "Not implemented",
            "library" => "Specific to a library",
            _ => return None,
        };
        let message = hint
            .arguments
            .first()
            .and_then(|argument| tree.expressions.get(*argument))
            .map(|argument| source_text(tree, argument.span))
            .map(|text| text.trim_matches('\'').replace("''", "'"))
            .filter(|text| !text.is_empty());
        Some(match message {
            Some(message) => format!("**{name}:** {}", markdown(&message)),
            None => format!("**{name}**"),
        })
    };
    found.hints.iter().filter_map(render).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::test_support::Fixture;

    #[track_caller]
    fn text(fixture: &Fixture, marker: &str) -> String {
        let hover = hover(fixture.workspace(), &fixture.position(marker)).unwrap();
        match hover.map(|hover| hover.contents) {
            Some(HoverContents::Markup(content)) => content.value,
            Some(_) => panic!("the hover is no markup"),
            None => String::new(),
        }
    }

    #[track_caller]
    fn check(fixture: &Fixture, marker: &str, code: &str, rest: &str) {
        let text = text(fixture, marker);
        let expected = format!("```pascal\n{code}\n```\n\n{rest}");
        assert_eq!(text.trim_end(), expected.trim_end(), "at {marker}");
    }

    #[test]
    fn values() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "unit A;\n{$mode objfpc}{$H+}\ninterface\nconst\n\
             \x20 «KB»KB = 1024;\n\
             \x20 «Size»Size = 4 * KB + $10;\n\
             \x20 «Text»Text = 'it''s' + #13#10 + 'x';\n\
             \x20 «Mask»Mask = not (1 shl 3 or 2);\n\
             \x20 «Half»Half = 1 / 2;\n\
             \x20 «Last»Last = High(Byte) - Ord('a');\n\
             \x20 «Typed»Typed: Double = 2;\n\
             \x20 «Loop»Loop = Loop + 1;\n\
             \x20 «Wrapped»Wrapped = Byte(300);\n\
             type\n\
             \x20 TColor = (cRed, «cGreen»cGreen = 5, «cBlue»cBlue);\n\
             \x20 «TPoint»TPoint = record\n\
             \x20   X, Y: Integer; // both\n\
             \x20 end;\n\
             const\n\
             \x20 «Color»Color = cBlue;\n\
             \x20 «Ordinal»Ordinal = Ord(cBlue) * 2;\n\
             resourcestring\n\
             \x20 «Message»Message = 'Hello';\n\
             implementation\nend.\n",
        )]);
        let constant = "Constant in unit `A`";
        check(&fixture, "KB", "const KB = 1024 // Integer", constant);
        check(
            &fixture,
            "Size",
            "const Size = 4 * KB + $10 // Integer = 4112",
            constant,
        );
        check(
            &fixture,
            "Mask",
            "const Mask = not (1 shl 3 or 2) // Integer = -11",
            constant,
        );
        let texts = [
            ("Text", "'it''s'#13#10'x'"),
            ("Half", "0.5"),
            ("Last", "158"),
            ("Typed", "2.0"),
            ("Wrapped", "44"),
            ("Ordinal", "12"),
        ];
        for (marker, value) in texts {
            let text = text(&fixture, marker);
            let shown = text.lines().nth(1).unwrap_or_default();
            let is_shown =
                shown.ends_with(&format!("= {value}")) || shown.ends_with(&format!("// {value}"));
            assert!(is_shown, "{marker}: {text}");
        }
        assert!(text(&fixture, "Loop").contains("const Loop = Loop + 1"));
        check(
            &fixture,
            "cBlue",
            "const cBlue: TColor // 6",
            "Value of `TColor` in unit `A`",
        );
        check(
            &fixture,
            "TPoint",
            "type TPoint = record\n  X, Y: Integer; // both\nend",
            "Record in unit `A`",
        );
        check(
            &fixture,
            "Message",
            "resourcestring Message = 'Hello'",
            "Resource string in unit `A`",
        );
    }

    #[test]
    fn members_and_documentation() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "unit A;\n{$mode objfpc}{$H+}\ninterface\ntype\n\
             \x20 TNotify = procedure(Sender: TObject) of object;\n\
             \x20 { Base of all.\n\n    @bold(Important) }\n\
             \x20 «TBase»TBase = class\n\
             \x20 private\n\
             \x20   FName: string;\n\
             \x20   FChange: TNotify;\n\
             \x20 protected\n\
             \x20   /// <summary>Opens it</summary>\n\
             \x20   /// <param name=\"A\">What</param>\n\
             \x20   function Open(A: Integer; const B: string = ''): Boolean; overload; virtual;\n\
             \x20   function Open: Boolean; overload;\n\
             \x20   procedure Old; deprecated 'use the other one';\n\
             \x20   property Name: string read FName write FName;\n\
             \x20 published\n\
             \x20   property OnChange: TNotify read FChange write FChange;\n\
             \x20 end;\n\
             \x20 TDerived = class(TBase)\n\
             \x20   property Name;\n\
             \x20   function Open(A: Integer; const B: string = ''): Boolean; override;\n\
             \x20 end;\n\
             implementation\n\
             function TDerived.Open(A: Integer; const B: string): Boolean;\n\
             var «local»Local: TDerived;\n\
             begin\n\
             \x20 «Result»Result := inherited «inherited»Open(«A»A, B);\n\
             \x20 «Self»Self.«redeclared»Name := '';\n\
             \x20 Local.«method»Open(1);\n\
             \x20 «deprecated»Old;\n\
             \x20 «event»OnChange := nil;\n\
             end;\n\
             end.\n",
        )]);
        check(
            &fixture,
            "TBase",
            "type TBase = class",
            "Class in unit `A`\n\nBase of all.\n\n**Important**",
        );
        check(
            &fixture,
            "inherited",
            "function TBase.Open(A: Integer; const B: string = ''): Boolean; overload; virtual",
            "Protected method of `TBase` in unit `A` (+1 overload)\n\nOpens it\n\n\
             **Parameters**\n\n- `A`: What",
        );
        // The overridden method has the documentation.
        check(
            &fixture,
            "method",
            "function TDerived.Open(A: Integer; const B: string = ''): Boolean; override",
            "Published method of `TDerived` in unit `A`\n\nOpens it\n\n\
             **Parameters**\n\n- `A`: What",
        );
        check(
            &fixture,
            "redeclared",
            "property TDerived.Name: string read FName write FName",
            "Published property of `TDerived` in unit `A`",
        );
        check(
            &fixture,
            "event",
            "property TBase.OnChange: TNotify read FChange write FChange\n\
             type TNotify = procedure(Sender: TObject) of object",
            "Published event of `TBase` in unit `A`",
        );
        check(
            &fixture,
            "local",
            "var Local: TDerived\ntype TDerived = class(TBase)",
            "Local variable of `TDerived.Open` in unit `A`",
        );
        check(
            &fixture,
            "A",
            "A: Integer",
            "Parameter of `TDerived.Open` in unit `A`",
        );
        check(
            &fixture,
            "Result",
            "var Result: Boolean",
            "Result of `TDerived.Open`",
        );
        check(
            &fixture,
            "Self",
            "var Self: TDerived\ntype TDerived = class(TBase)",
            "Class in unit `A`",
        );
        let text = text(&fixture, "deprecated");
        assert!(text.contains("**Deprecated:** use the other one"), "{text}");
    }

    #[test]
    fn generics_and_inferred_types() {
        let fixture = Fixture::new(&[(
            "a.dpr",
            "program A;\ntype\n\
             \x20 TBox<T> = class\n\
             \x20   Value: T;\n\
             \x20   function Get(const Default: T): T;\n\
             \x20 end;\n\
             function TBox<T>.Get(const Default: T): T;\nbegin\nend;\n\
             var Box: TBox<string>;\n\
             begin\n\
             \x20 var «Inferred»Inferred := Box.«Get»Get('');\n\
             \x20 Box.«Value»Value := Inferred;\n\
             \x20 «builtin»Inc(X);\n\
             \x20 «keyword»for var I := 0 to 1 do ;\n\
             end.\n",
        )]);
        assert!(text(&fixture, "Inferred").contains("var Inferred: string"));
        assert!(
            text(&fixture, "Get").contains("function TBox.Get(const Default: string): string"),
            "{}",
            text(&fixture, "Get")
        );
        assert!(text(&fixture, "Value").contains("var TBox.Value: T // string"));
        assert!(text(&fixture, "builtin").contains("procedure Inc(var X: Ordinal"));
        assert_eq!(text(&fixture, "keyword"), "");
    }

    #[test]
    fn units_without_their_license() {
        let fixture = Fixture::new(&[
            (
                "a.pas",
                "unit A;\ninterface\nuses «B»B;\nimplementation\nend.\n",
            ),
            (
                "b.pas",
                "{ Reads things.\n\n  Copyright (c) by somebody\n\n  See the LICENSE. }\n\
                 unit B;\ninterface\nimplementation\nend.\n",
            ),
        ]);
        let text = text(&fixture, "B");
        assert!(text.starts_with("```pascal\nunit B\n```\n\n`"), "{text}");
        assert!(text.ends_with("b.pas`\n\nReads things."), "{text}");
    }

    #[test]
    fn helper_for_a_nested_type_does_not_cycle() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "unit A;\n{$mode objfpc}{$H+}\ninterface\n\
             type\n\
             \x20 TConnection = class\n\
             \x20   type TState = (stIdle, stBusy);\n\
             \x20 end;\n\
             \x20 TStateHelper = type helper for TConnection.TState\n\
             \x20   function Name: string;\n\
             \x20 end;\n\
             var State: TConnection.TState;\n\
             implementation\n\
             function TStateHelper.Name: string;\n\
             begin\n\
             \x20 Result := '';\n\
             end;\n\
             begin\n\
             \x20 State.«Name»Name;\n\
             end.\n",
        )]);
        let text = text(&fixture, "Name");
        assert!(text.contains("TStateHelper.Name"), "{text}");
    }

    #[test]
    fn result_of_a_generic_method_body() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "unit A;\n{$mode objfpc}{$H+}\ninterface\n\
             type\n\
             \x20 TOuter = class\n\
             \x20   type TInner = record Count: Integer; end;\n\
             \x20   function Get: TInner;\n\
             \x20 end;\n\
             implementation\n\
             function TOuter.Get: TInner;\n\
             begin\n\
             \x20 Get.«Count»Count := 1;\n\
             end;\n\
             end.\n",
        )]);
        let text = text(&fixture, "Count");
        assert!(text.contains("Count: Integer"), "{text}");
    }

    #[test]
    fn implementation_keeps_the_units_own_interface_names() {
        let fixture = Fixture::new(&[
            (
                "b.pas",
                "unit B;\ninterface\nconst Value = 2;\nimplementation\nend.\n",
            ),
            (
                "a.pas",
                "unit A;\ninterface\nconst Value = 1;\n\
                 implementation\nuses B;\n\
                 var Shown: Integer;\n\
                 begin\n\
                 \x20 Shown := «Value»Value;\n\
                 end.\n",
            ),
        ]);
        let text = text(&fixture, "Value");
        assert!(text.contains("const Value = 1"), "{text}");
    }

    #[test]
    fn a_dotted_unit_does_not_hide_the_prefix_unit() {
        let fixture = Fixture::new(&[
            (
                "system.pas",
                "unit System;\ninterface\nprocedure Delete;\nimplementation\nprocedure Delete;\nbegin\nend;\nend.\n",
            ),
            (
                "system.sysutils.pas",
                "unit System.SysUtils;\ninterface\nimplementation\nend.\n",
            ),
            (
                "p.pas",
                "program P;\nuses System.SysUtils;\nbegin\n  System.«Delete»Delete;\nend.\n",
            ),
        ]);
        let text = text(&fixture, "Delete");
        assert!(
            text.contains("procedure Delete") || text.contains("procedure System.Delete"),
            "{text}"
        );
    }

    #[test]
    fn nested_enum_values_of_a_class() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "unit A;\n{$mode delphi}\ninterface\n\
             type\n\
             \x20 TBox = class\n\
             \x20 public\n\
             \x20   type TKind = (Idle, Busy);\n\
             \x20   Kind: TKind;\n\
             \x20   procedure SetIdle;\n\
             \x20 end;\n\
             implementation\n\
             procedure TBox.SetIdle;\n\
             begin\n\
             \x20 Kind := «Idle»Idle;\n\
             end;\n\
             end.\n",
        )]);
        let text = text(&fixture, "Idle");
        assert!(text.contains("Idle"), "{text}");
    }

    #[test]
    fn with_inside_begin_prefers_the_field() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "unit A;\n{$mode objfpc}{$H+}\ninterface\n\
             type TRec = record Count: Integer; end;\n\
             function Count(R: TRec): Integer;\n\
             implementation\n\
             function Count(R: TRec): Integer;\n\
             begin\n\
             \x20 with R do begin\n\
             \x20   «Count»Count := 1;\n\
             \x20 end;\n\
             end;\n\
             end.\n",
        )]);
        let text = text(&fixture, "Count");
        assert!(text.contains("Count: Integer"), "{text}");
    }

    #[test]
    fn generic_array_create_and_procedural_field() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "unit A;\n{$mode delphi}\ninterface\n\
             type\n\
             \x20 TPoint = record X: Integer; end;\n\
             \x20 TGet = function: TPoint;\n\
             \x20 TArray<T> = array of T;\n\
             var\n\
             \x20 Items: TArray<Integer>;\n\
             \x20 Get: TGet;\n\
             implementation\n\
             begin\n\
             \x20 var «Made»Made := TArray<Integer>.Create(1, 2);\n\
             \x20 Get.«X»X := 1;\n\
             end.\n",
        )]);
        let made = text(&fixture, "Made");
        let field = text(&fixture, "X");
        assert!(
            made.contains("TArray") || made.contains("array of Integer"),
            "{made}"
        );
        assert!(field.contains("X: Integer"), "X: {field}");
    }

    #[test]
    fn generic_ancestor_can_name_the_class_being_declared() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "unit A;\n{$mode delphi}\ninterface\n\
             type\n\
             \x20 TSing<T> = class\n\
             \x20   Value: T;\n\
             \x20 end;\n\
             \x20 TConf = class(TSing<«Inner»TConf>)\n\
             \x20 end;\n\
             var Conf: TConf;\n\
             implementation\n\
             begin\n\
             \x20 Conf.«Value»Value := nil;\n\
             end.\n",
        )]);
        let value = text(&fixture, "Value");
        let inner = text(&fixture, "Inner");
        assert!(value.contains("TConf"), "{value}");
        assert!(inner.contains("TConf"), "{inner}");
    }

    #[test]
    fn method_body_of_a_class_alias() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "unit A;\n{$mode objfpc}{$H+}\ninterface\n\
             type\n\
             \x20 THandler = class\n\
             \x20   procedure Run;\n\
             \x20 end;\n\
             \x20 TReader = THandler;\n\
             implementation\n\
             procedure TReader.Run;\n\
             begin\n\
             \x20 «Self»Self;\n\
             end;\n\
             end.\n",
        )]);
        let text = text(&fixture, "Self");
        assert!(
            text.contains("THandler") || text.contains("TReader"),
            "{text}"
        );
    }

    #[test]
    fn shift_that_does_not_fit_integer_is_int64() {
        let fixture = Fixture::new(&[(
            "a.pas",
            "program A;\n{$mode objfpc}\nconst\n  «A»A = 1 shl 40;\nbegin\nend.\n",
        )]);
        let text = text(&fixture, "A");
        assert!(
            text.contains("Int64") && !text.contains("Integer"),
            "hover annotated the wrong type: {text}"
        );
        assert!(text.contains("1099511627776"), "{text}");
    }

    #[test]
    fn hover_on_a_form_handler() {
        let fixture = Fixture::new(&[
            (
                "Form.pas",
                "\
unit Form;
interface
type
  TForm1 = class
    procedure Button1Click(Sender: TObject);
  end;
implementation
procedure TForm1.Button1Click(Sender: TObject);
begin
end;
end.
",
            ),
            (
                "Form.lfm",
                "object Form1: TForm1\n  object Button1: TButton\n    OnClick = «handler»Button1Click\n  end\nend\n",
            ),
        ]);
        let text = text(&fixture, "handler");
        assert!(
            text.contains("Button1Click"),
            "hover on the form handler was empty: {text}"
        );
    }

    #[test]
    fn hover_on_an_xfm_handler() {
        let fixture = Fixture::new(&[
            (
                "Form.pas",
                "\
unit Form;
interface
type
  TForm1 = class
    procedure Button1Click(Sender: TObject);
  end;
implementation
procedure TForm1.Button1Click(Sender: TObject);
begin
end;
end.
",
            ),
            (
                "Form.xfm",
                "object Form1: TForm1\n  object Button1: TButton\n    OnClick = «handler»Button1Click\n  end\nend\n",
            ),
        ]);
        let text = text(&fixture, "handler");
        assert!(
            text.contains("Button1Click"),
            "hover on the xfm handler was empty: {text}"
        );
    }
}
