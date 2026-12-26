//! Turning chosen candidates into LSP `CompletionItem`s and resolving lazy details
//! (documentation and auto-import `uses` edits).

use std::path::PathBuf;

use lsp_types::{
    CompletionItem, CompletionItemKind, CompletionItemLabelDetails, CompletionItemTag,
    CompletionTextEdit, Documentation, InsertTextFormat, MarkupContent, MarkupKind, TextEdit, Uri,
};
use serde::{Deserialize, Serialize};

use super::{
    Completer,
    candidates::{Candidate, Source},
    context::ContextKind,
    needs_escape,
};
use crate::{
    features::{
        FeatureResult, FileView,
        documentation::markdown,
        source_edit::EditBuilder,
        uses::{self, UsesSection},
    },
    semantics::{BuiltinKind, DeclarationRef, Environment, Semantics, Type},
    syntax::{
        Name,
        ast::{DeclarationId, DeclarationKind, ProcedureKind, StructureKind, VariableKind},
        token::{TokenIndex, TokenKind},
    },
    workspace::{UnitKey, UnitSymbolKind, Workspace},
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ResolveData {
    Declaration {
        unit_path: PathBuf,
        declaration_index: u32,
    },
    Import {
        document_uri: Uri,
        token: u32,
        unit_name: String,
        unit_path: PathBuf,
        declaration_index: u32,
    },
    Unit {
        path: PathBuf,
    },
    Builtin {
        name: String,
    },
}

impl Completer<'_, '_> {
    pub(super) fn item(&self, candidate: &Candidate) -> CompletionItem {
        let replace_range = self.cursor.view.source.range(
            self.context.word.start as usize,
            self.context.word.end as usize,
        );

        match &candidate.source {
            Source::Ready(ready) => {
                let mut item = (**ready).clone();
                if item.text_edit.is_none() {
                    let new_text = candidate
                        .insertion
                        .clone()
                        .unwrap_or_else(|| item.label.clone());
                    item.text_edit = Some(CompletionTextEdit::Edit(TextEdit {
                        range: replace_range,
                        new_text,
                    }));
                }
                item
            }
            Source::Declaration(declaration, environment) => {
                self.declaration_item(candidate, *declaration, environment, replace_range)
            }
            Source::Unit(unit) => {
                let label = candidate
                    .label
                    .clone()
                    .unwrap_or_else(|| candidate.name.to_string());
                let new_text = candidate.insertion.clone().unwrap_or_else(|| label.clone());
                let path = unit.map(|unit| self.cursor.workspace.unit_path(unit).to_path_buf());
                CompletionItem {
                    label,
                    kind: Some(CompletionItemKind::MODULE),
                    detail: Some("unit".to_owned()),
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                        range: replace_range,
                        new_text,
                    })),
                    data: path
                        .and_then(|path| serde_json::to_value(ResolveData::Unit { path }).ok()),
                    ..CompletionItem::default()
                }
            }
            Source::Builtin(builtin) => {
                let label = builtin.name.to_owned();
                let kind = match &builtin.kind {
                    BuiltinKind::Type(_) | BuiltinKind::PointerType(_) => {
                        CompletionItemKind::STRUCT
                    }
                    BuiltinKind::Constant { .. } => CompletionItemKind::CONSTANT,
                    BuiltinKind::Routine { .. } => CompletionItemKind::FUNCTION,
                };
                let (new_text, format) = if let Some(insertion) = &candidate.insertion {
                    (insertion.clone(), InsertTextFormat::PLAIN_TEXT)
                } else if builtin.is_routine()
                    && self.should_add_call_parens(builtin_has_parameters(builtin))
                {
                    (format!("{label}($0)"), InsertTextFormat::SNIPPET)
                } else {
                    (label.clone(), InsertTextFormat::PLAIN_TEXT)
                };
                CompletionItem {
                    label: label.clone(),
                    kind: Some(kind),
                    detail: Some(builtin.render()),
                    insert_text_format: Some(format),
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                        range: replace_range,
                        new_text,
                    })),
                    data: serde_json::to_value(ResolveData::Builtin { name: label }).ok(),
                    ..CompletionItem::default()
                }
            }
            Source::Result(routine) => {
                let detail = self
                    .semantics
                    .signature(*routine)
                    .result
                    .as_ref()
                    .map(|result| self.semantics.render_type(result));
                CompletionItem {
                    label: "Result".to_owned(),
                    kind: Some(CompletionItemKind::VARIABLE),
                    detail,
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                        range: replace_range,
                        new_text: "Result".to_owned(),
                    })),
                    ..CompletionItem::default()
                }
            }
            Source::SelfInstance => {
                let detail = self
                    .scope()
                    .and_then(|scope| scope.instance_type())
                    .map(|ty| self.semantics.render_type(ty));
                CompletionItem {
                    label: "Self".to_owned(),
                    kind: Some(CompletionItemKind::VARIABLE),
                    detail,
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                        range: replace_range,
                        new_text: "Self".to_owned(),
                    })),
                    ..CompletionItem::default()
                }
            }
            Source::Keyword => {
                let label = candidate
                    .label
                    .clone()
                    .unwrap_or_else(|| candidate.name.to_string());
                let new_text = candidate.insertion.clone().unwrap_or_else(|| label.clone());
                CompletionItem {
                    label,
                    kind: Some(CompletionItemKind::KEYWORD),
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                        range: replace_range,
                        new_text,
                    })),
                    ..CompletionItem::default()
                }
            }
            Source::Import(visible) => {
                let label = visible.symbol.spelling.to_string();
                let new_text = candidate.insertion.clone().unwrap_or_else(|| {
                    if needs_escape(visible.symbol.name) {
                        format!("&{label}")
                    } else {
                        label.clone()
                    }
                });
                let kind = match visible.symbol.kind {
                    UnitSymbolKind::Type => CompletionItemKind::CLASS,
                    UnitSymbolKind::Constant => CompletionItemKind::CONSTANT,
                    UnitSymbolKind::Variable => CompletionItemKind::VARIABLE,
                    UnitSymbolKind::Procedure => CompletionItemKind::FUNCTION,
                    UnitSymbolKind::Method => CompletionItemKind::METHOD,
                    UnitSymbolKind::Property => CompletionItemKind::PROPERTY,
                    UnitSymbolKind::EnumerationValue => CompletionItemKind::ENUM_MEMBER,
                };
                let document_uri = crate::features::uri_of_path(&self.cursor.view.path);
                let data = document_uri.and_then(|document_uri| {
                    serde_json::to_value(ResolveData::Import {
                        document_uri,
                        token: self.context.next.0,
                        unit_name: visible.unit_name.to_string(),
                        unit_path: visible.unit_path.to_path_buf(),
                        declaration_index: visible.symbol.declaration.0,
                    })
                    .ok()
                });
                CompletionItem {
                    label,
                    kind: Some(kind),
                    detail: Some(format!("uses {}", visible.unit_name)),
                    label_details: Some(CompletionItemLabelDetails {
                        detail: None,
                        description: Some(visible.unit_name.to_string()),
                    }),
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                        range: replace_range,
                        new_text,
                    })),
                    data,
                    ..CompletionItem::default()
                }
            }
        }
    }

    fn declaration_item(
        &self,
        candidate: &Candidate,
        declaration: DeclarationRef,
        environment: &Environment,
        replace_range: lsp_types::Range,
    ) -> CompletionItem {
        let spelling = candidate
            .label
            .clone()
            .unwrap_or_else(|| self.semantics.spelled_name(declaration));
        let found = self.semantics.declaration(declaration);
        let kind = found
            .map(|found| declaration_item_kind(self.semantics, declaration, &found.kind))
            .unwrap_or(CompletionItemKind::TEXT);
        let is_deprecated =
            found.is_some_and(|found| found.hints.iter().any(|hint| hint.name == "deprecated"));

        let (detail, label_detail) =
            self.declaration_details(declaration, environment, candidate.overloads);
        let unit_description = (declaration.unit != self.cursor.unit()).then(|| {
            self.cursor
                .workspace
                .unit_name(declaration.unit)
                .to_string()
        });

        let (new_text, format) = if let Some(insertion) = &candidate.insertion {
            (insertion.clone(), InsertTextFormat::PLAIN_TEXT)
        } else {
            self.declaration_insertion(&spelling, declaration, environment)
        };

        let unit_path = self
            .cursor
            .workspace
            .unit_path(declaration.unit)
            .to_path_buf();
        CompletionItem {
            label: spelling,
            kind: Some(kind),
            tags: is_deprecated.then(|| vec![CompletionItemTag::DEPRECATED]),
            detail,
            label_details: (label_detail.is_some() || unit_description.is_some()).then_some(
                CompletionItemLabelDetails {
                    detail: label_detail,
                    description: unit_description,
                },
            ),
            insert_text_format: Some(format),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit {
                range: replace_range,
                new_text,
            })),
            data: serde_json::to_value(ResolveData::Declaration {
                unit_path,
                declaration_index: declaration.id.0,
            })
            .ok(),
            ..CompletionItem::default()
        }
    }

    fn declaration_details(
        &self,
        declaration: DeclarationRef,
        environment: &Environment,
        overloads: usize,
    ) -> (Option<String>, Option<String>) {
        let Some(found) = self.semantics.declaration(declaration) else {
            return (None, None);
        };
        match &found.kind {
            DeclarationKind::Procedure(_) => {
                let signature = self
                    .semantics
                    .signature(declaration)
                    .substitute(environment);
                let mut rendered = self.semantics.render_signature(&signature);
                if overloads > 0 {
                    let suffix = if overloads == 1 {
                        " (+1 overload)".to_owned()
                    } else {
                        format!(" (+{overloads} overloads)")
                    };
                    let detail = format!("{rendered}{suffix}");
                    rendered.push_str(&suffix);
                    (Some(detail), Some(rendered))
                } else {
                    (Some(rendered.clone()), Some(rendered))
                }
            }
            DeclarationKind::Variable(_)
            | DeclarationKind::Parameter(_)
            | DeclarationKind::Constant(_)
            | DeclarationKind::Property(_) => {
                let ty = self
                    .semantics
                    .declared_type(declaration)
                    .substitute(environment);
                if ty.is_unknown() {
                    (None, None)
                } else {
                    let rendered = self.semantics.render_type(&ty);
                    (Some(rendered.clone()), Some(format!(": {rendered}")))
                }
            }
            DeclarationKind::Type(_) => {
                let ty = self.semantics.type_of_declaration(declaration);
                let label = match self.semantics.structure_kind(&ty) {
                    Some(StructureKind::Class) => "class",
                    Some(StructureKind::Interface | StructureKind::DispInterface) => "interface",
                    Some(StructureKind::Record) => "record",
                    Some(StructureKind::Object) => "object",
                    Some(kind) if kind.is_helper() => "helper",
                    _ => "type",
                };
                (Some(label.to_owned()), None)
            }
            DeclarationKind::EnumerationValue { .. } => {
                let ty = self.semantics.declared_type(declaration);
                let rendered = (!ty.is_unknown()).then(|| self.semantics.render_type(&ty));
                (rendered, None)
            }
            DeclarationKind::TypeParameter(_) => (Some("type parameter".to_owned()), None),
            DeclarationKind::Label => (Some("label".to_owned()), None),
        }
    }

    fn declaration_insertion(
        &self,
        spelling: &str,
        declaration: DeclarationRef,
        environment: &Environment,
    ) -> (String, InsertTextFormat) {
        let escaped = if needs_escape(Name::new(spelling)) {
            format!("&{spelling}")
        } else {
            spelling.to_owned()
        };
        let Some(found) = self.semantics.declaration(declaration) else {
            return (escaped, InsertTextFormat::PLAIN_TEXT);
        };
        match &found.kind {
            DeclarationKind::Procedure(_) => {
                let signature = self
                    .semantics
                    .signature(declaration)
                    .substitute(environment);
                let has_params = !signature.parameters.is_empty();
                if self.should_add_call_parens(has_params) {
                    (format!("{escaped}($0)"), InsertTextFormat::SNIPPET)
                } else {
                    (escaped, InsertTextFormat::PLAIN_TEXT)
                }
            }
            DeclarationKind::Property(property)
                if !property.parameters.is_empty()
                    && self.support.snippets
                    && matches!(
                        self.context.kind,
                        ContextKind::Expression
                            | ContextKind::Statement
                            | ContextKind::Member { is_type: false }
                    )
                    && !self.is_followed_by("[") =>
            {
                (format!("{escaped}[$0]"), InsertTextFormat::SNIPPET)
            }
            _ => (escaped, InsertTextFormat::PLAIN_TEXT),
        }
    }

    fn should_add_call_parens(&self, has_params: bool) -> bool {
        if !self.support.snippets || !has_params || self.expects_routine() {
            return false;
        }
        if !matches!(
            self.context.kind,
            ContextKind::Statement
                | ContextKind::Expression
                | ContextKind::Member { is_type: false }
                | ContextKind::Inherited
        ) {
            return false;
        }
        if self.is_followed_by("(") {
            return false;
        }
        self.context
            .previous
            .is_none_or(|previous| self.context.kind_of(previous) != TokenKind::At)
    }
}

