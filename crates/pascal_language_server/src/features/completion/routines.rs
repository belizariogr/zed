//! Completion of routine headers, overrides, missing bodies, `inherited`, property accessors,
//! method resolution targets, and event handlers.

use lsp_types::{CompletionItem, CompletionItemKind, InsertTextFormat};
use rustc_hash::FxHashSet;

use super::{
    Completer,
    candidates::{Candidate, Quality, Source, rank},
    context::{Accessor, Place},
};
use crate::{
    features::FeatureResult,
    semantics::{DeclarationRef, Environment, Type, source_text},
    syntax::{
        Name,
        ast::{
            DeclarationId, DeclarationKind, ProcedureDeclaration, ProcedureKind, TypeKind,
            VariableKind,
        },
        token::{Keyword, TokenIndex, TokenKind},
    },
};

impl Completer<'_, '_> {
    /// Suggests existing compatible methods or a conventional name when assigning an event handler.
    pub(super) fn collect_new_handler(&mut self) -> FeatureResult<()> {
        let expected_method = self.expected.iter().find_map(|expected| {
            match self.semantics.resolve_alias(expected) {
                Type::Procedure(signature) if signature.is_method => Some(signature),
                _ => None,
            }
        });
        let Some(signature) = expected_method else {
            return Ok(());
        };
        let Some(scope) = self.scope().cloned() else {
            return Ok(());
        };
        let Some(instance) = scope.instance_type().cloned() else {
            return Ok(());
        };
        for member in self.semantics.members_of(&instance, &scope)? {
            let Some(routine) = self.semantics.routine(member.declaration) else {
                continue;
            };
            if routine.is_class_member
                || !matches!(
                    routine.kind,
                    ProcedureKind::Procedure | ProcedureKind::Function
                )
            {
                continue;
            }
            let member_signature = self
                .semantics
                .signature(member.declaration)
                .substitute(&member.environment);
            if member_signature.parameters.len() == signature.parameters.len()
                && member_signature
                    .parameters
                    .iter()
                    .zip(&signature.parameters)
                    .all(|(left, right)| {
                        left.modifier == right.modifier
                            && self.semantics.is_same_type(&left.ty, &right.ty)
                    })
                && match (&member_signature.result, &signature.result) {
                    (Some(left), Some(right)) => self.semantics.is_same_type(left, right),
                    (None, None) => true,
                    _ => false,
                }
            {
                self.add_declaration(member.declaration, &member.environment, rank::EXPECTED);
            }
        }
        Ok(())
    }

    /// `inherited |`: offers the overridden version of the current method first, then all
    /// inherited members of ancestor types.
    pub(super) fn collect_inherited(&mut self) -> FeatureResult<()> {
        let Some(scope) = self.scope().cloned() else {
            return Ok(());
        };
        let current_routine = scope.enclosing_routines().next();
        if let Some(routine) = current_routine
            && let Some(inherited) = self.semantics.inherited_method(routine)
        {
            self.add_declaration(inherited, &Environment::EMPTY, rank::EXPECTED);
        }
        let Some(enclosing) = scope.enclosing_types().next().cloned() else {
            return Ok(());
        };
        let Some(enclosing_declaration) = enclosing.declaration() else {
            return Ok(());
        };
        for ancestor in self.semantics.direct_ancestors(enclosing_declaration) {
            for member in self.semantics.members_of(&ancestor, &scope)? {
                if !self.is_hidden_member(member.declaration) {
                    self.add_declaration(
                        member.declaration,
                        &member.environment,
                        rank::MEMBER + member.distance as i32,
                    );
                }
            }
        }
        Ok(())
    }

