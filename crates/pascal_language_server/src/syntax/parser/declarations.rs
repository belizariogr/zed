use super::{
    super::{
        ast::{
            Body, CompilerMode, ConstantDeclaration, DeclarationId, DeclarationKind, ExpressionId,
            ExpressionKind, List, ModeSwitches, NameSegment, ParameterDeclaration,
            ParameterModifier, ProcedureDeclaration, ProcedureDirective, ProcedureKind,
            PropertyDeclaration, Section, StatementKind, TypeDeclaration, TypeId, TypeKind,
            TypeParameter, UsesKind, VariableDeclaration, VariableKind,
        },
        name::{Name, names},
        token::{Keyword, TokenIndex, TokenKind},
    },
    MAX_LOOKAHEAD, Parser, Scope,
};

/// What the semicolon-separated words behind a declaration belong to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectiveOwner {
    Procedure(Scope),
    /// `TFoo = procedure; stdcall;`
    ProcedureType,
    Variable(Scope),
}

impl Parser {
    /// Parses declarations until something else follows.
    pub(super) fn declaration_list(&mut self, scope: Scope, section: &mut Section) {
        loop {
            let before = self.position;
            self.synchronized();
            let start = self.position;
            let attributes = self.attributes();
            match self.kind {
                TokenKind::Keyword(keyword) => match keyword {
                    Keyword::Type => self.type_section(scope, &mut section.declarations),
                    Keyword::Const | Keyword::ResourceString => {
                        self.constant_section(scope, &mut section.declarations)
                    }
                    Keyword::Var | Keyword::ThreadVar => {
                        self.variable_section(start, attributes, scope, &mut section.declarations)
                    }
                    Keyword::Label => self.label_section(&mut section.declarations),
                    Keyword::Property => {
                        self.unit_properties(start, attributes, &mut section.declarations)
                    }
                    Keyword::Procedure
                    | Keyword::Function
                    | Keyword::Constructor
                    | Keyword::Destructor
                    | Keyword::Class => {
                        if scope == Scope::Local && self.ends_local_declarations()
                            || scope == Scope::Interface && self.at_unmarked_implementation()
                        {
                            return;
                        }
                        if keyword == Keyword::Class && !self.at_class_member_procedure() {
                            self.error_expected("PROCEDURE");
                            self.bump();
                            self.skip_to_declaration();
                            continue;
                        }
                        let declaration = self.procedure_declaration(start, attributes, scope);
                        section.declarations.push(declaration);
                    }
                    Keyword::Uses if scope != Scope::Local => {
                        let clause = self.uses_clause(UsesKind::Uses);
                        section.uses.push(clause);
                    }
                    Keyword::Exports if scope != Scope::Local => self.exports_clause(section),
                    _ => return,
                },
                TokenKind::Semicolon => {
                    self.error_expected(match scope {
                        Scope::Interface => "IMPLEMENTATION",
                        _ => "BEGIN",
                    });
                    self.bump();
                }
                TokenKind::Identifier => {
                    let is_procedure = (self.at_word(names::GENERIC)
                        && matches!(
                            self.next_kind(),
                            TokenKind::Keyword(
                                Keyword::Procedure | Keyword::Function | Keyword::Class
                            )
                        ))
                        || self.at_operator_declaration();
                    if is_procedure {
                        if scope == Scope::Local && self.ends_local_declarations() {
                            return;
                        }
                        let declaration = self.procedure_declaration(start, attributes, scope);
                        section.declarations.push(declaration);
                    } else if self.at_word(names::REQUIRES)
                        && self.next_kind() == TokenKind::Identifier
                    {
                        let clause = self.uses_clause(UsesKind::Requires);
                        section.uses.push(clause);
                    } else if self.at_word(names::CONTAINS)
                        && self.next_kind() == TokenKind::Identifier
                    {
                        let clause = self.uses_clause(UsesKind::Contains);
                        section.uses.push(clause);
                    } else if scope == Scope::Fragment {
                        if !self.sectionless_declaration(start, attributes, section) {
                            return;
                        }
                    } else {
                        return;
                    }
                }
                _ => return,
            }
            if self.position == before {
                return;
            }
        }
    }

    /// Declarations in an include file whose section keyword is in the including file, or after an
    /// error in the middle of a section.
    pub(super) fn sectionless_declaration(
        &mut self,
        start: usize,
        attributes: List<ExpressionId>,
        section: &mut Section,
    ) -> bool {
        let output = &mut section.declarations;
        match self.next_kind() {
            TokenKind::Equal => {
                let is_type = matches!(
                    self.kind_at(self.position + 2),
                    TokenKind::Caret
                        | TokenKind::Keyword(
                            Keyword::Class
                                | Keyword::Record
                                | Keyword::Object
                                | Keyword::Interface
                                | Keyword::DispInterface
                                | Keyword::Packed
                                | Keyword::Array
                                | Keyword::Set
                                | Keyword::Procedure
                                | Keyword::Function
                                | Keyword::Type
                                | Keyword::File
                        )
                ) || (self.kind_at(self.position + 2) == TokenKind::LeftParen
                    && self.kind_at(self.position + 3) == TokenKind::Identifier
                    && self.kind_at(self.position + 4) == TokenKind::Comma);
                if is_type {
                    self.type_declaration(start, attributes, output);
                } else {
                    self.constant_declaration(Scope::Fragment, false, false, output);
                }
            }
            TokenKind::Less if self.looks_like_type_arguments(self.position + 1, true) => {
                self.type_declaration(start, attributes, output);
            }
            TokenKind::Colon | TokenKind::Comma => {
                self.variable_declaration(
                    start,
                    attributes,
                    Scope::Fragment,
                    VariableKind::Variable,
                    output,
                );
            }
            _ => {
                let name = self.name_at(self.position);
                let is_visibility = matches!(
                    name,
                    names::PRIVATE
                        | names::PROTECTED
                        | names::PUBLIC
                        | names::PUBLISHED
                        | names::STRICT
                );
                if !is_visibility || self.next_kind() == TokenKind::LeftParen {
                    return false;
                }
                self.bump();
            }
        }
        true
    }

