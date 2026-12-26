//! Class completion as with Ctrl+Shift+C in Lazarus: bodies of declared methods, declarations of
//! bodies, fields and accessors of properties, local variables, event handlers.

use lsp_types::{Range, TextDocumentPositionParams, WorkspaceEdit};
use rustc_hash::FxHashSet;
use serde::Serialize;

use super::{
    FeatureResult,
    cursor::Cursor,
    source_edit::{
        CodeStyle, EditBuilder, Gap, behind_line_comment, indented, line_indentation, line_start,
    },
};
use crate::{
    semantics::{DeclarationRef, Type, source_text},
    syntax::{
        Name, ParsedUnit,
        ast::{
            DeclarationId, DeclarationKind, ExpressionId, ExpressionKind, ProcedureDeclaration,
            ProcedureKind, PropertyDeclaration, StatementKind, StructureKind, StructureType,
            TypeId, TypeKind, Visibility,
        },
        token::{FileIndex, Keyword, TokenIndex, TokenKind},
    },
    workspace::Workspace,
};

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CodeCompletion {
    pub edit: WorkspaceEdit,
    /// Where the cursor goes, in the document of the request as it is after the edit.
    pub selection: Option<Range>,
}

/// The command `pascal.completeCode`. `None` when nothing is missing at the position.
pub fn complete_code(
    workspace: &Workspace,
    position: &TextDocumentPositionParams,
) -> FeatureResult<Option<CodeCompletion>> {
    let Some(cursor) = Cursor::new(workspace, position)? else {
        return Ok(None);
    };
    let completer = CodeCompleter::new(&cursor);
    completer.run()
}

struct CodeCompleter<'a, 'w> {
    cursor: &'a Cursor<'w>,
    style: CodeStyle,
}

impl<'a, 'w> CodeCompleter<'a, 'w> {
    fn new(cursor: &'a Cursor<'w>) -> Self {
        let style = CodeStyle::of(cursor.tree(), cursor.view.file);
        Self { cursor, style }
    }

    fn run(&self) -> FeatureResult<Option<CodeCompletion>> {
        let tree = self.cursor.tree();
        let token = self.normalized_token();

        // 1. Inside a class / record / object / interface / helper: complete properties & method bodies.
        if let Some((class_decl, structure_type)) = self.enclosing_structure(token) {
            return self.complete_structure(class_decl, structure_type);
        }

        // 2. On an interface or forward standalone procedure declaration without a body.
        if let Some(routine_id) = self.routine_declaration_at(token) {
            let reference = DeclarationRef::new(self.cursor.unit(), routine_id);
            if self.cursor.semantics.body_of(reference).is_none() && self.can_have_body(routine_id)
            {
                return self.complete_forward_routine(routine_id);
            }
        }

        // 3. Inside a routine body: event handler assignment, local variable inference, or
        //    declaring a method from its implementation body.
        if let Some(body_routine) = self.enclosing_routine_body(token) {
            if let Some(done) = self.try_complete_event_or_local(body_routine, token)? {
                return Ok(Some(done));
            }
            if let Some(done) = self.try_complete_method_from_body(body_routine)? {
                return Ok(Some(done));
            }
        }

        // 4. On an implementation method header `procedure TFoo.Bar` that has no declaration in `TFoo`.
        if let Some(body_routine) = self.routine_header_at(token)
            && let Some(done) = self.try_complete_method_from_body(body_routine)?
        {
            return Ok(Some(done));
        }

        let _ = tree;
        Ok(None)
    }

    fn normalized_token(&self) -> TokenIndex {
        let tree = self.cursor.tree();
        let offset = self.cursor.offset;
        let mut best = TokenIndex(0);
        for (index, token) in tree.tokens.iter().enumerate() {
            if token.file != self.cursor.view.file {
                continue;
            }
            if token.start <= offset {
                best = TokenIndex(index as u32);
                if offset < token.end {
                    break;
                }
            } else {
                break;
            }
        }
        best
    }

    fn enclosing_structure(&self, token: TokenIndex) -> Option<(DeclarationId, TypeId)> {
        let tree = self.cursor.tree();
        let mut best: Option<(DeclarationId, TypeId, u32)> = None;
        for (id, declaration) in tree.declarations.iter() {
            let DeclarationKind::Type(ty) = &declaration.kind else {
                continue;
            };
            let Some(type_id) = ty.definition else {
                continue;
            };
            let Some(node) = tree.types.get(type_id) else {
                continue;
            };
            let TypeKind::Structure(structure) = &node.kind else {
                continue;
            };
            // Skip forward class declarations (`TFoo = class;`).
            if structure.end_token.is_none() {
                continue;
            }
            if declaration.span.contains(token) {
                let width = declaration
                    .span
                    .end
                    .0
                    .saturating_sub(declaration.span.start.0);
                if best.is_none_or(|(_, _, best_width)| width < best_width) {
                    best = Some((id, type_id, width));
                }
            }
        }
        best.map(|(decl, ty, _)| (decl, ty))
    }

    fn routine_declaration_at(&self, token: TokenIndex) -> Option<DeclarationId> {
        let tree = self.cursor.tree();
        let mut best: Option<(DeclarationId, u32)> = None;
        for (id, declaration) in tree.declarations.iter() {
            let DeclarationKind::Procedure(routine) = &declaration.kind else {
                continue;
            };
            if routine.body.is_some() || declaration.parent.is_some() {
                continue;
            }
            if declaration.span.contains(token) {
                let width = declaration
                    .span
                    .end
                    .0
                    .saturating_sub(declaration.span.start.0);
                if best.is_none_or(|(_, best_width)| width < best_width) {
                    best = Some((id, width));
                }
            }
        }
        best.map(|(id, _)| id)
    }

    fn routine_header_at(&self, token: TokenIndex) -> Option<DeclarationId> {
        let tree = self.cursor.tree();
        tree.declarations
            .iter()
            .find(|(_, declaration)| {
                matches!(&declaration.kind, DeclarationKind::Procedure(routine) if !routine.qualifier.is_empty())
                    && declaration.span.contains(token)
            })
            .map(|(id, _)| id)
    }