    /// Inside a class body, offers virtual/dynamic/abstract ancestor methods that can be overridden
    /// and unimplemented interface methods.
    pub(super) fn collect_overridable(&mut self, keyword: Option<TokenIndex>) -> FeatureResult<()> {
        let Some(scope) = self.scope().cloned() else {
            return Ok(());
        };
        let Some(enclosing) = scope.enclosing_types().next().cloned() else {
            return Ok(());
        };
        let Some(class_declaration) = enclosing.declaration() else {
            return Ok(());
        };
        let wanted_kind = keyword.and_then(|token| self.procedure_kind_of(token));
        let own_names = self.own_method_names(class_declaration);
        let mut seen = FxHashSet::default();

        for ancestor in self.semantics.direct_ancestors(class_declaration) {
            let is_interface = self.semantics.is_interface(&ancestor);
            for member in self.semantics.members_of(&ancestor, &scope)? {
                let Some(routine) = self.semantics.routine(member.declaration) else {
                    continue;
                };
                if !is_interface && !is_overridable(routine) {
                    continue;
                }
                if wanted_kind.is_some_and(|wanted| routine.kind != wanted) {
                    continue;
                }
                if self.is_hidden_member(member.declaration) {
                    continue;
                }
                let Some(found) = self.semantics.declaration(member.declaration) else {
                    continue;
                };
                if own_names.contains(&found.name) {
                    continue;
                }
                let signature = self
                    .semantics
                    .signature(member.declaration)
                    .substitute(&member.environment);
                let dedup_key = (found.name, self.semantics.render_signature(&signature));
                if !seen.insert(dedup_key) {
                    continue;
                }
                let spelling = self.semantics.spelled_name(member.declaration);
                let Some(quality) = self.quality(found.name.as_str(), &spelling) else {
                    continue;
                };
                if quality > Quality::Substring {
                    continue;
                }
                let header = self.render_override_header(
                    member.declaration,
                    routine,
                    &member.environment,
                    keyword.is_none(),
                    !is_interface,
                );
                let detail = format!(
                    "{} from {}",
                    if is_interface {
                        "implement"
                    } else {
                        "override"
                    },
                    self.semantics
                        .owner_of_routine(member.declaration)
                        .map(|owner| self.semantics.spelled_name(owner))
                        .unwrap_or_default()
                );
                let item = CompletionItem {
                    label: spelling.clone(),
                    kind: Some(CompletionItemKind::METHOD),
                    detail: Some(detail),
                    label_details: Some(lsp_types::CompletionItemLabelDetails {
                        detail: Some(format!(
                            "{}{}",
                            self.semantics.render_signature(&signature),
                            if is_interface { "" } else { "; override;" }
                        )),
                        description: None,
                    }),
                    ..CompletionItem::default()
                };
                self.add(Candidate {
                    name: found.name,
                    label: Some(spelling),
                    insertion: Some(header),
                    quality,
                    rank: rank::LOCAL + member.distance as i32,
                    overloads: 0,
                    source: Source::Ready(Box::new(item)),
                });
            }
        }
        Ok(())
    }