fn builtin_has_parameters(builtin: &crate::semantics::Builtin) -> bool {
    match &builtin.kind {
        crate::semantics::BuiltinKind::Routine { signatures, .. } => {
            signatures.iter().any(|signature| {
                signature
                    .split_once('(')
                    .is_some_and(|(_, rest)| !rest.starts_with(')'))
            })
        }
        _ => false,
    }
}

pub(super) fn resolve(
    workspace: &Workspace,
    mut item: CompletionItem,
) -> FeatureResult<CompletionItem> {
    let Some(data) = item.data.clone() else {
        return Ok(item);
    };
    let Ok(resolved) = serde_json::from_value::<ResolveData>(data) else {
        return Ok(item);
    };
    let semantics = Semantics::new(workspace);
    match resolved {
        ResolveData::Declaration {
            unit_path,
            declaration_index,
        } => {
            if let Some((unit, _)) = workspace.unit_for_file(&unit_path).first().copied() {
                let reference = DeclarationRef::new(unit, DeclarationId(declaration_index));
                attach_declaration_docs(&semantics, reference, &mut item);
            }
        }
        ResolveData::Import {
            document_uri,
            token,
            unit_name,
            unit_path,
            declaration_index,
        } => {
            if let Some((unit, _)) = workspace.unit_for_file(&unit_path).first().copied() {
                let reference = DeclarationRef::new(unit, DeclarationId(declaration_index));
                attach_declaration_docs(&semantics, reference, &mut item);
            }
            if let Some(view) = FileView::new(workspace, &document_uri)? {
                let target = uses::section_at(&view.parsed, TokenIndex(token));
                let uses_edits = uses::add_unit(
                    workspace,
                    view.unit,
                    &view.parsed,
                    &unit_name,
                    &unit_path,
                    target,
                );
                let mut builder = EditBuilder::new(&view.source.text);
                for edit in uses_edits {
                    if edit.file == view.file {
                        builder.insert_between(edit.range, edit.before, edit.text, edit.after);
                    }
                }
                let text_edits = builder.text_edits(&view);
                if !text_edits.is_empty() {
                    item.additional_text_edits = Some(text_edits);
                }
            }
        }
        ResolveData::Unit { path } => {
            if let Some((unit, _)) = workspace.unit_for_file(&path).first().copied()
                && let Some(text) = semantics.unit_documentation(unit)
            {
                let rendered = markdown(&text);
                if !rendered.is_empty() {
                    item.documentation = Some(Documentation::MarkupContent(MarkupContent {
                        kind: MarkupKind::Markdown,
                        value: rendered,
                    }));
                }
            }
        }
        ResolveData::Builtin { name } => {
            if let Some(builtin) = crate::semantics::builtin(crate::syntax::Name::new(&name))
                && !builtin.documentation.is_empty()
            {
                item.documentation = Some(Documentation::MarkupContent(MarkupContent {
                    kind: MarkupKind::Markdown,
                    value: builtin.documentation.to_owned(),
                }));
            }
        }
    }
    Ok(item)
}