    fn enclosing_routine_body(&self, token: TokenIndex) -> Option<DeclarationId> {
        let tree = self.cursor.tree();
        let mut best: Option<(DeclarationId, u32)> = None;
        for (id, declaration) in tree.declarations.iter() {
            let DeclarationKind::Procedure(routine) = &declaration.kind else {
                continue;
            };
            if routine.body.is_none() {
                continue;
            }
            if declaration.span.contains(token) {
                let width = declaration
                    .span
                    .end
                    .0
                    .saturating_sub(declaration.span.start.0);
                if best.is_none_or(|(_, best_width)| width < best_width) {
                    best = Some((id, width));
                }
            }
        }
        best.map(|(id, _)| id)
    }

    fn can_have_body(&self, id: DeclarationId) -> bool {
        let Some(DeclarationKind::Procedure(routine)) = self
            .cursor
            .tree()
            .declarations
            .get(id)
            .map(|decl| &decl.kind)
        else {
            return false;
        };
        routine.body.is_none()
            && routine.resolution_target.is_none()
            && !routine.has_directive("abstract")
            && !routine.has_directive("external")
    }

    // -----------------------------------------------------------------------------------------
    // 1. Class / record / interface completion
    // -----------------------------------------------------------------------------------------

    fn complete_structure(
        &self,
        class_id: DeclarationId,
        type_id: TypeId,
    ) -> FeatureResult<Option<CodeCompletion>> {
        let tree = self.cursor.tree();
        let Some(TypeKind::Structure(structure)) = tree.types.get(type_id).map(|node| &node.kind)
        else {
            return Ok(None);
        };
        if structure.kind == StructureKind::DispInterface {
            return Ok(None);
        }
        let is_interface = structure.kind.is_interface();
        let semantics = &self.cursor.semantics;
        let class_ref = DeclarationRef::new(self.cursor.unit(), class_id);
        let class_name = self.implementation_type_name(class_id);

        let mut existing_members: FxHashSet<Name> = FxHashSet::default();
        if let Ok(scope) = semantics
            .position(
                self.cursor.unit(),
                tree.declarations
                    .get(class_id)
                    .map_or(TokenIndex(0), |d| d.name_token),
            )
            .map(|position| position.scope)
        {
            let ty = semantics.type_of_declaration(class_ref);
            if let Ok(members) = semantics.members_of(&ty, &scope) {
                for member in members {
                    existing_members.insert(member.name);
                }
            }
        }
        for &member_id in &structure.members {
            if let Some(member) = tree.declarations.get(member_id) {
                existing_members.insert(member.name);
            }
        }

        let mut builder = EditBuilder::new(&self.cursor.view.source.text);
        let mut new_fields: Vec<String> = Vec::new();
        let mut new_method_decls: Vec<String> = Vec::new();
        let mut new_bodies: Vec<GeneratedBody> = Vec::new();

        // Complete properties.
        for &member_id in &structure.members {
            let Some(member) = tree.declarations.get(member_id) else {
                continue;
            };
            let DeclarationKind::Property(property) = &member.kind else {
                continue;
            };
            let Some(prop_type_id) = property.ty else {
                continue;
            };
            let prop_name = tree.token_text(member.name_token).trim_start_matches('&');
            let prop_type_text = tree
                .types
                .get(prop_type_id)
                .map(|node| source_text(tree, node.span))
                .unwrap_or_else(|| "Variant".to_owned());
            let has_params_or_index = !property.parameters.is_empty() || property.index.is_some();

            let mut read_name = property.read.and_then(|expr| simple_identifier(tree, expr));
            let mut write_name = property
                .write
                .and_then(|expr| simple_identifier(tree, expr));
            let stored_name = property
                .stored
                .and_then(|expr| simple_identifier(tree, expr));

            let has_read = property.read.is_some();
            let has_write = property.write.is_some();
            let mut clause_additions = String::new();

            if !has_read && !has_write {
                let default_read = if has_params_or_index || is_interface {
                    format!("Get{prop_name}")
                } else {
                    format!("F{prop_name}")
                };
                let default_write = format!("Set{prop_name}");
                clause_additions.push_str(&format!(
                    " {} {} {} {}",
                    self.keyword("read"),
                    default_read,
                    self.keyword("write"),
                    default_write
                ));
                read_name = Some(default_read);
                write_name = Some(default_write);
            }

            if !clause_additions.is_empty()
                && let Some(insert_at) =
                    property_clause_insert_offset(tree, member.span, self.cursor.view.file)
            {
                let mut addition = clause_additions.clone();
                let follows_keyword = tree
                    .tokens
                    .iter()
                    .find(|token| token.file == self.cursor.view.file && token.start == insert_at)
                    .is_some_and(|token| {
                        matches!(
                            token.name.as_str(),
                            "stored" | "default" | "nodefault" | "implements"
                        )
                    });
                if follows_keyword {
                    addition.push(' ');
                }
                if self
                    .cursor
                    .view
                    .source
                    .text
                    .get(..insert_at as usize)
                    .is_some_and(|before| before.ends_with(char::is_whitespace))
                {
                    addition = addition.trim_start().to_owned();
                }
                builder.replace(insert_at..insert_at, addition);
            }

            let params_text = self.property_parameters_text(property);
            let mut read_is_field: Option<String> = None;

            if let Some(ref getter) = read_name {
                let getter_is_method = is_interface
                    || has_params_or_index
                    || getter.to_ascii_lowercase().starts_with("get");
                let key = Name::new(getter);
                if !getter_is_method {
                    read_is_field = Some(getter.clone());
                }
                if existing_members.insert(key) {
                    if getter_is_method {
                        let class_prefix = if property.is_class_member {
                            format!("{} ", self.keyword("class"))
                        } else {
                            String::new()
                        };
                        let param_list = if params_text.is_empty() {
                            String::new()
                        } else {
                            format!("({params_text})")
                        };
                        let header = format!(
                            "{class_prefix}{} {getter}{param_list}: {prop_type_text};",
                            self.keyword("function")
                        );
                        new_method_decls.push(header);
                        if !is_interface {
                            let body_header = format!(
                                "{class_prefix}{} {class_name}.{getter}{param_list}: {prop_type_text};",
                                self.keyword("function")
                            );
                            new_bodies.push(GeneratedBody {
                                header: body_header,
                                statements: Vec::new(),
                            });
                        }
                    } else if !is_interface {
                        let prefix = if property.is_class_member {
                            format!("{} ", self.keyword("class var"))
                        } else {
                            String::new()
                        };
                        new_fields.push(format!("{prefix}{getter}: {prop_type_text};"));
                    }
                }
            }

            if let Some(ref setter) = write_name {
                let setter_is_method = is_interface
                    || has_params_or_index
                    || setter.to_ascii_lowercase().starts_with("set");
                let key = Name::new(setter);
                if existing_members.insert(key) {
                    if setter_is_method {
                        let class_prefix = if property.is_class_member {
                            format!("{} ", self.keyword("class"))
                        } else {
                            String::new()
                        };
                        let value_param = format!("AValue: {prop_type_text}");
                        let all_params = if params_text.is_empty() {
                            value_param
                        } else {
                            format!("{params_text}; {value_param}")
                        };
                        let header = format!(
                            "{class_prefix}{} {setter}({all_params});",
                            self.keyword("procedure")
                        );
                        new_method_decls.push(header);
                        if !is_interface {
                            let body_header = format!(
                                "{class_prefix}{} {class_name}.{setter}({all_params});",
                                self.keyword("procedure")
                            );
                            let statements = match (&read_is_field, has_params_or_index) {
                                (Some(field), false) => vec![
                                    format!(
                                        "{} {field}{}AValue {} {};",
                                        self.keyword("if"),
                                        self.style.equality,
                                        self.keyword("then"),
                                        self.keyword("Exit")
                                    ),
                                    format!("{field}{}AValue;", self.style.assignment),
                                ],
                                _ => Vec::new(),
                            };
                            new_bodies.push(GeneratedBody {
                                header: body_header,
                                statements,
                            });
                        }
                    } else if !is_interface {
                        let prefix = if property.is_class_member {
                            format!("{} ", self.keyword("class var"))
                        } else {
                            String::new()
                        };
                        new_fields.push(format!("{prefix}{setter}: {prop_type_text};"));
                    }
                }
            }

            if let Some(ref stored) = stored_name {
                let lower = stored.to_ascii_lowercase();
                if lower != "true" && lower != "false" {
                    let key = Name::new(stored);
                    if existing_members.insert(key) {
                        let header = format!("{} {stored}: Boolean;", self.keyword("function"));
                        new_method_decls.push(header);
                        if !is_interface {
                            let body_header = format!(
                                "{} {class_name}.{stored}: Boolean;",
                                self.keyword("function")
                            );
                            new_bodies.push(GeneratedBody {
                                header: body_header,
                                statements: Vec::new(),
                            });
                        }
                    }
                }
            }
        }

        // Insert new private fields/methods into the structure.
        if !new_fields.is_empty() || !new_method_decls.is_empty() {
            self.insert_class_members(
                &mut builder,
                class_id,
                structure,
                &new_fields,
                &new_method_decls,
                is_interface,
            );
        }

        // Missing bodies of already-declared methods of this structure.
        if !is_interface {
            for &member_id in &structure.members {
                if !self.can_have_body(member_id) {
                    continue;
                }
                let member_ref = DeclarationRef::new(self.cursor.unit(), member_id);
                if semantics.body_of(member_ref).is_some() {
                    continue;
                }
                if let Some(header) =
                    self.render_implementation_header(member_id, Some(&class_name))
                {
                    new_bodies.push(GeneratedBody {
                        header,
                        statements: Vec::new(),
                    });
                }
            }
        }

        let mut cursor_offset = None;
        if !new_bodies.is_empty() {
            cursor_offset = self.insert_bodies(&mut builder, &new_bodies, Some(&class_name));
        }

        if builder.is_empty() {
            return Ok(None);
        }
        let selection = cursor_offset.map(|offset| {
            let applied = builder.apply();
            let source = crate::text::SourceText::new(applied);
            let pos = source.position(offset as usize);
            Range::new(pos, pos)
        });
        let edit = builder.workspace_edit(self.cursor.workspace, &self.cursor.view)?;
        Ok(Some(CodeCompletion { edit, selection }))
    }