    /// In `implementation`, offers declared routines or methods of `TFoo` that do not yet have a
    /// body.
    pub(super) fn collect_missing_bodies(&mut self, keyword: TokenIndex) -> FeatureResult<()> {
        let wanted_kind = self.procedure_kind_of(keyword);
        let qualifier_class = self.qualifier_class_before_dot();
        let unit = self.cursor.unit();
        let tree = self.context.tree;
        let is_class_member = self.has_class_keyword_before(keyword);

        for (id, declaration) in tree.declarations.iter() {
            let DeclarationKind::Procedure(routine) = &declaration.kind else {
                continue;
            };
            if routine.body.is_some() || routine.resolution_target.is_some() {
                continue;
            }
            if routine.has_directive("external") || routine.has_directive("abstract") {
                continue;
            }
            if wanted_kind.is_some_and(|wanted| routine.kind != wanted) {
                continue;
            }
            if is_class_member && !routine.is_class_member {
                continue;
            }
            let reference = DeclarationRef::new(unit, id);
            if self.semantics.body_of(reference).is_some() {
                continue;
            }
            if let Some(target_class) = qualifier_class {
                if declaration.parent != Some(target_class) {
                    continue;
                }
            } else if let Some(parent) = declaration.parent
                && tree
                    .declarations
                    .get(parent)
                    .is_some_and(|parent| matches!(parent.kind, DeclarationKind::Type(_)))
            {
                let parent_type = tree.declarations.get(parent);
                if parent_type.is_some_and(|parent_type| {
                    matches!(
                        &parent_type.kind,
                        DeclarationKind::Type(ty)
                            if ty.definition.and_then(|id| tree.types.get(id)).is_some_and(|node| {
                                matches!(node.kind, TypeKind::Structure(ref s) if s.kind.is_interface())
                            })
                    )
                }) {
                    continue;
                }
            }

            let spelling = self.semantics.spelled_name(reference);
            let full_name = if qualifier_class.is_some() {
                spelling
            } else if let Some(parent) = declaration.parent
                && matches!(
                    tree.declarations.get(parent).map(|parent| &parent.kind),
                    Some(DeclarationKind::Type(_))
                )
            {
                format!(
                    "{}.{}",
                    self.semantics
                        .spelled_name(DeclarationRef::new(unit, parent)),
                    spelling
                )
            } else {
                spelling
            };
            let Some(quality) = self.quality(&full_name.to_lowercase(), &full_name) else {
                continue;
            };
            if quality > Quality::Substring {
                continue;
            }
            let signature = self.semantics.signature(reference);
            let sig_text = self.semantics.render_signature(&signature);
            let tail = source_signature_tail(self.semantics, reference, true);
            let insertion = if self.context.is_at_end_of_line() && self.support.snippets {
                format!("{full_name}{tail};\nbegin\n  $0\nend;")
            } else {
                format!("{full_name}{tail};")
            };
            let item = CompletionItem {
                label: full_name.clone(),
                kind: Some(if declaration.parent.is_some() {
                    CompletionItemKind::METHOD
                } else {
                    CompletionItemKind::FUNCTION
                }),
                detail: Some("Implement declaration".to_owned()),
                label_details: Some(lsp_types::CompletionItemLabelDetails {
                    detail: Some(sig_text),
                    description: None,
                }),
                insert_text_format: Some(
                    if self.context.is_at_end_of_line() && self.support.snippets {
                        InsertTextFormat::SNIPPET
                    } else {
                        InsertTextFormat::PLAIN_TEXT
                    },
                ),
                ..CompletionItem::default()
            };
            self.add(Candidate {
                name: Name::new(&full_name),
                label: Some(full_name),
                insertion: Some(insertion),
                quality,
                rank: rank::LOCAL,
                overloads: 0,
                source: Source::Ready(Box::new(item)),
            });
        }
        Ok(())
    }

    /// `property |` inside a class: offers inherited properties that can be redeclared/published.
    pub(super) fn collect_inherited_properties(&mut self) -> FeatureResult<()> {
        let Some(scope) = self.scope().cloned() else {
            return Ok(());
        };
        let Some(enclosing) = scope.enclosing_types().next().cloned() else {
            return Ok(());
        };
        let Some(class_declaration) = enclosing.declaration() else {
            return Ok(());
        };
        let own_properties = self.own_member_names(class_declaration);
        for ancestor in self.semantics.direct_ancestors(class_declaration) {
            for member in self.semantics.members_of(&ancestor, &scope)? {
                let Some(found) = self.semantics.declaration(member.declaration) else {
                    continue;
                };
                if !matches!(found.kind, DeclarationKind::Property(_)) {
                    continue;
                }
                if own_properties.contains(&found.name) {
                    continue;
                }
                let spelling = self.semantics.spelled_name(member.declaration);
                let Some(quality) = self.quality(found.name.as_str(), &spelling) else {
                    continue;
                };
                if quality > Quality::Substring {
                    continue;
                }
                let insertion = (!self.is_followed_by(";")).then(|| format!("{spelling};"));
                self.add(Candidate {
                    name: found.name,
                    label: Some(spelling),
                    insertion,
                    quality,
                    rank: rank::LOCAL + member.distance as i32,
                    overloads: 0,
                    source: Source::Declaration(member.declaration, member.environment),
                });
            }
        }
        Ok(())
    }