    /// Whether the content of a fragment continues with a statement rather than a declaration.
    pub(super) fn at_fragment_statement(&self) -> bool {
        match self.kind {
            TokenKind::Keyword(
                Keyword::Begin
                | Keyword::Asm
                | Keyword::If
                | Keyword::Case
                | Keyword::While
                | Keyword::Repeat
                | Keyword::For
                | Keyword::With
                | Keyword::Try
                | Keyword::Raise
                | Keyword::Goto
                | Keyword::Inherited,
            )
            | TokenKind::LeftParen
            | TokenKind::At => true,
            TokenKind::Identifier => matches!(
                self.next_kind(),
                TokenKind::Assign
                    | TokenKind::PlusAssign
                    | TokenKind::MinusAssign
                    | TokenKind::StarAssign
                    | TokenKind::SlashAssign
                    | TokenKind::Dot
                    | TokenKind::LeftParen
                    | TokenKind::LeftBracket
                    | TokenKind::Caret
                    | TokenKind::Semicolon
            ),
            _ => false,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Synchronization
    // -----------------------------------------------------------------------------------------

    /// The semicolon at the end of a declaration. When it is missing, skips to where the next
    /// declaration can start.
    pub(super) fn expect_semicolon(&mut self) {
        if self.eat(TokenKind::Semicolon) {
            return;
        }
        self.error_expected(";");
        // The name of the next declaration alone on its line.
        let is_name = self.kind == TokenKind::Identifier
            && self.is_next_line_item(self.position)
            && self.is_first_on_line(self.position + 1);
        if !is_name && !self.at_declaration_boundary() {
            self.bump();
            self.skip_to_declaration();
        }
    }

    /// Moves behind the next semicolon, or to the token which starts the next declaration.
    pub(super) fn skip_to_declaration(&mut self) {
        while !self.at_declaration_boundary() {
            if self.eat(TokenKind::Semicolon) {
                return;
            }
            self.bump();
        }
    }

    fn at_declaration_boundary(&self) -> bool {
        match self.kind {
            TokenKind::EndOfFile => true,
            TokenKind::Keyword(keyword) => match keyword {
                Keyword::Type
                | Keyword::Const
                | Keyword::Var
                | Keyword::ThreadVar
                | Keyword::ResourceString
                | Keyword::Label
                | Keyword::Procedure
                | Keyword::Function
                | Keyword::Constructor
                | Keyword::Destructor
                | Keyword::Property
                | Keyword::Uses
                | Keyword::Exports
                | Keyword::Implementation
                | Keyword::Initialization
                | Keyword::Finalization
                | Keyword::Begin
                | Keyword::Asm
                | Keyword::End => true,
                Keyword::Class | Keyword::Interface => self.is_first_on_line(self.position),
                _ => false,
            },
            TokenKind::Identifier => {
                matches!(
                    self.next_kind(),
                    TokenKind::Equal | TokenKind::Colon | TokenKind::Comma | TokenKind::Less
                ) && self.is_first_on_line(self.position)
                    || self.at_visibility().is_some() && self.is_first_on_line(self.position)
            }
            TokenKind::LeftBracket => self.is_first_on_line(self.position),
            _ => false,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Attributes and hints
    // -----------------------------------------------------------------------------------------

    /// `[Weak] [Column('ID', True)]`
    pub(super) fn attributes(&mut self) -> List<ExpressionId> {
        if self.kind != TokenKind::LeftBracket {
            return List::default();
        }
        let mut attributes = Vec::new();
        while self.eat(TokenKind::LeftBracket) {
            loop {
                if matches!(
                    self.kind,
                    TokenKind::RightBracket | TokenKind::Semicolon | TokenKind::EndOfFile
                ) {
                    break;
                }
                let before = self.position;
                attributes.push(self.expression());
                if self.kind == TokenKind::Colon && self.next_kind() == TokenKind::Identifier {
                    // `[assembly: Foo]`
                    self.bump();
                    attributes.push(self.expression());
                }
                if !self.eat(TokenKind::Comma) || self.position == before {
                    break;
                }
            }
            if !self.expect(TokenKind::RightBracket) {
                break;
            }
        }
        attributes.into()
    }

    fn is_hint(&self, position: usize) -> bool {
        match self.kind_at(position) {
            TokenKind::Identifier => matches!(
                self.name_at(position),
                names::DEPRECATED | names::PLATFORM | names::EXPERIMENTAL | names::UNIMPLEMENTED
            ),
            TokenKind::Keyword(Keyword::Library) => true,
            _ => false,
        }
    }

    /// `deprecated 'Use Bar' platform`
    pub(super) fn hint_directives(&mut self) -> Vec<ProcedureDirective> {
        let mut hints = Vec::new();
        while self.is_hint(self.position) {
            hints.push(self.hint_directive());
        }
        hints
    }

    fn hint_directive(&mut self) -> ProcedureDirective {
        let start = self.position;
        let name = self.name_at(start);
        self.bump();
        let mut arguments = Vec::new();
        if name == names::DEPRECATED && self.kind == TokenKind::String {
            arguments.push(self.expression());
        }
        self.directive_from(start, name, arguments)
    }

    fn directive_from(
        &self,
        start: usize,
        name: Name,
        arguments: Vec<ExpressionId>,
    ) -> ProcedureDirective {
        ProcedureDirective {
            name,
            span: self.span_from(start),
            arguments: arguments.into(),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Types
    // -----------------------------------------------------------------------------------------

    fn type_section(&mut self, scope: Scope, output: &mut Vec<DeclarationId>) {
        self.bump();
        let mut is_empty = true;
        loop {
            let start = self.position;
            let has_attributes = self.kind == TokenKind::LeftBracket;
            let checkpoint = has_attributes.then(|| self.checkpoint());
            let attributes = self.attributes();
            if !self.at_section_item(scope) || self.at_statement_after_declarations() {
                if let Some(checkpoint) = checkpoint {
                    // They belong to the procedure behind the section.
                    self.rewind(&checkpoint);
                }
                break;
            }
            is_empty = false;
            self.type_declaration(start, attributes, output);
        }
        if is_empty {
            self.error_expected("identifier");
        }
    }

    /// Whether a `type`, `const` or `var` section goes on at the current token.
    fn at_section_item(&self, scope: Scope) -> bool {
        if self.kind != TokenKind::Identifier {
            return false;
        }
        if self.at_word(names::GENERIC) {
            return !matches!(
                self.next_kind(),
                TokenKind::Keyword(Keyword::Procedure | Keyword::Function | Keyword::Class)
            );
        }
        if scope == Scope::Fragment
            && !matches!(
                self.next_kind(),
                TokenKind::Equal | TokenKind::Colon | TokenKind::Comma | TokenKind::Less
            )
        {
            return false;
        }
        !(scope != Scope::Local && self.at_operator_declaration())
    }

    /// `Foo.Bar := 1` or `Foo(1)` behind declarations is a statement whose `begin` is missing.
    fn at_statement_after_declarations(&self) -> bool {
        matches!(
            self.next_kind(),
            TokenKind::Assign | TokenKind::Dot | TokenKind::LeftParen
        ) && self.is_first_on_line(self.position)
    }

    /// `operator` starts a declaration unless it is the name of something in Delphi code.
    pub(super) fn at_operator_declaration(&self) -> bool {
        self.at_word(names::OPERATOR)
            && match self.next_kind() {
                TokenKind::Colon | TokenKind::Comma => false,
                TokenKind::Equal => {
                    !self.is_delphi_mode(self.position)
                        && self.kind_at(self.position + 2) == TokenKind::LeftParen
                }
                _ => true,
            }
    }

    pub(super) fn is_delphi_mode(&self, position: usize) -> bool {
        matches!(
            self.switches_at(position).mode,
            CompilerMode::Delphi | CompilerMode::DelphiUnicode
        )
    }

    /// `[generic] TFoo<T> = [type] definition;`
    pub(super) fn type_declaration(
        &mut self,
        start: usize,
        attributes: List<ExpressionId>,
        output: &mut Vec<DeclarationId>,
    ) {
        self.synchronized();
        if self.at_word(names::GENERIC) && self.next_kind() == TokenKind::Identifier {
            self.bump();
        }
        let Some((name, name_token)) = self.expect_identifier() else {
            return;
        };
        let kind = DeclarationKind::Type(TypeDeclaration {
            type_parameters: List::default(),
            definition: None,
            distinct: false,
        });
        let id = self.push_declaration(start, name, name_token, kind);
        output.push(id);
        let (declaration, hints) = self.with_parent(id, |this| {
            let type_parameters = this.type_parameters();
            let mut declaration = TypeDeclaration {
                type_parameters,
                definition: None,
                distinct: false,
            };
            if !this.expect(TokenKind::Equal) {
                if !this.at_declaration_boundary() {
                    this.skip_to_declaration();
                }
                return (declaration, List::default());
            }
            let is_next_type = this.kind == TokenKind::Identifier
                && this.next_kind() == TokenKind::Equal
                && this.is_first_on_line(this.position);
            if is_next_type || this.at_unfinished_declaration() {
                this.error_expected("identifier");
                return (declaration, List::default());
            }
            if this.at_keyword(Keyword::Type) && !this.at_helper(this.position + 1) {
                this.bump();
                declaration.distinct = true;
            }
            let definition = this.type_expression();
            declaration.definition = Some(definition);
            let mut hints = Vec::new();
            let is_procedure = this.procedure_type_directives(definition, &mut hints);
            hints.append(&mut this.hint_directives());
            this.expect_semicolon();
            if is_procedure && this.is_hint(this.position) && this.next_kind() != TokenKind::Equal {
                // `TFoo = procedure of object; deprecated;`
                hints.append(&mut this.hint_directives());
                this.expect_semicolon();
            }
            let is_memory_model =
                matches!(
                    this.name_at(this.position),
                    names::FAR | names::NEAR | names::HUGE
                ) && matches!(this.next_kind(), TokenKind::Semicolon | TokenKind::String);
            if is_memory_model {
                // `PFarByte = ^Byte; far;` and `PCode = ^Byte; near 'CS';` for 16 bit targets.
                this.bump();
                this.eat(TokenKind::String);
                this.expect_semicolon();
            }
            (declaration, List::from(hints))
        });
        self.finish_declaration(id, DeclarationKind::Type(declaration), attributes, hints);
    }

    /// The part behind `=` or `:` is missing and the next declaration follows on another line.
    pub(super) fn at_unfinished_declaration(&self) -> bool {
        match self.kind {
            TokenKind::Identifier => {
                matches!(
                    self.next_kind(),
                    TokenKind::Equal | TokenKind::Colon | TokenKind::Comma
                ) && self.is_next_line_item(self.position)
            }
            TokenKind::EndOfFile => true,
            TokenKind::Keyword(
                Keyword::Const
                | Keyword::Var
                | Keyword::ThreadVar
                | Keyword::ResourceString
                | Keyword::Implementation
                | Keyword::Begin
                | Keyword::End
                | Keyword::Uses,
            ) => true,
            TokenKind::Keyword(Keyword::Procedure | Keyword::Function | Keyword::Type) => {
                self.is_first_on_line(self.position)
                    && self.next_kind() == TokenKind::Identifier
                    && !self.at_helper(self.position + 1)
            }
            TokenKind::Keyword(Keyword::Class) => {
                let starts_type = self.position > 0
                    && matches!(
                        self.kind_at(self.position - 1),
                        TokenKind::Equal | TokenKind::Keyword(Keyword::Type)
                    );
                !starts_type
                    && (self.at_class_member_procedure()
                        || matches!(
                            self.next_kind(),
                            TokenKind::Keyword(Keyword::Property | Keyword::Var | Keyword::Const)
                        ))
                    && self.is_next_line_item(self.position)
            }
            TokenKind::Keyword(Keyword::Constructor | Keyword::Destructor | Keyword::Property) => {
                self.is_first_on_line(self.position)
            }
            _ => false,
        }
    }

    /// Like [`Self::at_unfinished_declaration`], in places where valid code can look the same.
    fn at_next_item(&self) -> bool {
        self.indentation_recovery && self.at_unfinished_declaration()
    }

    /// The token starts a line which is not a continuation of the previous token's line:
    ///
    /// ```pascal
    /// LongName:
    ///   Integer = 5;   // goes on
    /// LongName:
    /// Other: Integer;  // does not
    /// ```
    pub(super) fn is_next_line_item(&self, position: usize) -> bool {
        let column = self.line_indentation(position.saturating_sub(1));
        self.is_outdented(position, column)
    }

    /// `<T, U: class, constructor; const N: Integer>`
    fn type_parameters(&mut self) -> List<DeclarationId> {
        if !self.eat(TokenKind::Less) {
            return List::default();
        }
        let mut parameters = Vec::new();
        loop {
            let start = self.position;
            if self.at_next_item() {
                break;
            }
            let attributes = self.attributes();
            let is_constant = self.eat_keyword(Keyword::Const);
            let first = parameters.len();
            loop {
                let name_start = self.position;
                let Some((name, name_token)) = self.expect_identifier() else {
                    break;
                };
                let kind = DeclarationKind::TypeParameter(TypeParameter::default());
                let start = if parameters.len() == first {
                    start
                } else {
                    name_start
                };
                parameters.push(self.push_declaration(start, name, name_token, kind));
                if self.kind == TokenKind::Comma && self.next_kind() == TokenKind::Identifier {
                    self.bump();
                } else {
                    break;
                }
            }
            let mut parameter = TypeParameter::default();
            if self.eat(TokenKind::Colon) {
                if is_constant {
                    parameter.constant_type = Some(self.type_expression());
                } else {
                    let mut constraints = Vec::new();
                    loop {
                        match self.kind {
                            TokenKind::Keyword(Keyword::Class) => {
                                self.bump();
                                parameter.is_class = true;
                            }
                            TokenKind::Keyword(Keyword::Record) => {
                                self.bump();
                                parameter.is_record = true;
                            }
                            TokenKind::Keyword(Keyword::Constructor) => {
                                self.bump();
                                parameter.has_constructor = true;
                            }
                            TokenKind::Keyword(Keyword::Interface) => {
                                self.bump();
                                parameter.is_interface = true;
                            }
                            // The switch tells Delphi from Free Pascal, where it names a type.
                            _ if self.at_word(names::UNMANAGED)
                                && self.allows_inline_declarations() =>
                            {
                                self.bump();
                                parameter.is_unmanaged = true;
                            }
                            _ => constraints.push(self.type_expression()),
                        }
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    parameter.constraints = constraints.into();
                }
            }
            for id in parameters.iter().skip(first) {
                self.finish_declaration(
                    *id,
                    DeclarationKind::TypeParameter(parameter.clone()),
                    attributes.clone(),
                    List::default(),
                );
            }
            if self.position > start
                && (self.eat(TokenKind::Semicolon) || self.eat(TokenKind::Comma))
            {
                continue;
            }
            break;
        }
        self.expect_greater();
        parameters.into()
    }

    /// The `>` behind type parameters or arguments.
    pub(super) fn expect_greater(&mut self) {
        if self.kind == TokenKind::GreaterEqual {
            self.split_greater_equal();
        }
        self.expect(TokenKind::Greater);
    }

    // -----------------------------------------------------------------------------------------
    // Constants and labels
    // -----------------------------------------------------------------------------------------

    fn constant_section(&mut self, scope: Scope, output: &mut Vec<DeclarationId>) {
        let is_resource_string = self.at_keyword(Keyword::ResourceString);
        self.bump();
        let mut is_empty = true;
        while self.at_section_item(scope) && !self.at_statement_after_declarations() {
            is_empty = false;
            self.constant_declaration(scope, is_resource_string, false, output);
        }
        if is_empty {
            self.error_expected("identifier");
        }
    }

    pub(super) fn constant_declaration(
        &mut self,
        scope: Scope,
        is_resource_string: bool,
        is_class_member: bool,
        output: &mut Vec<DeclarationId>,
    ) {
        self.synchronized();
        let start = self.position;
        let Some((name, name_token)) = self.expect_identifier() else {
            return;
        };
        let mut constant = ConstantDeclaration {
            is_resource_string,
            is_class_member,
            ty: None,
            value: None,
        };
        let kind = DeclarationKind::Constant(constant.clone());
        let id = self.push_declaration(start, name, name_token, kind);
        output.push(id);
        let hints = self.with_parent(id, |this| {
            let mut directives = Vec::new();
            let mut hints = Vec::new();
            if this.eat(TokenKind::Colon) {
                let ty = this.type_expression();
                constant.ty = Some(ty);
                this.procedure_type_directives(ty, &mut hints);
            }
            if this.eat(TokenKind::Equal) {
                if this.at_unfinished_declaration() {
                    this.error_illegal_expression();
                    return List::default();
                }
                let is_array = constant.ty.is_some_and(|ty| this.is_array_type(ty));
                constant.value = Some(if constant.ty.is_some() {
                    this.constant_value(is_array)
                } else {
                    this.expression()
                });
            } else if constant.ty.is_some() && this.at_external_variable_directive() {
                directives = this.variable_directives(scope);
            } else {
                this.error_expected("=");
                if !this.at_declaration_boundary() {
                    this.skip_to_declaration();
                }
                return List::default();
            }
            hints.append(&mut this.hint_directives());
            if directives.is_empty() {
                this.expect_member_semicolon(scope);
                if constant.ty.is_some() {
                    this.variable_directives(scope);
                }
            }
            List::from(hints)
        });
        let kind = DeclarationKind::Constant(constant);
        self.finish_declaration(id, kind, List::default(), hints);
    }

    fn is_array_type(&self, ty: TypeId) -> bool {
        self.types
            .get(ty)
            .is_some_and(|node| matches!(node.kind, TypeKind::Array { .. }))
    }

    fn at_external_variable_directive(&self) -> bool {
        self.kind == TokenKind::Semicolon
            && matches!(
                self.name_at(self.position + 1),
                names::CVAR | names::EXTERNAL | names::WEAKEXTERNAL
            )
    }

    fn label_section(&mut self, output: &mut Vec<DeclarationId>) {
        self.bump();
        loop {
            let start = self.position;
            let name = match self.kind {
                TokenKind::Identifier => self.name_at(start),
                TokenKind::Integer => Name::new(self.text_at(start)),
                _ => {
                    self.error_expected("identifier");
                    break;
                }
            };
            self.bump();
            output.push(self.push_declaration(start, name, start, DeclarationKind::Label));
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect_semicolon();
    }

    // -----------------------------------------------------------------------------------------
    // Variables
    // -----------------------------------------------------------------------------------------

    fn variable_section(
        &mut self,
        start: usize,
        attributes: List<ExpressionId>,
        scope: Scope,
        output: &mut Vec<DeclarationId>,
    ) {
        let kind = if self.at_keyword(Keyword::ThreadVar) {
            VariableKind::ThreadVariable
        } else {
            VariableKind::Variable
        };
        self.bump();
        let mut attributes = attributes;
        // Attributes in front of `var` belong to the first variable.
        let mut start = if attributes.is_empty() {
            self.position
        } else {
            start
        };
        let mut is_empty = true;
        loop {
            let checkpoint = (self.kind == TokenKind::LeftBracket).then(|| self.checkpoint());
            if checkpoint.is_some() {
                attributes = self.attributes();
            }
            if !self.at_section_item(scope) || self.at_statement_after_declarations() {
                if let Some(checkpoint) = checkpoint {
                    self.rewind(&checkpoint);
                }
                break;
            }
            is_empty = false;
            self.variable_declaration(start, std::mem::take(&mut attributes), scope, kind, output);
            start = self.position;
        }
        if is_empty {
            self.error_expected("identifier");
        }
    }

    /// `A, B: Integer = 1;` as a variable or field. `start` is the position of the attributes.
    pub(super) fn variable_declaration(
        &mut self,
        start: usize,
        attributes: List<ExpressionId>,
        scope: Scope,
        kind: VariableKind,
        output: &mut Vec<DeclarationId>,
    ) {
        self.synchronized();
        let first = output.len();
        let mut variable = VariableDeclaration {
            kind,
            ty: None,
            value: None,
            absolute: None,
            directives: List::default(),
        };
        let mut start = start;
        while let Some((name, name_token)) = self.expect_identifier() {
            let kind = DeclarationKind::Variable(variable.clone());
            output.push(self.push_declaration(start, name, name_token, kind));
            start = self.position + 1;
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        let Some(&parent) = output.get(first) else {
            return;
        };
        let hints = self.with_parent(parent, |this| {
            if !this.expect(TokenKind::Colon) {
                if !this.at_declaration_boundary() && !this.is_first_on_line(this.position) {
                    this.skip_to_declaration();
                }
                return List::default();
            }
            if this.at_unfinished_declaration() {
                this.error_expected("identifier");
                return List::default();
            }
            let ty = this.type_expression();
            variable.ty = Some(ty);
            let mut hints = Vec::new();
            this.procedure_type_directives(ty, &mut hints);
            hints.append(&mut this.hint_directives());
            if this.eat_word(names::ABSOLUTE) {
                let mut address = this.expression();
                if this.kind == TokenKind::Colon {
                    // `absolute $40:$6C`, a real mode address.
                    let start = this
                        .expressions
                        .get(address)
                        .map_or(this.position, |address| address.span.start.0 as usize);
                    this.bump();
                    let high = this.expression();
                    let kind = ExpressionKind::Range { low: address, high };
                    address = this.push_expression(start, kind);
                }
                variable.absolute = Some(address);
            } else if this.eat(TokenKind::Equal) {
                let is_array = this.is_array_type(ty);
                variable.value = Some(this.constant_value(is_array));
            }
            hints.extend(this.hint_directives());
            let mut directives = Vec::new();
            if this.kind == TokenKind::Semicolon
                || !this.at_variable_directive(this.position, scope)
            {
                this.expect_member_semicolon(scope);
            }
            directives.append(&mut this.variable_directives(scope));
            variable.directives = directives.into();
            List::from(hints)
        });
        for id in output.iter().skip(first) {
            self.finish_declaration(
                *id,
                DeclarationKind::Variable(variable.clone()),
                attributes.clone(),
                hints.clone(),
            );
        }
    }

    /// The last member of a record needs no semicolon.
    pub(super) fn expect_member_semicolon(&mut self, scope: Scope) {
        let is_optional = scope == Scope::Member
            && matches!(
                self.kind,
                TokenKind::Keyword(Keyword::End) | TokenKind::RightParen
            );
        if !is_optional {
            self.expect_semicolon();
        }
    }

    fn at_variable_directive(&self, position: usize, scope: Scope) -> bool {
        self.is_directive(position, DirectiveOwner::Variable(scope))
    }

    /// `cvar; external 'lib' name 'x';`. The first semicolon has been consumed.
    fn variable_directives(&mut self, scope: Scope) -> Vec<ProcedureDirective> {
        let owner = DirectiveOwner::Variable(scope);
        let mut directives = Vec::new();
        // In front of the directives of a constant without value.
        if self.kind == TokenKind::Semicolon && self.is_directive(self.position + 1, owner) {
            self.bump();
        }
        while self.is_directive(self.position, owner) {
            self.directive(&mut directives);
            if self.kind == TokenKind::Semicolon {
                self.bump();
            } else if !self.is_directive(self.position, owner) {
                self.expect_semicolon();
                break;
            }
        }
        directives
    }

    // -----------------------------------------------------------------------------------------
    // Directives
    // -----------------------------------------------------------------------------------------

    /// Calling conventions and `of object`-like suffixes of a procedural type, before and after
    /// the semicolon. Returns whether the type is a procedural one.
    pub(super) fn procedure_type_directives(
        &mut self,
        ty: TypeId,
        hints: &mut Vec<ProcedureDirective>,
    ) -> bool {
        let is_procedure = self
            .types
            .get(ty)
            .is_some_and(|node| matches!(node.kind, TypeKind::Procedure(_)));
        if !is_procedure {
            return false;
        }
        let owner = DirectiveOwner::ProcedureType;
        let mut directives = Vec::new();
        loop {
            if self.is_directive(self.position, owner) {
                self.directive(&mut directives);
            } else if self.is_hint(self.position) {
                hints.append(&mut self.hint_directives());
            } else if self.kind == TokenKind::Semicolon
                && self.is_directive(self.position + 1, owner)
            {
                self.bump();
            } else {
                break;
            }
        }
        if self.kind == TokenKind::Semicolon && self.next_kind() == TokenKind::Equal {
            // `Callback: procedure; stdcall; = nil;`
            self.bump();
        }
        if directives.is_empty() {
            return true;
        }
        let end = self.index();
        if let Some(node) = self.types.get_mut(ty)
            && let TypeKind::Procedure(procedure) = &mut node.kind
        {
            node.span.end = end;
            let mut all = procedure.directives.to_vec();
            all.append(&mut directives);
            procedure.directives = all.into();
        }
        true
    }

    /// Whether the token is a directive word and not the name of the next declaration.
    fn is_directive(&self, position: usize, owner: DirectiveOwner) -> bool {
        let name = match self.kind_at(position) {
            TokenKind::Identifier => self.name_at(position),
            TokenKind::Keyword(Keyword::Inline) => {
                return matches!(owner, DirectiveOwner::Procedure(_));
            }
            TokenKind::Keyword(Keyword::Library) => {
                return matches!(owner, DirectiveOwner::Procedure(_));
            }
            TokenKind::LeftBracket => {
                return self.is_directive_list(position, owner);
            }
            _ => return false,
        };
        let is_known = match owner {
            DirectiveOwner::ProcedureType => is_calling_convention(name),
            DirectiveOwner::Variable(Scope::Member) => {
                name == names::STATIC
                    || (name == names::EXTERNAL
                        && self.is_word(position + 1, names::NAME)
                        && self.kind_at(position + 2) == TokenKind::String)
            }
            DirectiveOwner::Variable(_) => matches!(
                name,
                names::CVAR
                    | names::EXTERNAL
                    | names::WEAKEXTERNAL
                    | names::PUBLIC
                    | names::EXPORT
                    | names::SECTION
                    | names::FAR
                    | names::STATIC
            ),
            DirectiveOwner::Procedure(scope) => {
                is_calling_convention(name)
                    || is_procedure_directive(name)
                    || (name == names::PUBLIC && scope != Scope::Member)
            }
        };
        if !is_known || self.is_escaped(position) {
            return false;
        }
        match self.kind_at(position + 1) {
            TokenKind::Colon => matches!(
                name,
                names::ALIAS | names::INTERNPROC | names::INTERNCONST | names::COMPILERPROC
            ),
            // `const Callback: procedure; cdecl = nil;` but not `type cdecl = ...`
            TokenKind::Equal => {
                owner == DirectiveOwner::ProcedureType && self.is_typed_value(position + 2)
            }
            TokenKind::Comma => false,
            TokenKind::Dot | TokenKind::Assign | TokenKind::LeftBracket => false,
            _ => true,
        }
    }

    fn is_typed_value(&self, position: usize) -> bool {
        matches!(
            self.kind_at(position),
            TokenKind::Keyword(Keyword::Nil) | TokenKind::At
        ) || (self.kind_at(position) == TokenKind::Identifier
            && self.kind_at(position + 1) == TokenKind::Semicolon)
    }

    /// `[public, alias: 'FPC_FOO', compilerproc];`, which looks like attributes.
    fn is_directive_list(&self, position: usize, owner: DirectiveOwner) -> bool {
        let is_directive_name = |name| {
            is_calling_convention(name)
                || (is_procedure_directive(name)
                    && !matches!(name, names::MESSAGE | names::STATIC | names::ENUMERATOR))
                || name == names::PUBLIC
        };
        let has_allowed_owner = match owner {
            DirectiveOwner::Procedure(scope) => scope != Scope::Member,
            DirectiveOwner::Variable(scope) => scope != Scope::Member,
            DirectiveOwner::ProcedureType => true,
        };
        has_allowed_owner
            && !self
                .switches_at(position)
                .switches
                .contains(ModeSwitches::PREFIXED_ATTRIBUTES)
            && (is_directive_name(self.name_at(position + 1))
                || matches!(
                    self.kind_at(position + 1),
                    TokenKind::Keyword(Keyword::Inline)
                ))
    }

    /// Parses one directive with its arguments. `external 'lib' name 'x'` yields one entry for
    /// `external` and one for `name`.
    fn directive(&mut self, directives: &mut Vec<ProcedureDirective>) {
        if self.eat(TokenKind::LeftBracket) {
            while !matches!(
                self.kind,
                TokenKind::RightBracket | TokenKind::Semicolon | TokenKind::EndOfFile
            ) {
                let before = self.position;
                self.directive(directives);
                if !self.eat(TokenKind::Comma) || self.position == before {
                    break;
                }
            }
            self.expect(TokenKind::RightBracket);
            return;
        }
        if self.is_hint(self.position) {
            let hint = self.hint_directive();
            directives.push(hint);
            return;
        }

        let start = self.position;
        let name = self.name_at(start);
        self.bump();
        let mut arguments = Vec::new();
        match name {
            names::EXTERNAL | names::WEAKEXTERNAL => {
                if !self.at_directive_end() && !self.at_external_specifier() {
                    arguments.push(self.expression());
                }
                directives.push(self.directive_from(start, name, arguments));
                self.external_specifiers(directives);
                return;
            }
            names::PUBLIC | names::EXPORT => {
                directives.push(self.directive_from(start, name, arguments));
                self.external_specifiers(directives);
                return;
            }
            names::ALIAS
            | names::INTERNPROC
            | names::INTERNCONST
            | names::MESSAGE
            | names::DISPID
            | names::SECTION
            | names::ENUMERATOR => {
                self.eat(TokenKind::Colon);
                if !self.at_directive_end() {
                    arguments.push(self.expression());
                }
            }
            names::COMPILERPROC => {
                if self.eat(TokenKind::Colon) {
                    arguments.push(self.expression());
                }
            }
            names::VIRTUAL | names::DYNAMIC | names::INTERRUPT => {
                let has_argument = match self.kind {
                    TokenKind::Integer => true,
                    TokenKind::Identifier => {
                        !self.is_directive(self.position, DirectiveOwner::Procedure(Scope::Member))
                    }
                    _ => false,
                };
                if has_argument {
                    arguments.push(self.expression());
                }
            }
            names::SYSCALL => {
                // The library base and the registers differ for each of the Amiga-like systems.
                while !self.at_directive_end() || self.kind == TokenKind::Comma {
                    self.bump();
                }
            }
            _ => {}
        }
        directives.push(self.directive_from(start, name, arguments));
    }

    fn at_directive_end(&self) -> bool {
        matches!(
            self.kind,
            TokenKind::Semicolon
                | TokenKind::Comma
                | TokenKind::RightBracket
                | TokenKind::EndOfFile
                | TokenKind::Keyword(Keyword::Begin | Keyword::End | Keyword::Implementation)
        )
    }

    fn at_external_specifier(&self) -> bool {
        self.kind == TokenKind::Identifier
            && matches!(
                self.name_at(self.position),
                names::NAME
                    | names::INDEX
                    | names::DELAYED
                    | names::DEPENDENCY
                    | names::SECTION
                    | names::SUSPENDING
                    | names::PROMISING
                    | names::ALIAS
            )
    }

    fn external_specifiers(&mut self, directives: &mut Vec<ProcedureDirective>) {
        while self.at_external_specifier() {
            let start = self.position;
            let name = self.name_at(start);
            self.bump();
            self.eat(TokenKind::Colon);
            let mut arguments = Vec::new();
            match name {
                names::DELAYED => {}
                names::SUSPENDING | names::PROMISING => {
                    if self.at_word(names::FIRST) || self.at_word(names::LAST) {
                        self.bump();
                    }
                }
                _ => loop {
                    if self.at_directive_end() {
                        break;
                    }
                    arguments.push(self.expression());
                    if name != names::DEPENDENCY || !self.eat(TokenKind::Comma) {
                        break;
                    }
                },
            }
            directives.push(self.directive_from(start, name, arguments));
        }
    }

    // -----------------------------------------------------------------------------------------
    // Procedures
    // -----------------------------------------------------------------------------------------

    /// `class procedure`, `class operator`, ... as opposed to a misplaced `class`.
    fn at_class_member_procedure(&self) -> bool {
        matches!(
            self.next_kind(),
            TokenKind::Keyword(
                Keyword::Procedure | Keyword::Function | Keyword::Constructor | Keyword::Destructor
            )
        ) || self.is_word(self.position + 1, names::OPERATOR)
            || self.is_word(self.position + 1, names::GENERIC)
    }

    /// The procedure at the current token can not be nested in the one being parsed, whose body
    /// must be missing.
    fn ends_local_declarations(&self) -> bool {
        let start = if self.at_word(names::GENERIC) {
            self.position + 1
        } else {
            self.position
        };
        let name_position = match self.kind_at(start) {
            TokenKind::Keyword(Keyword::Procedure | Keyword::Function) => start + 1,
            // Free Pascal allows class methods without a class inside of class methods.
            TokenKind::Keyword(Keyword::Class)
                if matches!(
                    self.kind_at(start + 1),
                    TokenKind::Keyword(Keyword::Procedure | Keyword::Function)
                ) =>
            {
                start + 2
            }
            _ => return true,
        };
        if self.is_qualified_procedure(name_position) {
            return true;
        }
        self.indentation_recovery && self.is_outdented(self.position, self.block_column)
    }

    /// Whether the name at a position has the form `TFoo.Bar`, `TFoo<T>.Bar`.
    pub(super) fn is_qualified_procedure(&self, position: usize) -> bool {
        if self.kind_at(position) != TokenKind::Identifier {
            return false;
        }
        match self.kind_at(position + 1) {
            TokenKind::Dot => true,
            TokenKind::Less => {
                let end = self.skip_type_parameters(position + 1);
                self.kind_at(end) == TokenKind::Dot
            }
            _ => false,
        }
    }

    /// The position behind the `<...>` which starts at `position`.
    fn skip_type_parameters(&self, position: usize) -> usize {
        let end = position + MAX_LOOKAHEAD;
        let mut level = 0usize;
        for position in position..end {
            match self.kind_at(position) {
                TokenKind::Less => level += 1,
                TokenKind::Greater => {
                    level = level.saturating_sub(1);
                    if level == 0 {
                        return position + 1;
                    }
                }
                TokenKind::Identifier
                | TokenKind::Comma
                | TokenKind::Colon
                | TokenKind::Semicolon
                | TokenKind::Dot
                | TokenKind::Integer
                | TokenKind::Keyword(
                    Keyword::Class
                    | Keyword::Record
                    | Keyword::Constructor
                    | Keyword::Const
                    | Keyword::String
                    | Keyword::Interface,
                ) => {}
                _ => return position,
            }
        }
        end
    }

    pub(super) fn procedure_declaration(
        &mut self,
        start: usize,
        attributes: List<ExpressionId>,
        scope: Scope,
    ) -> DeclarationId {
        self.synchronized();
        let mut is_generic = self.eat_word(names::GENERIC);
        let is_class_member = self.eat_keyword(Keyword::Class);
        is_generic |= self.eat_word(names::GENERIC);
        let kind = match self.kind {
            TokenKind::Keyword(Keyword::Function) => ProcedureKind::Function,
            TokenKind::Keyword(Keyword::Constructor) => ProcedureKind::Constructor,
            TokenKind::Keyword(Keyword::Destructor) => ProcedureKind::Destructor,
            TokenKind::Keyword(Keyword::Procedure) => ProcedureKind::Procedure,
            _ if self.at_word(names::OPERATOR) => ProcedureKind::Operator,
            _ => {
                self.error_expected("PROCEDURE");
                ProcedureKind::Procedure
            }
        };
        self.bump();

        let mut procedure = ProcedureDeclaration {
            kind,
            is_class_member,
            is_generic,
            qualifier: List::default(),
            type_parameters: List::default(),
            parameters: Vec::new(),
            result: None,
            result_name: None,
            directives: List::default(),
            resolution_target: None,
            header_end: self.index(),
            body: None,
        };
        let name_token = self.position;
        let id = self.push_declaration(
            start,
            Name::EMPTY,
            name_token,
            DeclarationKind::Procedure(Box::new(procedure.clone())),
        );
        let hints = self.with_parent(id, |this| {
            this.procedure_name(id, &mut procedure);
            if this.kind == TokenKind::LeftParen {
                procedure.parameters = this.parameters();
            }
            this.procedure_result(&mut procedure);
            if this.eat(TokenKind::Equal) {
                // `procedure IFoo.Bar = Baz;`
                procedure.resolution_target = Some(this.index());
                if this.expect_identifier().is_none() {
                    procedure.resolution_target = None;
                }
            }
            let hints = this.procedure_directives(scope, &mut procedure);
            procedure.header_end = this.index();
            if this.has_body(start, scope, &procedure) {
                let column = this.line_indentation(start);
                let block_column = std::mem::replace(&mut this.block_column, column);
                procedure.body = this.body(scope);
                this.block_column = block_column;
            }
            hints
        });
        let kind = DeclarationKind::Procedure(Box::new(procedure));
        self.finish_declaration(id, kind, attributes, hints);
        id
    }

    fn procedure_name(&mut self, id: DeclarationId, procedure: &mut ProcedureDeclaration) {
        let mut qualifier = Vec::new();
        if self.at_word(names::SPECIALIZE) && self.next_kind() == TokenKind::Identifier {
            // `function specialize IFoo<T>.Bar = Baz;`
            self.bump();
        }
        while self.is_qualified_procedure(self.position) {
            let token = self.index();
            let name = self.name_at(self.position);
            self.bump();
            let arguments = if self.kind == TokenKind::Less {
                self.type_arguments()
            } else {
                List::default()
            };
            qualifier.push(NameSegment {
                name,
                token,
                arguments,
            });
            self.expect(TokenKind::Dot);
        }
        procedure.qualifier = qualifier.into();

        let name_token = self.position;
        let name = if procedure.kind == ProcedureKind::Operator {
            self.operator_name()
        } else {
            match self.kind {
                TokenKind::Identifier if !self.at_next_item() => {
                    let name = self.name_at(self.position);
                    self.bump();
                    name
                }
                TokenKind::Keyword(_)
                    if !procedure.qualifier.is_empty() && self.is_adjacent(self.position) =>
                {
                    let name = self.name_at(self.position);
                    self.bump();
                    name
                }
                _ => {
                    self.error_expected("identifier");
                    Name::EMPTY
                }
            }
        };
        if let Some(declaration) = self.declarations.get_mut(id) {
            declaration.name = name;
            declaration.name_token = TokenIndex(name_token as u32);
        }
        procedure.type_parameters = self.type_parameters();
    }

    fn operator_name(&mut self) -> Name {
        let kind = self.kind;
        match kind {
            TokenKind::Identifier => {
                let name = self.name_at(self.position);
                self.bump();
                name
            }
            TokenKind::Greater
                if self.next_kind() == TokenKind::Greater
                    && self.is_adjacent(self.position + 1) =>
            {
                self.bump();
                self.bump();
                Name::new(">>")
            }
            TokenKind::Keyword(
                keyword @ (Keyword::And
                | Keyword::As
                | Keyword::Div
                | Keyword::In
                | Keyword::Is
                | Keyword::Mod
                | Keyword::Not
                | Keyword::Or
                | Keyword::Shl
                | Keyword::Shr
                | Keyword::Xor),
            ) => {
                self.bump();
                Name::of_keyword(keyword)
            }
            TokenKind::Plus
            | TokenKind::Minus
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Power
            | TokenKind::Equal
            | TokenKind::NotEqual
            | TokenKind::Less
            | TokenKind::LessEqual
            | TokenKind::Greater
            | TokenKind::GreaterEqual
            | TokenKind::SymmetricDifference
            | TokenKind::ShiftLeft
            | TokenKind::ShiftRight
            | TokenKind::Assign => {
                self.bump();
                Name::new(&super::describe(kind))
            }
            _ => {
                self.error(|_| "Impossible operator overload".to_string());
                Name::EMPTY
            }
        }
    }

    /// `: T`, or `sum: T` for operators and anonymous functions.
    fn procedure_result(&mut self, procedure: &mut ProcedureDeclaration) {
        if self.kind == TokenKind::Identifier
            && self.next_kind() == TokenKind::Colon
            && !self.is_next_line_item(self.position)
        {
            let start = self.position;
            let name = self.name_at(start);
            let variable = VariableDeclaration {
                kind: VariableKind::Variable,
                ty: None,
                value: None,
                absolute: None,
                directives: List::default(),
            };
            let kind = DeclarationKind::Variable(variable.clone());
            let id = self.push_declaration(start, name, start, kind);
            self.bump();
            self.bump();
            let ty = self.type_expression();
            procedure.result = Some(ty);
            procedure.result_name = Some(id);
            let kind = DeclarationKind::Variable(VariableDeclaration {
                ty: Some(ty),
                ..variable
            });
            self.finish_declaration(id, kind, List::default(), List::default());
        } else if self.eat(TokenKind::Colon) {
            if self.at_result_boundary() {
                self.error_expected("identifier");
            } else {
                procedure.result = Some(self.type_expression());
            }
        }
    }

    fn at_result_boundary(&self) -> bool {
        self.kind == TokenKind::Semicolon || self.at_unfinished_declaration()
    }

    /// `(const A, B: Integer; var C; D: string = '')`
    pub(super) fn parameters(&mut self) -> Vec<DeclarationId> {
        let start = self.position;
        self.bump();
        if !self.enter() {
            return Vec::new();
        }
        let parameters = self.parameter_list(start);
        self.leave();
        parameters
    }

    fn parameter_list(&mut self, start: usize) -> Vec<DeclarationId> {
        let mut parameters = Vec::new();
        loop {
            match self.kind {
                TokenKind::RightParen | TokenKind::EndOfFile => break,
                TokenKind::Ellipsis => {
                    self.bump();
                    break;
                }
                TokenKind::Keyword(Keyword::Const | Keyword::Var) => {}
                _ if self.at_parameters_end(start) => {
                    self.error_expected(")");
                    return parameters;
                }
                _ => {}
            }
            let before = self.position;
            self.parameter_group(&mut parameters);
            if self.eat(TokenKind::Semicolon) {
                self.synchronized();
                if self.kind == TokenKind::RightParen {
                    self.error_expected("identifier");
                }
                continue;
            }
            if self.kind == TokenKind::RightParen {
                break;
            }
            self.error_expected(")");
            if self.at_parameters_end(start) {
                return parameters;
            }
            if self.position == before {
                self.bump();
            }
            while !matches!(self.kind, TokenKind::Semicolon | TokenKind::RightParen) {
                if self.at_parameters_end(start) {
                    return parameters;
                }
                self.bump();
            }
            if self.eat(TokenKind::Semicolon) {
                // Without a closing parenthesis on the same line, the semicolon ends the header.
                if !self.is_in_open_parentheses() {
                    self.move_to(self.position - 1);
                    return parameters;
                }
                self.synchronized();
            }
        }
        self.expect(TokenKind::RightParen);
        parameters
    }

    /// A closing parenthesis follows before anything that can not be part of parameters.
    fn is_in_open_parentheses(&self) -> bool {
        let mut level = 0usize;
        for position in self.position..self.position + MAX_LOOKAHEAD {
            match self.kind_at(position) {
                TokenKind::LeftParen => level += 1,
                TokenKind::RightParen if level == 0 => return true,
                TokenKind::RightParen => level -= 1,
                TokenKind::EndOfFile => return false,
                TokenKind::Keyword(
                    Keyword::Const
                    | Keyword::Var
                    | Keyword::Array
                    | Keyword::Of
                    | Keyword::String
                    | Keyword::Set
                    | Keyword::File
                    | Keyword::Nil,
                ) => {}
                TokenKind::Keyword(_) => return false,
                _ => {}
            }
        }
        false
    }

    fn at_parameters_end(&self, start: usize) -> bool {
        match self.kind {
            TokenKind::EndOfFile => true,
            TokenKind::Keyword(
                Keyword::Begin
                | Keyword::End
                | Keyword::Type
                | Keyword::Implementation
                | Keyword::Property
                | Keyword::Constructor
                | Keyword::Destructor
                | Keyword::Uses
                | Keyword::Asm,
            ) => true,
            TokenKind::Keyword(Keyword::Procedure | Keyword::Function) => {
                if self
                    .switches_at(self.position)
                    .switches
                    .contains(ModeSwitches::NESTED_PROCEDURE_VARIABLES)
                {
                    self.is_outdented(self.position, self.line_indentation(start))
                } else {
                    self.is_first_on_line(self.position)
                }
            }
            TokenKind::Keyword(Keyword::Class | Keyword::Var | Keyword::Const) => {
                self.is_first_on_line(self.position)
            }
            TokenKind::Identifier => {
                (self.next_kind() == TokenKind::Equal || self.at_visibility().is_some())
                    && self.is_first_on_line(self.position)
            }
            _ => false,
        }
    }

    fn parameter_group(&mut self, output: &mut Vec<DeclarationId>) {
        let start = self.position;
        let mut attributes = self.attributes();
        let mut modifier = match self.kind {
            TokenKind::Keyword(Keyword::Const) => ParameterModifier::Const,
            TokenKind::Keyword(Keyword::Var) => ParameterModifier::Var,
            TokenKind::Identifier
                if (self.at_word(names::OUT) || self.at_word(names::CONSTREF))
                    && matches!(
                        self.next_kind(),
                        TokenKind::Identifier | TokenKind::LeftBracket | TokenKind::Keyword(_)
                    ) =>
            {
                if self.at_word(names::OUT) {
                    ParameterModifier::Out
                } else {
                    ParameterModifier::ConstRef
                }
            }
            _ => ParameterModifier::Value,
        };
        if modifier != ParameterModifier::Value {
            self.bump();
        }
        if self.kind == TokenKind::LeftBracket {
            // `const [ref] A: Integer`
            let mut all = attributes.to_vec();
            all.extend(self.attributes().iter().copied());
            attributes = all.into();
        }
        if modifier == ParameterModifier::Const
            && self.at_word(names::CONSTREF)
            && self.next_kind() == TokenKind::Identifier
        {
            self.bump();
            modifier = ParameterModifier::ConstRef;
        }

        let first = output.len();
        let mut parameter = ParameterDeclaration {
            modifier,
            ty: None,
            default: None,
        };
        if matches!(
            self.kind,
            TokenKind::Keyword(Keyword::Procedure | Keyword::Function)
        ) && self.next_kind() == TokenKind::Identifier
            && modifier == ParameterModifier::Value
        {
            // ISO and Mac Pascal: `procedure Visit(function Test(X: Integer): Boolean)`.
            let type_start = self.position;
            let is_function = self.at_keyword(Keyword::Function);
            self.bump();
            let name_token = self.position;
            let name = self.name_at(name_token);
            self.bump();
            let kind = DeclarationKind::Parameter(parameter.clone());
            let id = self.push_declaration(start, name, name_token, kind);
            output.push(id);
            let ty = self.with_parent(id, |this| this.procedure_type(type_start, is_function));
            parameter.ty = Some(ty);
        } else {
            loop {
                let name_start = self.position;
                let Some((name, name_token)) = self.expect_identifier() else {
                    break;
                };
                let kind = DeclarationKind::Parameter(parameter.clone());
                let start = if output.len() == first {
                    start
                } else {
                    name_start
                };
                output.push(self.push_declaration(start, name, name_token, kind));
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            if self.eat(TokenKind::Colon) {
                if self.at_word(names::UNIV) && self.next_kind() == TokenKind::Identifier {
                    self.bump();
                }
                parameter.ty = Some(match output.get(first) {
                    Some(&id) => self.with_parent(id, Self::parameter_type),
                    None => self.parameter_type(),
                });
            }
        }
        if self.eat(TokenKind::Equal) {
            parameter.default = Some(match output.get(first) {
                Some(&id) => self.with_parent(id, Self::expression),
                None => self.expression(),
            });
        }
        if self.at_word(names::LOCATION) {
            self.bump();
            self.expect(TokenKind::String);
        }
        for id in output.iter().skip(first) {
            self.finish_declaration(
                *id,
                DeclarationKind::Parameter(parameter.clone()),
                attributes.clone(),
                List::default(),
            );
        }
    }

    /// Everything between the parameters of a procedure and its body. Returns the hints.
    fn procedure_directives(
        &mut self,
        scope: Scope,
        procedure: &mut ProcedureDeclaration,
    ) -> List<ProcedureDirective> {
        let owner = DirectiveOwner::Procedure(scope);
        let mut directives = Vec::new();
        loop {
            if self.is_directive(self.position, owner) {
                self.directive(&mut directives);
            } else if self.kind == TokenKind::Semicolon
                && self.is_directive(self.position + 1, owner)
            {
                self.bump();
            } else {
                break;
            }
        }
        self.expect_semicolon();
        let (hints, directives): (Vec<_>, Vec<_>) = directives.into_iter().partition(|directive| {
            matches!(
                directive.name,
                names::DEPRECATED | names::PLATFORM | names::EXPERIMENTAL | names::UNIMPLEMENTED
            ) || directive.name == Name::of_keyword(Keyword::Library)
        });
        procedure.directives = directives.into();
        hints.into()
    }

    fn has_body(&self, start: usize, scope: Scope, procedure: &ProcedureDeclaration) -> bool {
        if matches!(scope, Scope::Interface | Scope::Member) {
            return false;
        }
        let is_declared_elsewhere = procedure.resolution_target.is_some()
            || procedure.directives.iter().any(|directive| {
                matches!(
                    directive.name,
                    names::FORWARD
                        | names::EXTERNAL
                        | names::WEAKEXTERNAL
                        | names::INTERNPROC
                        | names::SYSCALL
                )
            });
        if is_declared_elsewhere {
            return false;
        }
        scope != Scope::Fragment || self.is_body_ahead(start)
    }

    /// Whether the procedure header in a fragment is an implementation: a `begin` follows before
    /// the next procedure on the same level.
    fn is_body_ahead(&self, start: usize) -> bool {
        const MAX_PROCEDURES: usize = 1000;
        let column = self.line_indentation(start);
        let mut position = self.position;
        let mut procedure_count = 0;
        while procedure_count < MAX_PROCEDURES {
            match self.kind_at(position) {
                TokenKind::EndOfFile
                | TokenKind::Keyword(
                    Keyword::Constructor
                    | Keyword::Destructor
                    | Keyword::Implementation
                    | Keyword::Property
                    | Keyword::End,
                ) => return false,
                TokenKind::Keyword(Keyword::Begin | Keyword::Asm) => return true,
                TokenKind::Keyword(Keyword::Procedure | Keyword::Function) => {
                    if self.is_outdented(position, column) {
                        return false;
                    }
                    procedure_count += 1;
                }
                _ => {}
            }
            position += 1;
        }
        false
    }

    /// Local declarations and the block. The block is an `Error` statement when it is missing.
    fn body(&mut self, scope: Scope) -> Option<Body> {
        let mut section = self.empty_section(self.position);
        let statement_start = self.statement_start.take();
        let open_repeats = std::mem::take(&mut self.open_repeats);
        let open_tries = std::mem::take(&mut self.open_tries);
        let is_constant_value = std::mem::take(&mut self.is_constant_value);

        let is_nested_too_deeply = !self.enter();
        if !is_nested_too_deeply {
            self.declaration_list(Scope::Local, &mut section);
            self.leave();
        }
        self.synchronized();
        let block = match self.kind {
            TokenKind::Keyword(Keyword::Begin | Keyword::Asm) => {
                let block = self.statement();
                if scope != Scope::Member {
                    self.end_of_body();
                }
                Some(block)
            }
            _ => {
                self.error_expected("BEGIN");
                if section.declarations.is_empty() {
                    None
                } else {
                    Some(self.push_statement(self.position, StatementKind::Error))
                }
            }
        };

        self.statement_start = statement_start;
        self.open_repeats = open_repeats;
        self.open_tries = open_tries;
        self.is_constant_value = is_constant_value;
        block.map(|block| Body {
            declarations: section.declarations,
            block,
        })
    }

    fn end_of_body(&mut self) {
        if self.eat(TokenKind::Semicolon) {
            return;
        }
        self.synchronized();
        self.error_expected(";");
        if self.kind == TokenKind::Dot {
            self.bump();
        }
    }

    /// The procedure on the next line is not an anonymous method, but follows an unfinished
    /// expression.
    pub(super) fn at_named_procedure(&self) -> bool {
        self.next_kind() == TokenKind::Identifier
            && matches!(
                self.kind_at(self.position + 2),
                TokenKind::LeftParen
                    | TokenKind::Semicolon
                    | TokenKind::Colon
                    | TokenKind::Dot
                    | TokenKind::Less
            )
            && self.is_first_on_line(self.position)
    }

    /// The declaration of an anonymous method in an expression.
    pub(super) fn anonymous_procedure(&mut self) -> DeclarationId {
        let start = self.position;
        let kind = if self.at_keyword(Keyword::Function) {
            ProcedureKind::Function
        } else {
            ProcedureKind::Procedure
        };
        let mut procedure = ProcedureDeclaration {
            kind,
            is_class_member: false,
            is_generic: false,
            qualifier: List::default(),
            type_parameters: List::default(),
            parameters: Vec::new(),
            result: None,
            result_name: None,
            directives: List::default(),
            resolution_target: None,
            header_end: self.index(),
            body: None,
        };
        let id = self.push_declaration(
            start,
            Name::EMPTY,
            start,
            DeclarationKind::Procedure(Box::new(procedure.clone())),
        );
        self.bump();
        self.with_parent(id, |this| {
            if this.kind == TokenKind::LeftParen {
                procedure.parameters = this.parameters();
            }
            this.procedure_result(&mut procedure);
            let owner = DirectiveOwner::ProcedureType;
            let mut directives = Vec::new();
            loop {
                if this.is_directive(this.position, owner) {
                    this.directive(&mut directives);
                } else if this.kind == TokenKind::Semicolon
                    && (this.is_directive(this.position + 1, owner)
                        || matches!(
                            this.next_kind(),
                            TokenKind::Keyword(
                                Keyword::Begin
                                    | Keyword::Var
                                    | Keyword::Const
                                    | Keyword::Type
                                    | Keyword::Asm
                                    | Keyword::Procedure
                                    | Keyword::Function
                            )
                        ))
                {
                    this.bump();
                } else {
                    break;
                }
            }
            procedure.directives = directives.into();
            procedure.header_end = this.index();
            let column = this.line_indentation(start);
            let block_column = std::mem::replace(&mut this.block_column, column);
            procedure.body = this.body(Scope::Member);
            this.block_column = block_column;
        });
        self.finish_declaration(
            id,
            DeclarationKind::Procedure(Box::new(procedure)),
            List::default(),
            List::default(),
        );
        id
    }

    // -----------------------------------------------------------------------------------------
    // Properties and exports
    // -----------------------------------------------------------------------------------------

    /// Free Pascal has properties outside of classes too. Several can follow one keyword.
    fn unit_properties(
        &mut self,
        start: usize,
        attributes: List<ExpressionId>,
        output: &mut Vec<DeclarationId>,
    ) {
        let declaration = self.property_declaration(start, attributes, false);
        output.push(declaration);
        while self.kind == TokenKind::Identifier && self.next_kind() == TokenKind::Colon {
            let start = self.position;
            let declaration = self.property_body(start, List::default(), false);
            output.push(declaration);
            // A name which looks like the start of another item is not consumed.
            if self.position == start {
                return;
            }
        }
    }

    pub(super) fn property_declaration(
        &mut self,
        start: usize,
        attributes: List<ExpressionId>,
        is_class_member: bool,
    ) -> DeclarationId {
        self.synchronized();
        self.bump();
        self.property_body(start, attributes, is_class_member)
    }

    fn property_body(
        &mut self,
        start: usize,
        attributes: List<ExpressionId>,
        is_class_member: bool,
    ) -> DeclarationId {
        self.synchronized();
        let mut property = PropertyDeclaration {
            is_class_member,
            parameters: List::default(),
            ty: None,
            index: None,
            read: None,
            write: None,
            stored: None,
            default: None,
            no_default: false,
            is_default_array: false,
            implements: List::default(),
            directives: List::default(),
        };
        let name_token = self.position;
        let name = match self.kind {
            TokenKind::Identifier if !self.at_next_item() => {
                let name = self.name_at(name_token);
                self.bump();
                name
            }
            _ => {
                self.error_expected("identifier");
                Name::EMPTY
            }
        };
        let id = self.push_declaration(
            start,
            name,
            name_token,
            DeclarationKind::Property(Box::new(property.clone())),
        );
        let hints = self.with_parent(id, |this| {
            if this.kind == TokenKind::LeftBracket {
                property.parameters = this.property_parameters().into();
            }
            if this.eat(TokenKind::Colon) {
                if this.at_result_boundary() {
                    this.error_expected("identifier");
                } else {
                    property.ty = Some(this.type_expression());
                }
            }
            let mut directives = Vec::new();
            let mut hints = Vec::new();
            this.property_specifiers(&mut property, &mut directives, &mut hints);
            this.expect_semicolon();
            // `default;` and the hints may follow separated by semicolons.
            loop {
                let is_default = this.at_word(names::DEFAULT)
                    && matches!(
                        this.next_kind(),
                        TokenKind::Semicolon | TokenKind::Identifier
                    );
                let is_enumerator =
                    this.at_word(names::ENUMERATOR) && this.next_kind() == TokenKind::Identifier;
                if is_default {
                    this.bump();
                    property.is_default_array = true;
                    hints.append(&mut this.hint_directives());
                    this.expect_semicolon();
                } else if is_enumerator {
                    this.directive(&mut directives);
                    this.expect_semicolon();
                } else if this.is_hint(this.position)
                    && matches!(
                        this.next_kind(),
                        TokenKind::Semicolon | TokenKind::String | TokenKind::Identifier
                    )
                {
                    hints.append(&mut this.hint_directives());
                    this.expect_semicolon();
                } else {
                    break;
                }
            }
            property.directives = directives.into();
            List::from(hints)
        });
        let kind = DeclarationKind::Property(Box::new(property));
        self.finish_declaration(id, kind, attributes, hints);
        id
    }

    /// `[Index: Integer; const Name: string]`
    fn property_parameters(&mut self) -> Vec<DeclarationId> {
        self.bump();
        let mut parameters = Vec::new();
        while !matches!(
            self.kind,
            TokenKind::RightBracket | TokenKind::EndOfFile | TokenKind::Keyword(Keyword::End)
        ) {
            let before = self.position;
            self.parameter_group(&mut parameters);
            if !self.eat(TokenKind::Semicolon) || self.position == before {
                break;
            }
        }
        self.expect(TokenKind::RightBracket);
        parameters
    }

    fn property_specifiers(
        &mut self,
        property: &mut PropertyDeclaration,
        directives: &mut Vec<ProcedureDirective>,
        hints: &mut Vec<ProcedureDirective>,
    ) {
        loop {
            if self.is_hint(self.position) {
                hints.push(self.hint_directive());
                continue;
            }
            if self.kind != TokenKind::Identifier {
                return;
            }
            let start = self.position;
            let name = self.name_at(start);
            if self.is_first_on_line(start)
                && matches!(self.next_kind(), TokenKind::Colon | TokenKind::Comma)
            {
                return;
            }
            match name {
                names::READ => {
                    self.bump();
                    property.read = self.accessor();
                }
                names::WRITE => {
                    self.bump();
                    property.write = self.accessor();
                }
                names::ADD => {
                    self.bump();
                    property.read = self.accessor();
                }
                names::INDEX => {
                    self.bump();
                    property.index = Some(self.expression());
                }
                names::STORED => {
                    self.bump();
                    property.stored = Some(self.expression());
                }
                names::DEFAULT => {
                    self.bump();
                    if self.kind == TokenKind::Semicolon {
                        property.is_default_array = true;
                    } else {
                        property.default = Some(self.expression());
                    }
                }
                names::NODEFAULT => {
                    self.bump();
                    property.no_default = true;
                }
                names::IMPLEMENTS => {
                    self.bump();
                    let mut interfaces = Vec::new();
                    loop {
                        interfaces.push(self.type_expression());
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    property.implements = interfaces.into();
                }
                names::DISPID | names::ENUMERATOR => self.directive(directives),
                names::READONLY | names::WRITEONLY => {
                    self.bump();
                    directives.push(self.directive_from(start, name, Vec::new()));
                }
                _ => return,
            }
        }
    }

    /// `FFoo.Bar[0]` behind `read` or `write`.
    fn accessor(&mut self) -> Option<ExpressionId> {
        if self.kind != TokenKind::Identifier
            || matches!(
                self.name_at(self.position),
                names::WRITE | names::STORED | names::DEFAULT
            ) && self.next_kind() == TokenKind::Identifier
            || self.at_unfinished_declaration()
        {
            self.error_expected("identifier");
            return None;
        }
        Some(self.designator())
    }

    /// `exports Foo, Bar name 'baz' index 3;`
    fn exports_clause(&mut self, section: &mut Section) {
        self.bump();
        loop {
            if self.kind != TokenKind::Identifier {
                self.error_expected("identifier");
                break;
            }
            let checkpoint = self.position;
            section.exports.push(self.exported_name());
            if self.kind == TokenKind::LeftParen {
                // Delphi selects an overload with its parameters.
                self.skip_parentheses();
            }
            loop {
                if self.at_word(names::RESIDENT)
                    || self.at_word(names::PROMISING)
                    || self.at_word(names::SUSPENDING)
                {
                    self.bump();
                    if self.at_word(names::FIRST) || self.at_word(names::LAST) {
                        self.bump();
                    }
                } else if self.at_word(names::NAME) || self.at_word(names::INDEX) {
                    self.bump();
                    section.export_arguments.push(self.expression());
                } else {
                    break;
                }
            }
            if !self.eat(TokenKind::Comma) || self.position == checkpoint {
                break;
            }
        }
        self.expect_semicolon();
    }

    fn exported_name(&mut self) -> ExpressionId {
        let start = self.position;
        let name = self.name_at(start);
        self.bump();
        let mut expression = self.push_expression(start, ExpressionKind::Name(name));
        while self.eat(TokenKind::Dot) {
            let name_token = self.index();
            let name = self
                .expect_identifier()
                .map_or(Name::EMPTY, |(name, _)| name);
            expression = self.push_expression(
                start,
                ExpressionKind::Member {
                    base: expression,
                    name,
                    name_token,
                },
            );
        }
        expression
    }
}

fn is_calling_convention(name: Name) -> bool {
    matches!(
        name,
        names::CBLOCK
            | names::CDECL
            | names::CPPDECL
            | names::FAR
            | names::FAR16
            | names::HARDFLOAT
            | names::HUGE
            | names::MS_ABI_CDECL
            | names::MS_ABI_DEFAULT
            | names::MWPASCAL
            | names::NEAR
            | names::NORETURN
            | names::NOSTACKFRAME
            | names::OLDFPCCALL
            | names::PASCAL
            | names::REGISTER
            | names::SAFECALL
            | names::SAVEREGISTERS
            | names::SOFTFLOAT
            | names::STDCALL
            | names::SYSCALL
            | names::SYSV_ABI_CDECL
            | names::SYSV_ABI_DEFAULT
            | names::VARARGS
            | names::VECTORCALL
            | names::WASMFUNCREF
            | names::WINAPI
    )
}

fn is_procedure_directive(name: Name) -> bool {
    // Only reserved in some modes.
    const INLINE: Name = Name::of_keyword(Keyword::Inline);
    matches!(
        name,
        names::ABSTRACT
            | names::ALIAS
            | names::ASMNAME
            | names::ASSEMBLER
            | names::COMPILERPROC
            | names::DEPRECATED
            | names::DISPID
            | names::DYNAMIC
            | names::ENUMERATOR
            | names::EXPERIMENTAL
            | names::EXPORT
            | names::EXTERNAL
            | names::FINAL
            | names::FORWARD
            | INLINE
            | names::INTERNCONST
            | names::INTERNPROC
            | names::INTERRUPT
            | names::IOCHECK
            | names::LEGACY
            | names::LOCAL
            | names::MESSAGE
            | names::NOINLINE
            | names::OVERLOAD
            | names::OVERRIDE
            | names::PLATFORM
            | names::REINTRODUCE
            | names::RTLPROC
            | names::SECTION
            | names::STATIC
            | names::UNIMPLEMENTED
            | names::UNSAFE
            | names::VIRTUAL
            | names::WEAKEXTERNAL
    )
}