    fn property_parameters_text(&self, property: &PropertyDeclaration) -> String {
        let tree = self.cursor.tree();
        let mut parts = Vec::new();
        for &param_id in &property.parameters {
            let rendered = self
                .cursor
                .semantics
                .render_declaration(DeclarationRef::new(self.cursor.unit(), param_id));
            if !rendered.is_empty() {
                parts.push(rendered);
            }
        }
        if property.index.is_some() {
            parts.push("AIndex: Integer".to_owned());
        }
        let _ = tree;
        parts.join("; ")
    }

    fn insert_class_members(
        &self,
        builder: &mut EditBuilder<'_>,
        class_id: DeclarationId,
        structure: &StructureType,
        fields: &[String],
        methods: &[String],
        is_interface: bool,
    ) {
        let tree = self.cursor.tree();
        let text = &*self.cursor.view.source.text;
        let Some(class_decl) = tree.declarations.get(class_id) else {
            return;
        };
        let Some(class_start) = tree
            .token(class_decl.span.start)
            .filter(|t| t.file == self.cursor.view.file)
            .map(|t| t.start)
        else {
            return;
        };
        let class_indent = line_indentation(text, class_start).to_owned();
        let member_indent = format!("{class_indent}{}", self.style.indentation);

        let mut lines = Vec::new();
        for field in fields {
            lines.push(format!("{member_indent}{field}"));
        }
        for method in methods {
            lines.push(format!("{member_indent}{method}"));
        }
        if lines.is_empty() {
            return;
        }

        // If the class already has a `private` section, append inside it, behind a trailing comment.
        if !is_interface
            && let Some(offset) = private_section_insert_offset(
                tree,
                class_decl.span.start,
                structure.end_token,
                self.cursor.view.file,
                text,
            )
        {
            builder.insert(offset, Gap::NewLine, lines.join("\n"), Gap::NewLine);
            return;
        }

        // Otherwise insert before `end` (for interfaces) or right after `class(...)` header with a
        // new `private` section!
        if is_interface {
            if let Some(end_token) = structure
                .end_token
                .and_then(|token| tree.token(token))
                .filter(|token| token.file == self.cursor.view.file)
            {
                let start = line_start(text, end_token.start);
                builder.insert(start, Gap::NewLine, lines.join("\n"), Gap::NewLine);
            }
            return;
        }

        // Insert a `private` section right before the first visibility keyword (or first member / `end`).
        let first_member = structure
            .members
            .first()
            .and_then(|id| tree.declarations.get(*id));
        let first_visibility = first_member.and_then(|first| {
            find_visibility_keyword_before(tree, class_decl.span.start, first.span.start)
        });
        let needs_restore_visibility = first_visibility.is_none() && first_member.is_some();
        let anchor_token = first_visibility
            .or_else(|| first_member.map(|first| first.span.start))
            .or(structure.end_token);
        let anchor_offset = anchor_token
            .and_then(|token| tree.token(token))
            .filter(|token| token.file == self.cursor.view.file)
            .map(|token| line_start(text, token.start));

        if let Some(offset) = anchor_offset {
            let mut block = format!(
                "{class_indent}{}\n{}",
                self.keyword("private"),
                lines.join("\n")
            );
            if needs_restore_visibility {
                let restored = match first_member.map(|first| first.visibility) {
                    Some(Visibility::Protected) => "protected",
                    Some(Visibility::Public) => "public",
                    _ => "public",
                };
                block.push_str(&format!("\n{class_indent}{}", self.keyword(restored)));
            }
            builder.insert(offset, Gap::NewLine, block, Gap::NewLine);
        }
    }