    /// `property Foo: T read | write | stored | implements |`
    pub(super) fn collect_accessors(
        &mut self,
        property_id: DeclarationId,
        accessor: Accessor,
    ) -> FeatureResult<()> {
        let Some(scope) = self.scope().cloned() else {
            return Ok(());
        };
        let property_ref = DeclarationRef::new(self.cursor.unit(), property_id);
        let property_name = self.semantics.spelled_name(property_ref);
        let property_type = self.semantics.declared_type(property_ref);
        let index_count = self
            .context
            .tree
            .declarations
            .get(property_id)
            .and_then(|declaration| match &declaration.kind {
                DeclarationKind::Property(property) => Some(property.parameters.len()),
                _ => None,
            })
            .unwrap_or(0);

        // Conventional proposals like Lazarus (FName, GetName, SetName, NameIsStored) so class
        // completion can generate them if they do not exist yet.
        let proposals: Vec<String> = match accessor {
            Accessor::Read => vec![format!("F{property_name}"), format!("Get{property_name}")],
            Accessor::Write => vec![format!("F{property_name}"), format!("Set{property_name}")],
            Accessor::Stored => vec![
                format!("{property_name}IsStored"),
                "True".to_owned(),
                "False".to_owned(),
            ],
            _ => Vec::new(),
        };

        if let Some(enclosing) = scope.enclosing_types().next().cloned() {
            for member in self.semantics.members_of(&enclosing, &scope)? {
                let Some(found) = self.semantics.declaration(member.declaration) else {
                    continue;
                };
                let fits = match accessor {
                    Accessor::Read => match &found.kind {
                        DeclarationKind::Variable(variable)
                            if matches!(
                                variable.kind,
                                VariableKind::Field | VariableKind::ClassVariable
                            ) =>
                        {
                            index_count == 0
                                && (property_type.is_unknown()
                                    || self.semantics.is_same_type(
                                        &self
                                            .semantics
                                            .declared_type(member.declaration)
                                            .substitute(&member.environment),
                                        &property_type,
                                    ))
                        }
                        DeclarationKind::Procedure(routine)
                            if routine.kind == ProcedureKind::Function =>
                        {
                            let signature = self
                                .semantics
                                .signature(member.declaration)
                                .substitute(&member.environment);
                            signature.parameters.len() == index_count
                                && signature.result.as_ref().is_some_and(|result| {
                                    property_type.is_unknown()
                                        || self.semantics.is_same_type(result, &property_type)
                                })
                        }
                        _ => false,
                    },
                    Accessor::Write => match &found.kind {
                        DeclarationKind::Variable(variable)
                            if matches!(
                                variable.kind,
                                VariableKind::Field | VariableKind::ClassVariable
                            ) =>
                        {
                            index_count == 0
                                && (property_type.is_unknown()
                                    || self.semantics.is_same_type(
                                        &self
                                            .semantics
                                            .declared_type(member.declaration)
                                            .substitute(&member.environment),
                                        &property_type,
                                    ))
                        }
                        DeclarationKind::Procedure(routine)
                            if routine.kind == ProcedureKind::Procedure =>
                        {
                            let signature = self
                                .semantics
                                .signature(member.declaration)
                                .substitute(&member.environment);
                            signature.parameters.len() == index_count + 1
                                && signature.parameters.last().is_some_and(|value| {
                                    property_type.is_unknown()
                                        || self.semantics.is_same_type(&value.ty, &property_type)
                                })
                        }
                        _ => false,
                    },
                    Accessor::Stored => match &found.kind {
                        DeclarationKind::Variable(variable)
                            if matches!(
                                variable.kind,
                                VariableKind::Field | VariableKind::ClassVariable
                            ) =>
                        {
                            let ty = self
                                .semantics
                                .declared_type(member.declaration)
                                .substitute(&member.environment);
                            matches!(
                                self.semantics.resolve_alias(&ty),
                                Type::Primitive(primitive) if primitive.is_boolean()
                            )
                        }
                        DeclarationKind::Procedure(routine)
                            if routine.kind == ProcedureKind::Function =>
                        {
                            let signature = self
                                .semantics
                                .signature(member.declaration)
                                .substitute(&member.environment);
                            signature.parameters.is_empty()
                                && signature.result.as_ref().is_some_and(|result| {
                                    matches!(
                                        self.semantics.resolve_alias(result),
                                        Type::Primitive(primitive) if primitive.is_boolean()
                                    )
                                })
                        }
                        _ => false,
                    },
                    Accessor::Implements => match &found.kind {
                        DeclarationKind::Variable(variable)
                            if matches!(
                                variable.kind,
                                VariableKind::Field | VariableKind::ClassVariable
                            ) =>
                        {
                            let ty = self
                                .semantics
                                .declared_type(member.declaration)
                                .substitute(&member.environment);
                            self.semantics.is_interface(&ty) || self.semantics.is_class_like(&ty)
                        }
                        DeclarationKind::Property(_) => true,
                        _ => false,
                    },
                    Accessor::Default | Accessor::Index => {
                        matches!(
                            found.kind,
                            DeclarationKind::Constant(_) | DeclarationKind::EnumerationValue { .. }
                        )
                    }
                };
                if fits {
                    self.add_declaration(
                        member.declaration,
                        &member.environment,
                        rank::EXPECTED + member.distance as i32,
                    );
                }
            }
        }

        for (index, proposal) in proposals.into_iter().enumerate() {
            if property_name.is_empty() && !matches!(proposal.as_str(), "True" | "False") {
                continue;
            }
            let name = Name::new(&proposal);
            if let Some(quality) = self.quality(name.as_str(), &proposal) {
                let item = CompletionItem {
                    label: proposal.clone(),
                    kind: Some(if proposal.starts_with('F') {
                        CompletionItemKind::FIELD
                    } else if matches!(proposal.as_str(), "True" | "False") {
                        CompletionItemKind::KEYWORD
                    } else {
                        CompletionItemKind::METHOD
                    }),
                    detail: Some("Suggested accessor".to_owned()),
                    ..CompletionItem::default()
                };
                self.add(Candidate {
                    name,
                    label: Some(proposal),
                    insertion: None,
                    quality,
                    rank: rank::LOCAL + index as i32,
                    overloads: 0,
                    source: Source::Ready(Box::new(item)),
                });
            }
        }
        Ok(())
    }

