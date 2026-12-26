//! Pascal text for declarations and types, for hovers, completion and generated code.

use super::{
    Semantics,
    resolution::Definition,
    types::{DeclarationRef, Environment, Parameter, Signature, Type, TypeRef},
};
use crate::syntax::{
    ParsedUnit,
    ast::{
        DeclarationKind, ExpressionId, ParameterModifier, ProcedureDeclaration, ProcedureKind,
        TypeKind,
    },
    token::{TokenIndex, TokenKind, TokenSpan},
};

/// Longer values and lists are cut.
const MAX_VALUE: usize = 80;
const MAX_DEFINITION: usize = 160;

impl Semantics<'_> {
    /// One line with the declaration as the source has it, such as
    /// `function TFoo.Bar(const A: string = ''): Integer; overload`. Bodies and members are left out.
    pub fn render_declaration(&self, declaration: DeclarationRef) -> String {
        let Some(found) = self.declaration(declaration) else {
            return String::new();
        };
        let tree = self.tree_of(declaration);
        let name = self.qualified_name(declaration);
        let class = |is_class_member: bool| if is_class_member { "class " } else { "" };
        match &found.kind {
            DeclarationKind::Procedure(procedure) => {
                self.render_routine(declaration, procedure, &name)
            }
            DeclarationKind::Type(ty) => {
                let definition = ty
                    .definition
                    .map(|definition| {
                        self.render_definition(TypeRef {
                            unit: declaration.unit,
                            id: definition,
                        })
                    })
                    .unwrap_or_default();
                let distinct = if ty.distinct { "type " } else { "" };
                let parameters = self.render_type_parameters(declaration);
                format!("type {name}{parameters} = {distinct}{definition}")
            }
            DeclarationKind::Constant(constant) => {
                let keyword = if constant.is_resource_string {
                    "resourcestring"
                } else {
                    "const"
                };
                let ty = constant
                    .ty
                    .and_then(|ty| tree.types.get(ty))
                    .map(|ty| format!(": {}", source_text(tree, ty.span)))
                    .unwrap_or_default();
                let value = self.render_value(tree, constant.value);
                format!(
                    "{}{keyword} {name}{ty}{value}",
                    class(constant.is_class_member)
                )
            }
            DeclarationKind::Variable(variable) => {
                use crate::syntax::ast::VariableKind;
                let keyword = match variable.kind {
                    VariableKind::ThreadVariable => "threadvar",
                    VariableKind::ClassVariable => "class var",
                    VariableKind::InlineConstant => "const",
                    _ => "var",
                };
                let ty = self.render_type_of(declaration, variable.ty.is_some());
                let value = self.render_value(tree, variable.value);
                format!("{keyword} {name}: {ty}{value}")
            }
            DeclarationKind::Parameter(parameter) => {
                let modifier = modifier_text(parameter.modifier);
                let ty = match parameter.ty {
                    Some(_) => format!(": {}", self.render_type_of(declaration, true)),
                    None => String::new(),
                };
                let value = self.render_value(tree, parameter.default);
                format!("{modifier}{name}{ty}{value}")
            }
            DeclarationKind::EnumerationValue { value } => {
                let ty = self.render_type(&self.declared_type(declaration));
                let value = self.render_value(tree, *value);
                format!("const {name}: {ty}{value}")
            }
            DeclarationKind::Property(property) => {
                let (full, environment) = self.full_property(declaration);
                let parameters = match self.declaration(full).map(|full| &full.kind) {
                    Some(DeclarationKind::Property(full_property))
                        if !full_property.parameters.is_empty() =>
                    {
                        let mut parameters = Vec::new();
                        for id in &full_property.parameters {
                            let parameter = DeclarationRef::new(full.unit, *id);
                            parameters.push(self.render_declaration(parameter));
                        }
                        format!("[{}]", parameters.join("; "))
                    }
                    _ => String::new(),
                };
                let ty = if full == declaration {
                    self.render_type_of(declaration, true)
                } else {
                    self.render_type(&self.declared_type(full).substitute(&environment))
                };
                format!(
                    "{}property {name}{parameters}: {ty}",
                    class(property.is_class_member)
                )
            }
            DeclarationKind::TypeParameter(_) => source_text(tree, found.span),
            DeclarationKind::Label => format!("label {name}"),
        }
    }

    pub fn render_definition_of(&self, definition: Definition) -> String {
        match definition {
            Definition::Declaration(declaration) => self.render_declaration(declaration),
            Definition::Unit(unit) => format!("unit {}", self.workspace().unit_name(unit)),
            Definition::Builtin(builtin) => builtin.render(),
            Definition::Result(routine) => {
                let ty = self.signature(routine).result.clone().unwrap_or_default();
                format!("var Result: {}", self.render_type(&ty))
            }
            Definition::SelfInstance(ty) => {
                format!("var Self: {}", self.qualified_name(ty))
            }
        }
    }

    /// The name as it was spelled in the declaration.
    pub fn spelled_name(&self, declaration: DeclarationRef) -> String {
        match self.declaration(declaration) {
            Some(found) => self
                .tree_of(declaration)
                .token_text(found.name_token)
                .trim_start_matches('&')
                .to_owned(),
            None => String::new(),
        }
    }

    /// The name with those of the types around it: `TFoo.TBar.Baz`.
    pub fn qualified_name(&self, declaration: DeclarationRef) -> String {
        let mut names = vec![self.spelled_name(declaration)];
        let is_part = self.declaration(declaration).is_some_and(|found| {
            matches!(
                found.kind,
                DeclarationKind::Parameter(_)
                    | DeclarationKind::TypeParameter(_)
                    | DeclarationKind::EnumerationValue { .. }
            )
        });
        if !is_part {
            let mut current = self.owner_of_routine(declaration).or_else(|| {
                self.parent(declaration)
                    .filter(|parent| self.is_structure(*parent))
            });
            while let Some(owner) = current
                && names.len() < 16
            {
                names.push(self.spelled_name(owner));
                current = self
                    .parent(owner)
                    .filter(|parent| self.is_structure(*parent));
            }
        }
        names.reverse();
        names.join(".")
    }

    fn render_type_parameters(&self, declaration: DeclarationRef) -> String {
        let names: Vec<String> = self
            .type_parameters(declaration)
            .iter()
            .map(|id| self.spelled_name(DeclarationRef::new(declaration.unit, *id)))
            .collect();
        if names.is_empty() {
            String::new()
        } else {
            format!("<{}>", names.join(", "))
        }
    }

    fn render_routine(
        &self,
        declaration: DeclarationRef,
        routine: &ProcedureDeclaration,
        name: &str,
    ) -> String {
        let tree = self.tree_of(declaration);
        let class = if routine.is_class_member {
            "class "
        } else {
            ""
        };
        let keyword = routine_keyword(routine);
        // Parameters without a type take the one of the next name, so the header is taken as it is.
        let start = self
            .declaration(declaration)
            .map_or(TokenIndex(0), |found| TokenIndex(found.name_token.0 + 1));
        let end = routine
            .directives
            .first()
            .map_or(routine.header_end, |directive| directive.span.start);
        let header = source_text(tree, TokenSpan::new(start, end));
        let header = header.trim_end_matches([';', ' ']);
        let separator = if header.starts_with(['(', ':', ';', '<']) || header.is_empty() {
            ""
        } else {
            " "
        };
        let name = if name.is_empty() {
            String::new()
        } else {
            format!(" {name}")
        };
        let mut text = format!("{class}{keyword}{name}{separator}{header}");
        for directive in &routine.directives {
            let directive = source_text(tree, directive.span);
            text.push_str("; ");
            text.push_str(directive.trim_end_matches([';', ' ']));
        }
        text
    }

    fn render_type_of(&self, declaration: DeclarationRef, is_written: bool) -> String {
        let node = self
            .definition_node(declaration)
            .filter(|_| is_written)
            .map(|node| self.render_definition(node));
        node.unwrap_or_else(|| self.render_type(&self.declared_type(declaration)))
    }

    /// The text of a type definition without the members of classes and records.
    fn render_definition(&self, ty: TypeRef) -> String {
        let Some(node) = self.type_node(ty) else {
            return String::new();
        };
        let tree = if ty.id.0 as usize >= self.interface(ty.unit).names.type_count {
            self.tree(ty.unit)
        } else {
            self.interface_tree(ty.unit)
        };
        let TypeKind::Structure(structure) = &node.kind else {
            return shortened(source_text(tree, node.span), MAX_DEFINITION);
        };
        // From `class` to the closing parenthesis of the ancestors, or to `helper for TFoo`.
        let end = structure
            .ancestors
            .iter()
            .chain(&structure.helper_for)
            .filter_map(|ancestor| tree.types.get(*ancestor))
            .map(|ancestor| ancestor.span.end)
            .max();
        let end = match end {
            Some(end) => {
                let is_closed = tree
                    .token(end)
                    .is_some_and(|token| token.kind == TokenKind::RightParen);
                TokenIndex(end.0 + u32::from(is_closed))
            }
            None => {
                let mut end = TokenIndex(node.span.start.0 + 1);
                while end < node.span.end
                    && tree.token(end).is_some_and(|token| {
                        ["helper", "sealed", "abstract", "record", "packed"]
                            .iter()
                            .any(|word| token.name == *word)
                    })
                {
                    end.0 += 1;
                }
                end
            }
        };
        source_text(tree, TokenSpan::new(node.span.start, end))
    }

    fn render_value(&self, tree: &ParsedUnit, value: Option<ExpressionId>) -> String {
        value
            .and_then(|value| tree.expressions.get(value))
            .map(|value| format!(" = {}", shortened(source_text(tree, value.span), MAX_VALUE)))
            .unwrap_or_default()
    }

    /// A type as it would be written, with the arguments of generics. Types without a name are shown
    /// as their definition.
    pub fn render_type(&self, ty: &Type) -> String {
        self.render_type_within(ty, 0)
    }

    fn render_type_within(&self, ty: &Type, depth: usize) -> String {
        if depth > 8 {
            return "...".to_owned();
        }
        let render = |ty: &Type| self.render_type_within(ty, depth + 1);
        match ty {
            Type::Unknown => "unknown type".to_owned(),
            Type::Nothing => "no value".to_owned(),
            Type::Nil => "nil".to_owned(),
            Type::Untyped => "untyped".to_owned(),
            Type::Primitive(primitive) => primitive.name().to_owned(),
            Type::Declared(declaration, environment) => {
                self.render_instance(*declaration, environment, depth)
            }
            Type::Parameter(declaration) => self.spelled_name(*declaration),
            Type::Anonymous(node, ..) => self.render_definition(*node),
            Type::Subrange(node, _) => self.render_definition(*node),
            Type::Pointer(target) => match &**target {
                Type::Untyped => "Pointer".to_owned(),
                target => format!("^{}", render(target)),
            },
            Type::ClassReference(target) => format!("class of {}", render(target)),
            Type::Set(element) if element.is_unknown() => "set".to_owned(),
            Type::Set(element) => format!("set of {}", render(element)),
            Type::Array(array) => {
                let indexes: Vec<String> = array.indexes.iter().map(render).collect();
                let indexes = if indexes.is_empty() {
                    String::new()
                } else {
                    format!("[{}]", indexes.join(", "))
                };
                format!("array{indexes} of {}", render(&array.element))
            }
            Type::ArrayOfConst => "array of const".to_owned(),
            Type::File(None) => "file".to_owned(),
            Type::File(Some(element)) => format!("file of {}", render(element)),
            Type::Procedure(signature) => self.render_procedural_type(signature, depth),
            Type::Constant(value) => {
                let tree = self.tree(value.unit);
                tree.expressions
                    .get(value.expression)
                    .map(|value| source_text(tree, value.span))
                    .unwrap_or_default()
            }
        }
    }

    fn render_instance(
        &self,
        declaration: DeclarationRef,
        environment: &Environment,
        depth: usize,
    ) -> String {
        let mut parts = Vec::new();
        let mut current = Some(declaration);
        while let Some(declaration) = current
            && parts.len() < 16
        {
            let arguments: Vec<String> = self
                .type_parameters(declaration)
                .iter()
                .map(|id| {
                    let parameter = DeclarationRef::new(declaration.unit, *id);
                    match environment.get(parameter) {
                        Some(ty) => self.render_type_within(ty, depth + 1),
                        None => self.spelled_name(parameter),
                    }
                })
                .collect();
            let name = self.spelled_name(declaration);
            parts.push(if arguments.is_empty() {
                name
            } else {
                format!("{name}<{}>", arguments.join(", "))
            });
            current = self
                .parent(declaration)
                .filter(|parent| self.is_structure(*parent));
        }
        parts.reverse();
        parts.join(".")
    }

    fn render_procedural_type(&self, signature: &Signature, depth: usize) -> String {
        let reference = if signature.is_reference {
            "reference to "
        } else {
            ""
        };
        let keyword = match &signature.result {
            Some(_) => "function",
            None => "procedure",
        };
        let parameters = self.render_parameters(signature, depth + 1);
        let result = match &signature.result {
            Some(result) => format!(": {}", self.render_type_within(result, depth + 1)),
            None => String::new(),
        };
        let method = if signature.is_method && !signature.is_reference {
            " of object"
        } else {
            ""
        };
        format!("{reference}{keyword}{parameters}{result}{method}")
    }

    fn render_parameters(&self, signature: &Signature, depth: usize) -> String {
        if signature.parameters.is_empty() {
            return String::new();
        }
        let parameters: Vec<String> = signature
            .parameters
            .iter()
            .map(|parameter| self.render_parameter_within(parameter, depth))
            .collect();
        format!("({})", parameters.join("; "))
    }

    /// `const Name: string = ''`, with the types the generic parameters stand for.
    pub fn render_parameter(&self, parameter: &Parameter) -> String {
        self.render_parameter_within(parameter, 0)
    }

    fn render_parameter_within(&self, parameter: &Parameter, depth: usize) -> String {
        let modifier = modifier_text(parameter.modifier);
        let name = self.spelled_name(parameter.declaration);
        let ty = match &parameter.ty {
            Type::Untyped => String::new(),
            ty => format!(": {}", self.render_type_within(ty, depth + 1)),
        };
        let default = match self
            .declaration(parameter.declaration)
            .map(|found| &found.kind)
        {
            Some(DeclarationKind::Parameter(found)) => {
                self.render_value(self.tree_of(parameter.declaration), found.default)
            }
            _ => String::new(),
        };
        format!("{modifier}{name}{ty}{default}")
    }

    /// The header of a routine in one of its instances: `function Map<T>(Item: Integer): string`.
    pub fn render_signature(&self, signature: &Signature) -> String {
        let Some(declaration) = signature.routine else {
            return self.render_procedural_type(signature, 0);
        };
        let Some(routine) = self.routine(declaration) else {
            return String::new();
        };
        let class = if routine.is_class_member {
            "class "
        } else {
            ""
        };
        let keyword = routine_keyword(routine);
        let name = self.qualified_name(declaration);
        let type_parameters = self.render_type_parameters(declaration);
        let parameters = self.render_parameters(signature, 0);
        let result = match &signature.result {
            Some(result) if !signature.is_constructor => format!(": {}", self.render_type(result)),
            _ => String::new(),
        };
        format!("{class}{keyword} {name}{type_parameters}{parameters}{result}")
    }

    /// The type parameters, arguments and result of a routine, without its keyword or name.
    pub fn render_signature_tail(&self, signature: &Signature) -> String {
        let Some(declaration) = signature.routine else {
            return self.render_procedural_type(signature, 0);
        };
        let type_parameters = self.render_type_parameters(declaration);
        let parameters = self.render_parameters(signature, 0);
        let result = match &signature.result {
            Some(result) if !signature.is_constructor => format!(": {}", self.render_type(result)),
            _ => String::new(),
        };
        format!("{type_parameters}{parameters}{result}")
    }
}