    // -----------------------------------------------------------------------------------------
    // 2. Forward / interface standalone procedure completion
    // -----------------------------------------------------------------------------------------

    fn complete_forward_routine(
        &self,
        routine_id: DeclarationId,
    ) -> FeatureResult<Option<CodeCompletion>> {
        let Some(header) = self.render_implementation_header(routine_id, None) else {
            return Ok(None);
        };
        let mut builder = EditBuilder::new(&self.cursor.view.source.text);
        let cursor_offset = self.insert_bodies(
            &mut builder,
            &[GeneratedBody {
                header,
                statements: Vec::new(),
            }],
            None,
        );
        if builder.is_empty() {
            return Ok(None);
        }
        let selection = cursor_offset.map(|offset| {
            let applied = builder.apply();
            let source = crate::text::SourceText::new(applied);
            let pos = source.position(offset as usize);
            Range::new(pos, pos)
        });
        let edit = builder.workspace_edit(self.cursor.workspace, &self.cursor.view)?;
        Ok(Some(CodeCompletion { edit, selection }))
    }

    // -----------------------------------------------------------------------------------------
    // 3. Local variable inference & event handler completion
    // -----------------------------------------------------------------------------------------

    fn try_complete_event_or_local(
        &self,
        routine_id: DeclarationId,
        token: TokenIndex,
    ) -> FeatureResult<Option<CodeCompletion>> {
        let tree = self.cursor.tree();
        let Some(DeclarationKind::Procedure(routine)) =
            tree.declarations.get(routine_id).map(|decl| &decl.kind)
        else {
            return Ok(None);
        };
        let Some(body) = &routine.body else {
            return Ok(None);
        };
        let Some(resolution) = self
            .cursor
            .semantics
            .resolution_at(self.cursor.unit(), token)?
        else {
            return Ok(None);
        };

        // Check assignments inside this routine body that contain `token` (or whose LHS matches the
        // unresolved identifier at `token`).
        let cursor_name = tree.token(token).map(|t| t.name).unwrap_or(Name::EMPTY);
        let mut candidate_assignment: Option<(ExpressionId, ExpressionId)> = None;
        for (_, statement) in tree.statements.iter() {
            if let StatementKind::Assignment { target, value, .. } = statement.kind
                && statement.span.start
                    >= tree
                        .statements
                        .get(body.block)
                        .map_or(TokenIndex(0), |b| b.span.start)
                && statement.span.end
                    <= tree
                        .statements
                        .get(body.block)
                        .map_or(TokenIndex(0), |b| b.span.end)
            {
                if statement.span.contains(token) {
                    candidate_assignment = Some((target, value));
                    break;
                }
                if !cursor_name.is_empty()
                    && candidate_assignment.is_none()
                    && simple_identifier(tree, target)
                        .is_some_and(|name| Name::new(&name) == cursor_name)
                {
                    candidate_assignment = Some((target, value));
                }
            }
        }

        let Some((lhs, rhs)) = candidate_assignment else {
            return Ok(None);
        };

        // Case A: Event handler assignment (`Button1.OnClick := HandleClick;` where RHS is unresolved).
        if let Some(handler_name) = handler_identifier(tree, rhs)
            && let Some(handler_token) = handler_token(tree, rhs)
            && resolution.reference(handler_token).is_none()
            && let Some(class_ref) = self
                .cursor
                .semantics
                .owner_of_routine(DeclarationRef::new(self.cursor.unit(), routine_id))
            && class_ref.unit == self.cursor.unit()
            && let Some(DeclarationKind::Type(class_type)) =
                tree.declarations.get(class_ref.id).map(|decl| &decl.kind)
            && let Some(type_id) = class_type.definition
            && let Some(TypeKind::Structure(structure)) =
                tree.types.get(type_id).map(|node| &node.kind)
        {
            let class_name = self.cursor.semantics.spelled_name(class_ref);
            let signature = resolution.expression(lhs).and_then(|lhs_info| {
                match self.cursor.semantics.resolve_alias(&lhs_info.ty) {
                    Type::Procedure(signature) if signature.is_method => Some(signature),
                    _ => None,
                }
            });
            let params_text = signature.as_ref().map_or_else(
                || "Sender: TObject".to_owned(),
                |signature| {
                    signature
                        .parameters
                        .iter()
                        .map(|param| self.cursor.semantics.render_parameter(param))
                        .collect::<Vec<_>>()
                        .join("; ")
                },
            );
            let param_list = if params_text.is_empty() {
                String::new()
            } else {
                format!("({params_text})")
            };
            let (kw, result_suffix) = match signature
                .as_ref()
                .and_then(|signature| signature.result.as_ref())
            {
                Some(result) => (
                    self.keyword("function"),
                    format!(": {}", self.cursor.semantics.render_type(result)),
                ),
                None => (self.keyword("procedure"), String::new()),
            };
            let decl_header = format!("{kw} {handler_name}{param_list}{result_suffix};");
            let body_header =
                format!("{kw} {class_name}.{handler_name}{param_list}{result_suffix};");

            let mut builder = EditBuilder::new(&self.cursor.view.source.text);
            self.insert_class_members(
                &mut builder,
                class_ref.id,
                structure,
                &[],
                &[decl_header],
                false,
            );
            let cursor_offset = self.insert_bodies(
                &mut builder,
                &[GeneratedBody {
                    header: body_header,
                    statements: Vec::new(),
                }],
                Some(&class_name),
            );
            if !builder.is_empty() {
                let selection = cursor_offset.map(|offset| {
                    let applied = builder.apply();
                    let source = crate::text::SourceText::new(applied);
                    let pos = source.position(offset as usize);
                    Range::new(pos, pos)
                });
                let edit = builder.workspace_edit(self.cursor.workspace, &self.cursor.view)?;
                return Ok(Some(CodeCompletion { edit, selection }));
            }
        }

        // Case B: Local variable inference (`X := expr;` where `X` is unresolved).
        if let Some(var_name) = simple_identifier(tree, lhs)
            && let Some(lhs_token) = tree.expressions.get(lhs).map(|expr| expr.span.start)
            && resolution.reference(lhs_token).is_none()
            && let Some(rhs_info) = resolution.expression(rhs)
            && !rhs_info.ty.is_unknown()
        {
            let type_text = self.cursor.semantics.render_type(&rhs_info.ty);
            return self.insert_local_variable(routine_id, &var_name, &type_text);
        }

        Ok(None)
    }