    /// `procedure IFoo.Bar = |`: methods of the enclosing class.
    pub(super) fn collect_own_methods(&mut self) -> FeatureResult<()> {
        let Some(scope) = self.scope().cloned() else {
            return Ok(());
        };
        let Some(enclosing) = scope.enclosing_types().next().cloned() else {
            return Ok(());
        };
        for member in self.semantics.members_of(&enclosing, &scope)? {
            if self.semantics.routine(member.declaration).is_some()
                && !self.is_hidden_member(member.declaration)
            {
                self.add_declaration(
                    member.declaration,
                    &member.environment,
                    rank::LOCAL + member.distance as i32,
                );
            }
        }
        Ok(())
    }

    fn procedure_kind_of(&self, token: TokenIndex) -> Option<ProcedureKind> {
        match self.context.kind_of(token) {
            TokenKind::Keyword(Keyword::Procedure) => Some(ProcedureKind::Procedure),
            TokenKind::Keyword(Keyword::Function) => Some(ProcedureKind::Function),
            TokenKind::Keyword(Keyword::Constructor) => Some(ProcedureKind::Constructor),
            TokenKind::Keyword(Keyword::Destructor) => Some(ProcedureKind::Destructor),
            TokenKind::Identifier if self.context.name_of(token) == "operator" => {
                Some(ProcedureKind::Operator)
            }
            _ => None,
        }
    }

    fn has_class_keyword_before(&self, keyword: TokenIndex) -> bool {
        keyword.0.checked_sub(1).is_some_and(|before| {
            self.context.kind_of(TokenIndex(before)) == TokenKind::Keyword(Keyword::Class)
        })
    }

    fn qualifier_class_before_dot(&self) -> Option<DeclarationId> {
        let dot = self.context.previous?;
        if self.context.kind_of(dot) != TokenKind::Dot {
            return None;
        }
        let class_token = TokenIndex(dot.0.checked_sub(1)?);
        let class_name = self.context.name_of(class_token);
        if class_name.is_empty() {
            return None;
        }
        self.context
            .tree
            .declarations
            .iter()
            .find(|(_, declaration)| {
                declaration.name == class_name
                    && matches!(declaration.kind, DeclarationKind::Type(_))
            })
            .map(|(id, _)| id)
    }