fn attach_declaration_docs(
    semantics: &Semantics<'_>,
    reference: DeclarationRef,
    item: &mut CompletionItem,
) {
    let mut parts = Vec::new();
    let rendered = semantics.render_declaration(reference);
    if !rendered.is_empty() {
        parts.push(format!("```pascal\n{rendered}\n```"));
    }
    if let Some(doc) = semantics.documentation(reference) {
        let rendered_doc = markdown(&doc);
        if !rendered_doc.is_empty() {
            parts.push(rendered_doc);
        }
    }
    if !parts.is_empty() {
        item.documentation = Some(Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value: parts.join("\n\n"),
        }));
    }
}

fn declaration_item_kind(
    semantics: &Semantics<'_>,
    declaration: DeclarationRef,
    kind: &DeclarationKind,
) -> CompletionItemKind {
    match kind {
        DeclarationKind::Type(_) => {
            let ty = semantics.type_of_declaration(declaration);
            match semantics.structure_kind(&ty) {
                Some(StructureKind::Class | StructureKind::Object) => CompletionItemKind::CLASS,
                Some(StructureKind::Interface | StructureKind::DispInterface) => {
                    CompletionItemKind::INTERFACE
                }
                Some(StructureKind::Record) => CompletionItemKind::STRUCT,
                _ if semantics.is_enumeration(&ty) => CompletionItemKind::ENUM,
                _ => CompletionItemKind::CLASS,
            }
        }
        DeclarationKind::TypeParameter(_) => CompletionItemKind::TYPE_PARAMETER,
        DeclarationKind::Constant(_) => CompletionItemKind::CONSTANT,
        DeclarationKind::Variable(variable) => match variable.kind {
            VariableKind::Field | VariableKind::ClassVariable => CompletionItemKind::FIELD,
            VariableKind::InlineConstant => CompletionItemKind::CONSTANT,
            _ => CompletionItemKind::VARIABLE,
        },
        DeclarationKind::Parameter(_) => CompletionItemKind::VARIABLE,
        DeclarationKind::EnumerationValue { .. } => CompletionItemKind::ENUM_MEMBER,
        DeclarationKind::Procedure(routine) => match routine.kind {
            ProcedureKind::Constructor => CompletionItemKind::CONSTRUCTOR,
            _ if semantics.owner_of_routine(declaration).is_some() => CompletionItemKind::METHOD,
            _ => CompletionItemKind::FUNCTION,
        },
        DeclarationKind::Property(_) => {
            let ty = semantics.declared_type(declaration);
            if matches!(
                semantics.resolve_alias(&ty),
                Type::Procedure(signature) if signature.is_method
            ) {
                CompletionItemKind::EVENT
            } else {
                CompletionItemKind::PROPERTY
            }
        }
        DeclarationKind::Label => CompletionItemKind::KEYWORD,
    }
}

const _: Option<UnitKey> = None;
const _: UsesSection = UsesSection::Main;