    fn insert_local_variable(
        &self,
        routine_id: DeclarationId,
        var_name: &str,
        type_text: &str,
    ) -> FeatureResult<Option<CodeCompletion>> {
        let tree = self.cursor.tree();
        let text = &*self.cursor.view.source.text;
        let Some(DeclarationKind::Procedure(routine)) =
            tree.declarations.get(routine_id).map(|decl| &decl.kind)
        else {
            return Ok(None);
        };
        let Some(body) = &routine.body else {
            return Ok(None);
        };
        let Some(block) = tree.statements.get(body.block) else {
            return Ok(None);
        };
        let Some(begin_token) = tree
            .token(block.span.start)
            .filter(|t| t.file == self.cursor.view.file)
        else {
            return Ok(None);
        };
        let base_indent = line_indentation(text, begin_token.start).to_owned();
        let var_indent = format!("{base_indent}{}", self.style.indentation);

        let mut builder = EditBuilder::new(text);
        // Append to existing `var` section if the routine already has local variables.
        let last_local_var = body.declarations.iter().rev().copied().find(|&id| {
            tree.declarations.get(id).is_some_and(|decl| {
                matches!(
                    &decl.kind,
                    DeclarationKind::Variable(v)
                        if v.kind == crate::syntax::ast::VariableKind::Variable
                )
            })
        });
        if let Some(last_var) = last_local_var
            && let Some(decl) = tree.declarations.get(last_var)
            && let Some(end_token) = decl
                .span
                .end
                .0
                .checked_sub(1)
                .and_then(|index| tree.token(TokenIndex(index)))
            && end_token.file == self.cursor.view.file
        {
            let indent = line_indentation(
                text,
                tree.token(decl.span.start)
                    .map_or(end_token.start, |t| t.start),
            );
            builder.insert(
                behind_line_comment(text, end_token.end),
                Gap::NewLine,
                format!("{indent}{var_name}: {type_text};"),
                Gap::NewLine,
            );
        } else {
            let begin_line = line_start(text, begin_token.start);
            builder.insert(
                begin_line,
                Gap::NewLine,
                format!(
                    "{base_indent}{}\n{var_indent}{var_name}: {type_text};",
                    self.keyword("var")
                ),
                Gap::NewLine,
            );
        }
        let edit = builder.workspace_edit(self.cursor.workspace, &self.cursor.view)?;
        Ok(Some(CodeCompletion {
            edit,
            selection: None,
        }))
    }

    // -----------------------------------------------------------------------------------------
    // 4. Method declaration from implementation body (`procedure TFoo.Bar` -> declare in `TFoo`)
    // -----------------------------------------------------------------------------------------