    fn own_method_names(&self, class_declaration: DeclarationRef) -> FxHashSet<Name> {
        let tree = self.semantics.tree_of(class_declaration);
        tree.declarations
            .iter()
            .filter(|(_, declaration)| {
                declaration.parent == Some(class_declaration.id)
                    && matches!(declaration.kind, DeclarationKind::Procedure(_))
            })
            .map(|(_, declaration)| declaration.name)
            .collect()
    }

    fn own_member_names(&self, class_declaration: DeclarationRef) -> FxHashSet<Name> {
        let tree = self.semantics.tree_of(class_declaration);
        tree.declarations
            .iter()
            .filter(|(_, declaration)| declaration.parent == Some(class_declaration.id))
            .map(|(_, declaration)| declaration.name)
            .collect()
    }

    fn render_override_header(
        &self,
        declaration: DeclarationRef,
        routine: &ProcedureDeclaration,
        environment: &Environment,
        include_keyword: bool,
        add_override: bool,
    ) -> String {
        let mut text = String::new();
        if include_keyword {
            if routine.is_class_member {
                text.push_str(&self.keyword_case.apply("class"));
                text.push(' ');
            }
            let keyword = match routine.kind {
                ProcedureKind::Procedure => "procedure",
                ProcedureKind::Function => "function",
                ProcedureKind::Constructor => "constructor",
                ProcedureKind::Destructor => "destructor",
                ProcedureKind::Operator => "operator",
            };
            text.push_str(&self.keyword_case.apply(keyword));
            text.push(' ');
        }
        text.push_str(&self.semantics.spelled_name(declaration));
        let _ = environment;
        text.push_str(&source_signature_tail(self.semantics, declaration, false));
        text.push(';');
        if add_override {
            text.push(' ');
            text.push_str(&self.keyword_case.apply("override"));
            text.push(';');
        }
        for directive in &routine.directives {
            let name = directive.name.as_str();
            if matches!(
                name,
                "overload" | "stdcall" | "cdecl" | "safecall" | "register" | "pascal" | "inline"
            ) {
                text.push(' ');
                text.push_str(&source_text(
                    self.semantics.tree_of(declaration),
                    directive.span,
                ));
                text.push(';');
            }
        }
        let _ = Place::Section;
        text
    }
}

fn source_signature_tail(
    semantics: &crate::semantics::Semantics,
    declaration: DeclarationRef,
    without_defaults: bool,
) -> String {
    let Some(found) = semantics.declaration(declaration) else {
        return String::new();
    };
    let DeclarationKind::Procedure(routine) = &found.kind else {
        return String::new();
    };
    let tree = semantics.tree_of(declaration);
    let mut tail = String::new();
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
            tail.push('<');
            tail.push_str(&parameters.join(", "));
            tail.push('>');
        }
    }
    if !routine.parameters.is_empty() {
        let parameters: Vec<String> = routine
            .parameters
            .iter()
            .filter_map(|parameter| tree.declarations.get(*parameter))
            .map(|parameter| {
                let rendered = source_text(tree, parameter.span);
                if without_defaults {
                    rendered
                        .split_once(" = ")
                        .map(|(head, _)| head.trim_end().to_owned())
                        .unwrap_or(rendered)
                } else {
                    rendered
                }
            })
            .collect();
        tail.push('(');
        tail.push_str(&parameters.join("; "));
        tail.push(')');
    }
    if let Some(result) = routine.result
        && let Some(node) = tree.types.get(result)
    {
        tail.push_str(": ");
        tail.push_str(&source_text(tree, node.span));
    }
    tail
}

fn is_overridable(routine: &ProcedureDeclaration) -> bool {
    routine.has_directive("virtual")
        || routine.has_directive("dynamic")
        || routine.has_directive("override")
        || routine.has_directive("abstract")
}