fn routine_keyword(routine: &ProcedureDeclaration) -> &'static str {
    match routine.kind {
        ProcedureKind::Procedure => "procedure",
        ProcedureKind::Function => "function",
        ProcedureKind::Constructor => "constructor",
        ProcedureKind::Destructor => "destructor",
        ProcedureKind::Operator => "operator",
    }
}

fn modifier_text(modifier: ParameterModifier) -> &'static str {
    match modifier {
        ParameterModifier::Value => "",
        ParameterModifier::Const => "const ",
        ParameterModifier::Var => "var ",
        ParameterModifier::Out => "out ",
        ParameterModifier::ConstRef => "constref ",
    }
}

fn shortened(text: String, length: usize) -> String {
    match text.char_indices().nth(length) {
        Some((end, _)) => format!("{}...", text.get(..end).unwrap_or_default()),
        None => text,
    }
}

/// The tokens of a span on one line with the usual blanks between them and without comments.
pub fn source_text(tree: &ParsedUnit, span: TokenSpan) -> String {
    let mut text = String::new();
    let mut previous: Option<(TokenKind, (u16, u32))> = None;
    let mut is_sign = false;
    for index in span.start.0..span.end.0 {
        let Some(token) = tree.token(TokenIndex(index)) else {
            break;
        };
        let position = (token.file.0, token.start);
        // All tokens of a macro are where its name stands.
        if previous.is_some_and(|(_, known)| known == position) {
            continue;
        }
        let spelling = tree.token_text(TokenIndex(index));
        if let Some((previous, _)) = previous
            && !is_sign
            && needs_blank(previous, token.kind)
        {
            text.push(' ');
        }
        // The sign of a number belongs to it, unlike the operator between two operands.
        is_sign = matches!(token.kind, TokenKind::Minus | TokenKind::Plus)
            && previous.is_none_or(|(previous, _)| !ends_operand(previous));
        text.push_str(spelling);
        previous = Some((token.kind, position));
    }
    text
}