    fn try_complete_method_from_body(
        &self,
        body_id: DeclarationId,
    ) -> FeatureResult<Option<CodeCompletion>> {
        let tree = self.cursor.tree();
        let Some(decl) = tree.declarations.get(body_id) else {
            return Ok(None);
        };
        let DeclarationKind::Procedure(routine) = &decl.kind else {
            return Ok(None);
        };
        if routine.qualifier.is_empty() {
            return Ok(None);
        }
        let body_ref = DeclarationRef::new(self.cursor.unit(), body_id);
        if self.cursor.semantics.counterpart(body_ref).is_some() {
            return Ok(None);
        }
        let Some(owner_segment) = routine.qualifier.last() else {
            return Ok(None);
        };
        let Some((class_id, type_id)) = tree.declarations.iter().find_map(|(id, candidate)| {
            if candidate.name == owner_segment.name
                && let DeclarationKind::Type(ty) = &candidate.kind
                && let Some(type_id) = ty.definition
                && matches!(
                    tree.types.get(type_id).map(|node| &node.kind),
                    Some(TypeKind::Structure(structure)) if structure.end_token.is_some()
                )
            {
                Some((id, type_id))
            } else {
                None
            }
        }) else {
            return Ok(None);
        };
        let Some(TypeKind::Structure(structure)) = tree.types.get(type_id).map(|node| &node.kind)
        else {
            return Ok(None);
        };
        let Some(member_header) = self.render_class_header_from_body(body_id, routine) else {
            return Ok(None);
        };
        let mut builder = EditBuilder::new(&self.cursor.view.source.text);
        self.insert_class_members(
            &mut builder,
            class_id,
            structure,
            &[],
            &[member_header],
            structure.kind.is_interface(),
        );
        if builder.is_empty() {
            return Ok(None);
        }
        let edit = builder.workspace_edit(self.cursor.workspace, &self.cursor.view)?;
        Ok(Some(CodeCompletion {
            edit,
            selection: None,
        }))
    }

    // -----------------------------------------------------------------------------------------
    // Header & body rendering
    // -----------------------------------------------------------------------------------------

    fn render_implementation_header(
        &self,
        id: DeclarationId,
        class_name: Option<&str>,
    ) -> Option<String> {
        let tree = self.cursor.tree();
        let decl = tree.declarations.get(id)?;
        let DeclarationKind::Procedure(routine) = &decl.kind else {
            return None;
        };
        let mut text = String::new();
        if routine.is_class_member {
            text.push_str(&self.keyword("class"));
            text.push(' ');
        }
        text.push_str(&self.keyword(procedure_keyword(routine.kind)));
        text.push(' ');
        if let Some(class_name) = class_name {
            text.push_str(class_name);
            text.push('.');
        }
        text.push_str(tree.token_text(decl.name_token));
        if !routine.type_parameters.is_empty() {
            let parameters: Vec<&str> = routine
                .type_parameters
                .iter()
                .filter_map(|parameter| tree.declarations.get(*parameter))
                .map(|parameter| {
                    tree.token_text(parameter.name_token)
                        .trim_start_matches('&')
                })
                .collect();
            if !parameters.is_empty() {
                text.push('<');
                text.push_str(&parameters.join(", "));
                text.push('>');
            }
        }
        if !routine.parameters.is_empty() {
            let params: Vec<String> = routine
                .parameters
                .iter()
                .map(|&param_id| self.render_parameter_without_default(param_id))
                .collect();
            text.push('(');
            text.push_str(&params.join("; "));
            text.push(')');
        }
        if let Some(result_id) = routine.result
            && let Some(result_node) = tree.types.get(result_id)
        {
            text.push_str(": ");
            text.push_str(&source_text(tree, result_node.span));
        }
        text.push(';');
        for directive in &routine.directives {
            let name = directive.name.as_str();
            if matches!(
                name,
                "stdcall" | "cdecl" | "safecall" | "register" | "pascal" | "assembler"
            ) {
                text.push(' ');
                text.push_str(&source_text(tree, directive.span));
                text.push(';');
            }
        }
        Some(text)
    }

    fn render_class_header_from_body(
        &self,
        id: DeclarationId,
        routine: &ProcedureDeclaration,
    ) -> Option<String> {
        let tree = self.cursor.tree();
        let decl = tree.declarations.get(id)?;
        let mut text = String::new();
        if routine.is_class_member {
            text.push_str(&self.keyword("class"));
            text.push(' ');
        }
        text.push_str(&self.keyword(procedure_keyword(routine.kind)));
        text.push(' ');
        text.push_str(tree.token_text(decl.name_token));
        if !routine.parameters.is_empty() {
            let params: Vec<String> = routine
                .parameters
                .iter()
                .map(|&param_id| {
                    self.cursor
                        .semantics
                        .render_declaration(DeclarationRef::new(self.cursor.unit(), param_id))
                })
                .collect();
            text.push('(');
            text.push_str(&params.join("; "));
            text.push(')');
        }
        if let Some(result_id) = routine.result
            && let Some(result_node) = tree.types.get(result_id)
        {
            text.push_str(": ");
            text.push_str(&source_text(tree, result_node.span));
        }
        text.push(';');
        Some(text)
    }

    fn render_parameter_without_default(&self, param_id: DeclarationId) -> String {
        let tree = self.cursor.tree();
        let rendered = tree
            .declarations
            .get(param_id)
            .map(|declaration| source_text(tree, declaration.span))
            .unwrap_or_else(|| {
                self.cursor
                    .semantics
                    .render_declaration(DeclarationRef::new(self.cursor.unit(), param_id))
            });
        match rendered.find(" = ") {
            Some(index) => rendered[..index].trim_end().to_owned(),
            None => rendered,
        }
    }

    fn insert_bodies(
        &self,
        builder: &mut EditBuilder<'_>,
        bodies: &[GeneratedBody],
        class_name: Option<&str>,
    ) -> Option<u32> {
        let tree = self.cursor.tree();
        let insert_at = implementation_insert_offset(tree, self.cursor.view.file, class_name)?;

        let mut snippet = String::new();
        let mut first_body_inner_offset = None;
        for (index, body) in bodies.iter().enumerate() {
            if index > 0 {
                snippet.push_str("\n\n");
            }
            snippet.push_str(&body.header);
            snippet.push('\n');
            snippet.push_str(&self.keyword("begin"));
            snippet.push('\n');
            if first_body_inner_offset.is_none() {
                first_body_inner_offset = Some(snippet.len() + self.style.indentation.len());
            }
            if body.statements.is_empty() {
                snippet.push_str(&self.style.indentation);
            } else {
                for (stmt_index, statement) in body.statements.iter().enumerate() {
                    if stmt_index > 0 {
                        snippet.push('\n');
                    }
                    snippet.push_str(&indented(statement, &self.style.indentation));
                }
            }
            snippet.push('\n');
            snippet.push_str(&self.keyword("end"));
            snippet.push(';');
        }

        builder.insert(insert_at, Gap::EmptyLine, snippet, Gap::EmptyLine);
        let applied = builder.apply();
        first_body_inner_offset.and_then(|inner| {
            let begin = format!("{}\n{}", self.keyword("begin"), self.style.indentation);
            applied
                .find(&begin)
                .map(|start| (start + begin.len()) as u32)
                .or_else(|| {
                    let moved_start = builder.moved_offset(insert_at);
                    Some(moved_start + inner as u32)
                })
        })
    }

    fn implementation_type_name(&self, class_id: DeclarationId) -> String {
        let tree = self.cursor.tree();
        let mut names = Vec::new();
        let mut current = Some(class_id);
        while let Some(id) = current {
            let Some(declaration) = tree.declarations.get(id) else {
                break;
            };
            if !matches!(declaration.kind, DeclarationKind::Type(_)) {
                break;
            }
            let mut name = tree
                .token_text(declaration.name_token)
                .trim_start_matches('&')
                .to_owned();
            if let DeclarationKind::Type(ty) = &declaration.kind
                && !ty.type_parameters.is_empty()
            {
                let parameters: Vec<&str> = ty
                    .type_parameters
                    .iter()
                    .filter_map(|parameter| tree.declarations.get(*parameter))
                    .map(|parameter| {
                        tree.token_text(parameter.name_token)
                            .trim_start_matches('&')
                    })
                    .collect();
                if !parameters.is_empty() {
                    name.push('<');
                    name.push_str(&parameters.join(", "));
                    name.push('>');
                }
            }
            names.push(name);
            current = declaration.parent;
        }
        names.reverse();
        names.join(".")
    }

    fn keyword(&self, word: &str) -> String {
        if self.style.upper_case_keywords {
            word.to_ascii_uppercase()
        } else {
            word.to_owned()
        }
    }
}

struct GeneratedBody {
    header: String,
    statements: Vec<String>,
}

fn procedure_keyword(kind: ProcedureKind) -> &'static str {
    match kind {
        ProcedureKind::Procedure => "procedure",
        ProcedureKind::Function => "function",
        ProcedureKind::Constructor => "constructor",
        ProcedureKind::Destructor => "destructor",
        ProcedureKind::Operator => "operator",
    }
}

fn simple_identifier(tree: &ParsedUnit, id: ExpressionId) -> Option<String> {
    let expr = tree.expressions.get(id)?;
    if let ExpressionKind::Name(_) = expr.kind {
        let text = tree.token_text(expr.span.start).trim_start_matches('&');
        (!text.is_empty()).then(|| text.to_owned())
    } else {
        None
    }
}

fn handler_identifier(tree: &ParsedUnit, id: ExpressionId) -> Option<String> {
    if let Some(name) = simple_identifier(tree, id) {
        return Some(name);
    }
    let expr = tree.expressions.get(id)?;
    match expr.kind {
        ExpressionKind::Unary {
            operator: crate::syntax::ast::UnaryOperator::AddressOf,
            operand,
        } => simple_identifier(tree, operand),
        _ => None,
    }
}

fn handler_token(tree: &ParsedUnit, id: ExpressionId) -> Option<TokenIndex> {
    let expr = tree.expressions.get(id)?;
    match expr.kind {
        ExpressionKind::Name(_) => Some(expr.span.start),
        ExpressionKind::Unary {
            operator: crate::syntax::ast::UnaryOperator::AddressOf,
            operand,
        } => tree
            .expressions
            .get(operand)
            .map(|operand| operand.span.start),
        _ => None,
    }
}

fn property_clause_insert_offset(
    tree: &ParsedUnit,
    span: crate::syntax::token::TokenSpan,
    file: FileIndex,
) -> Option<u32> {
    for index in span.start.0..span.end.0 {
        let Some(token) = tree.token(TokenIndex(index)) else {
            continue;
        };
        if token.file != file {
            continue;
        }
        let word = token.name.as_str();
        if matches!(word, "stored" | "default" | "nodefault" | "implements") {
            return Some(token.start);
        }
        if token.kind == TokenKind::Semicolon {
            return Some(token.start);
        }
    }
    let last_index = span.end.0.checked_sub(1)?;
    let last = tree.token(TokenIndex(last_index))?;
    (last.file == file).then_some(last.end)
}

fn private_section_insert_offset(
    tree: &ParsedUnit,
    class_start: TokenIndex,
    end_token: Option<TokenIndex>,
    file: FileIndex,
    text: &str,
) -> Option<u32> {
    let end = end_token.unwrap_or(TokenIndex(tree.tokens.len() as u32));
    let mut private_at = None;
    for index in class_start.0..end.0 {
        let token = tree.token(TokenIndex(index))?;
        if token.file != file {
            continue;
        }
        if token.name.as_str() == "private" {
            private_at = Some(TokenIndex(index));
            break;
        }
        if matches!(
            token.name.as_str(),
            "protected" | "public" | "published" | "strict"
        ) {
            return None;
        }
    }
    let private_at = private_at?;
    let mut insert_at = tree.token(private_at)?.end;
    for index in (private_at.0 + 1)..end.0 {
        let Some(token) = tree.token(TokenIndex(index)) else {
            break;
        };
        if token.file != file {
            continue;
        }
        if matches!(
            token.name.as_str(),
            "protected" | "public" | "published" | "strict"
        ) || matches!(
            token.kind,
            TokenKind::Keyword(
                Keyword::Procedure
                    | Keyword::Function
                    | Keyword::Constructor
                    | Keyword::Destructor
                    | Keyword::Property
                    | Keyword::Class
            )
        ) {
            break;
        }
        insert_at = token.end;
    }
    Some(behind_line_comment(text, insert_at))
}