fn ends_operand(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Identifier
            | TokenKind::Integer
            | TokenKind::Float
            | TokenKind::String
            | TokenKind::RightParen
            | TokenKind::RightBracket
            | TokenKind::Caret
    )
}

fn needs_blank(previous: TokenKind, next: TokenKind) -> bool {
    use TokenKind as Kind;
    let is_word = |kind| {
        matches!(
            kind,
            Kind::Identifier | Kind::Keyword(_) | Kind::Integer | Kind::Float | Kind::String
        )
    };
    match (previous, next) {
        (Kind::LeftParen | Kind::LeftBracket | Kind::Dot | Kind::DotDot | Kind::At, _) => false,
        (_, Kind::Comma | Kind::Semicolon | Kind::Colon | Kind::Dot | Kind::DotDot) => false,
        (_, Kind::RightParen | Kind::RightBracket) => false,
        (Kind::Comma | Kind::Semicolon | Kind::Colon, _) => true,
        // `^TFoo`, `Foo^`, `TFoo<T>`
        (Kind::Caret, next) => {
            !matches!(next, Kind::Identifier | Kind::Keyword(_)) && is_word(next)
        }
        (previous, Kind::Caret) => !ends_operand(previous),
        (Kind::Less, _) | (_, Kind::Less | Kind::Greater) => false,
        (Kind::Greater, next) => is_word(next),
        (Kind::Keyword(keyword), Kind::LeftParen) => {
            use crate::syntax::token::Keyword;
            matches!(
                keyword,
                Keyword::Of
                    | Keyword::In
                    | Keyword::Not
                    | Keyword::And
                    | Keyword::Or
                    | Keyword::Xor
                    | Keyword::Div
                    | Keyword::Mod
                    | Keyword::Shl
                    | Keyword::Shr
            )
        }
        (previous, Kind::LeftParen | Kind::LeftBracket) => {
            !(is_word(previous)
                || matches!(
                    previous,
                    Kind::RightParen | Kind::RightBracket | Kind::Greater
                ))
        }
        _ => true,
    }
}