fn find_visibility_keyword_before(
    tree: &ParsedUnit,
    start: TokenIndex,
    before: TokenIndex,
) -> Option<TokenIndex> {
    (start.0..before.0).map(TokenIndex).find(|&index| {
        tree.token(index).is_some_and(|token| {
            matches!(
                token.name.as_str(),
                "private" | "protected" | "public" | "published" | "strict"
            )
        })
    })
}

fn implementation_insert_offset(
    tree: &ParsedUnit,
    file: FileIndex,
    class_name: Option<&str>,
) -> Option<u32> {
    let implementation = tree.implementation.as_ref()?;
    let boundary = tree
        .initialization
        .or(tree.finalization)
        .and_then(|id| tree.statements.get(id))
        .and_then(|stmt| tree.token(stmt.span.start))
        .filter(|token| token.file == file)
        .map(|token| token.start);

    // If there are already bodies for this class, append right after the last one.
    if let Some(class_name) = class_name {
        let target = class_name.rsplit('.').next().unwrap_or(class_name);
        let target = Name::new(target.split('<').next().unwrap_or(target));
        let last_class_body = implementation
            .declarations
            .iter()
            .rev()
            .copied()
            .find(|&id| {
                tree.declarations.get(id).is_some_and(|decl| {
                    matches!(
                        &decl.kind,
                        DeclarationKind::Procedure(routine)
                            if routine.body.is_some()
                                && routine.qualifier.last().is_some_and(|seg| seg.name == target)
                    )
                })
            });
        if let Some(id) = last_class_body
            && let Some(decl) = tree.declarations.get(id)
            && let Some(last) = decl
                .span
                .end
                .0
                .checked_sub(1)
                .and_then(|index| tree.token(TokenIndex(index)))
            && last.file == file
            && boundary.is_none_or(|boundary| last.end <= boundary)
        {
            return Some(last.end);
        }
    }

    if let Some(init) = tree.tokens.iter().find(|token| {
        token.file == file && token.kind == TokenKind::Keyword(Keyword::Initialization)
    }) {
        return Some(init.start);
    }
    if let Some(boundary) = boundary {
        return Some(boundary);
    }

    // Find the final `end` token of the unit.
    for token in tree.tokens.iter().rev() {
        if token.file == file && token.kind == TokenKind::Keyword(Keyword::End) {
            return Some(token.start);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use lsp_types::{DocumentChanges, Edit};

    use super::*;
    use crate::features::test_support::Fixture;

    fn apply_completion(source: &str) -> String {
        let fixture = Fixture::new(&[("Demo.pas", source)]);
        let result = complete_code(fixture.workspace(), &fixture.position("cursor"))
            .unwrap()
            .expect("expected code completion");
        let Some(DocumentChanges::Edits(doc_edits)) = result.edit.document_changes else {
            panic!("expected DocumentChanges::Edits");
        };
        let mut text = fixture.files.view("Demo.pas").source.text.to_string();
        let source_text = fixture.files.view("Demo.pas").source;
        let mut byte_edits: Vec<(usize, usize, String)> = doc_edits
            .into_iter()
            .flat_map(|doc| doc.edits)
            .map(|edit| match edit {
                Edit::Plain(edit) => (
                    source_text.offset(edit.range.start),
                    source_text.offset(edit.range.end),
                    edit.new_text,
                ),
                _ => panic!("unexpected edit kind"),
            })
            .collect();
        byte_edits.sort_by_key(|left| std::cmp::Reverse(left.0));
        for (start, end, replacement) in byte_edits {
            text.replace_range(start..end, &replacement);
        }
        text
    }

    #[test]
    fn completes_class_properties_and_methods() {
        let source = "\
unit Demo;
{$mode objfpc}{$H+}
interface
type
  TFoo = class
  public
    property Count: Integer;
    procedure Run(A: Integer = 1); virtual;«cursor»
  end;
implementation
end.
";
        let after = apply_completion(source);
        assert!(after.contains("FCount: Integer;"), "got:\n{after}");
        assert!(
            after.contains("procedure SetCount(AValue: Integer);"),
            "got:\n{after}"
        );
        assert!(
            after.contains(
                "private\n    FCount: Integer;\n    procedure SetCount(AValue: Integer);\n  public"
            ),
            "got:\n{after}"
        );
        assert!(
            after.contains("property Count: Integer read FCount write SetCount;"),
            "got:\n{after}"
        );
        assert!(
            after.contains("procedure TFoo.SetCount(AValue: Integer);"),
            "got:\n{after}"
        );
        assert!(
            after.contains("if FCount=AValue then Exit;"),
            "got:\n{after}"
        );
        assert!(
            after.contains("procedure TFoo.Run(A: Integer);"),
            "got:\n{after}"
        );
    }

    #[test]
    fn infers_local_variable_from_assignment() {
        let source = "\
unit Demo;
{$mode objfpc}{$H+}
interface
implementation
procedure Work;
begin
  Total«cursor» := 42;
end;
end.
";
        let after = apply_completion(source);
        assert!(after.contains("var\n  Total:"), "got:\n{after}");
    }

    #[test]
    fn declares_method_in_class_from_body() {
        let source = "\
unit Demo;
{$mode objfpc}{$H+}
interface
type
  TFoo = class
  public
    procedure Existing;
  end;
implementation
procedure TFoo.Existing;
begin
end;
procedure TFoo.Added(Value: string);«cursor»
begin
end;
end.
";
        let after = apply_completion(source);
        assert!(
            after.contains("procedure Added(Value: string);"),
            "got:\n{after}"
        );
    }
}
