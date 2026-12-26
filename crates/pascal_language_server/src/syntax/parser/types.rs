use super::{
    super::{
        ast::{
            DeclarationId, DeclarationKind, ExpressionId, ExpressionKind, List, ModeSwitches,
            NameSegment, ProcedureDirective, ProcedureType, StructureKind, StructureType, TypeId,
            TypeKind, VariableDeclaration, VariableKind, Visibility, VisibilitySection,
        },
        name::{Name, names},
        token::{Keyword, TokenKind},
    },
    MAX_LOOKAHEAD, Parser, Scope,
    expressions::Level,
};

/// The kind of declarations which plain identifiers in a class body introduce.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MemberSection {
    Fields(VariableKind),
    Constants,
    Types,
}

impl Parser {
    pub(super) fn type_expression(&mut self) -> TypeId {
        let start = self.position;
        if self.next_kind() == TokenKind::Equal
            && self.kind == TokenKind::Identifier
            && self.is_next_line_item(start)
        {
            // The type is missing and this is the next declaration.
            self.error_expected("identifier");
            return self.push_type(start, TypeKind::Error);
        }
        self.parameter_type()
    }

    /// A type which may have a default value behind it.
    pub(super) fn parameter_type(&mut self) -> TypeId {
        let start = self.position;
        let is_missing = match self.kind {
            TokenKind::Identifier => {
                self.next_kind() == TokenKind::Colon && self.is_next_line_item(start)
            }
            TokenKind::Keyword(_) => self.at_unfinished_declaration(),
            _ => false,
        };
        if is_missing {
            self.error_expected("identifier");
            return self.push_type(start, TypeKind::Error);
        }
        if !self.enter() {
            return self.push_type(start, TypeKind::Error);
        }
        let ty = self.type_definition(start);
        self.leave();
        ty
    }

    fn type_definition(&mut self, start: usize) -> TypeId {
        let kind = match self.kind {
            TokenKind::Identifier => return self.identifier_type(start),
            TokenKind::Keyword(keyword) => match keyword {
                Keyword::String => {
                    self.bump();
                    let mut length = None;
                    if self.eat(TokenKind::LeftBracket) {
                        length = Some(self.expression());
                        self.expect(TokenKind::RightBracket);
                    }
                    TypeKind::String { length }
                }
                Keyword::Packed => {
                    self.bump();
                    return self.packed_type(start);
                }
                Keyword::Array => self.array_type(false),
                Keyword::Set => self.set_type(false),
                Keyword::File => {
                    self.bump();
                    let element = self
                        .eat_keyword(Keyword::Of)
                        .then(|| self.type_expression());
                    TypeKind::File { element }
                }
                Keyword::Record
                | Keyword::Class
                | Keyword::Object
                | Keyword::Interface
                | Keyword::DispInterface => return self.structure_type(start, false),
                Keyword::Procedure | Keyword::Function => {
                    self.bump();
                    return self.procedure_type(start, keyword == Keyword::Function);
                }
                Keyword::Type => {
                    self.bump();
                    if self.at_helper(self.position) {
                        self.bump();
                        self.structure(StructureKind::TypeHelper, false)
                    } else {
                        // `var X: type Integer` is not allowed, but its meaning is clear.
                        self.error_expected("identifier");
                        return self.type_definition(start);
                    }
                }
                Keyword::Nil | Keyword::Not => return self.subrange_type(start),
                _ => {
                    self.error_expected("identifier");
                    TypeKind::Error
                }
            },
            TokenKind::Caret => {
                self.bump();
                if self.at_type_boundary() {
                    self.error_expected("identifier");
                    let target = self.push_type(self.position, TypeKind::Error);
                    TypeKind::Pointer { target }
                } else {
                    let target = self.type_expression();
                    TypeKind::Pointer { target }
                }
            }
            TokenKind::LeftParen => {
                if self.at_parenthesized_bound() {
                    return self.subrange_type(start);
                }
                self.enumeration_type()
            }
            TokenKind::Integer
            | TokenKind::Float
            | TokenKind::String
            | TokenKind::Minus
            | TokenKind::Plus
            | TokenKind::At => return self.subrange_type(start),
            _ => {
                self.error_expected("identifier");
                TypeKind::Error
            }
        };
        self.push_type(start, kind)
    }

    fn at_type_boundary(&self) -> bool {
        matches!(
            self.kind,
            TokenKind::Semicolon
                | TokenKind::Comma
                | TokenKind::RightParen
                | TokenKind::RightBracket
                | TokenKind::EndOfFile
        ) || self.at_unfinished_declaration()
    }

    fn identifier_type(&mut self, start: usize) -> TypeId {
        match self.name_at(start) {
            _ if self.is_escaped(start) => {}
            names::BITPACKED
                if matches!(
                    self.next_kind(),
                    TokenKind::Keyword(
                        Keyword::Array
                            | Keyword::Record
                            | Keyword::Set
                            | Keyword::Object
                            | Keyword::Class
                            | Keyword::File
                    )
                ) =>
            {
                self.bump();
                return self.packed_type(start);
            }
            names::REFERENCE if self.next_kind() == TokenKind::Keyword(Keyword::To) => {
                self.bump();
                self.bump();
                let is_function = self.at_keyword(Keyword::Function);
                if is_function || self.at_keyword(Keyword::Procedure) {
                    self.bump();
                } else {
                    self.error_expected("PROCEDURE");
                }
                let ty = self.procedure_type(start, is_function);
                if let Some(node) = self.types.get_mut(ty)
                    && let TypeKind::Procedure(procedure) = &mut node.kind
                {
                    procedure.is_reference = true;
                }
                return ty;
            }
            names::CPPCLASS | names::OBJCCLASS | names::OBJCPROTOCOL | names::OBJCCATEGORY
                if !self.is_delphi_mode(start)
                    || self
                        .switches_at(start)
                        .switches
                        .contains(ModeSwitches::OBJECTIVE_C) =>
            {
                return self.structure_type(start, false);
            }
            _ => {}
        }

        let checkpoint = self.checkpoint();
        let segments = self.type_name();
        let is_expression = segments.iter().all(|segment| segment.arguments.is_empty())
            && matches!(
                self.kind,
                TokenKind::DotDot
                    | TokenKind::Plus
                    | TokenKind::Minus
                    | TokenKind::Star
                    | TokenKind::Slash
                    | TokenKind::LeftParen
                    | TokenKind::Keyword(
                        Keyword::Div
                            | Keyword::Mod
                            | Keyword::Shl
                            | Keyword::Shr
                            | Keyword::And
                            | Keyword::Or
                            | Keyword::Xor
                    )
            );
        if is_expression {
            self.rewind(&checkpoint);
            return self.subrange_type(start);
        }
        self.push_type(start, TypeKind::Named(segments))
    }

    /// `1..10`, or `AnsiString(1252)` which looks like the lower bound of a range.
    fn subrange_type(&mut self, start: usize) -> TypeId {
        let low = self.binary_expression(Level::Additive);
        if self.eat(TokenKind::DotDot) {
            let high = self.binary_expression(Level::Additive);
            return self.push_type(start, TypeKind::Subrange { low, high });
        }
        let call_argument =
            self.expressions
                .get(low)
                .and_then(|expression| match &expression.kind {
                    ExpressionKind::Call { arguments, .. } => {
                        Some(arguments.first().map(|argument| argument.value))
                    }
                    _ => None,
                });
        if let Some(length) = call_argument {
            return self.push_type(start, TypeKind::String { length });
        }
        self.error_expected("..");
        self.push_type(start, TypeKind::Error)
    }

    /// `(A + 1) * 2 .. 10` as opposed to `(A, B)`.
    fn at_parenthesized_bound(&self) -> bool {
        match self.next_kind() {
            TokenKind::Identifier => match self.kind_at(self.position + 2) {
                TokenKind::RightParen => matches!(
                    self.kind_at(self.position + 3),
                    TokenKind::DotDot
                        | TokenKind::Plus
                        | TokenKind::Minus
                        | TokenKind::Star
                        | TokenKind::Keyword(Keyword::Div | Keyword::Shl | Keyword::Shr)
                ),
                TokenKind::Comma
                | TokenKind::Equal
                | TokenKind::Assign
                | TokenKind::Semicolon
                | TokenKind::Identifier
                | TokenKind::EndOfFile => false,
                _ => true,
            },
            TokenKind::Integer
            | TokenKind::String
            | TokenKind::Minus
            | TokenKind::Plus
            | TokenKind::LeftParen => true,
            _ => false,
        }
    }

    /// `Foo.TBar<T>.TBaz`. The current token is an identifier.
    fn type_name(&mut self) -> Vec<NameSegment> {
        let mut segments = Vec::with_capacity(1);
        loop {
            if self.at_word(names::SPECIALIZE) && self.next_kind() == TokenKind::Identifier {
                self.bump();
            }
            let token = self.index();
            let is_name = match self.kind {
                TokenKind::Identifier => segments.is_empty() || !self.at_unfinished_declaration(),
                TokenKind::Keyword(_) => {
                    self.is_adjacent(self.position) && !self.at_keyword(Keyword::End)
                }
                _ => false,
            };
            if !is_name {
                self.error_expected("identifier");
                segments.push(NameSegment {
                    name: Name::EMPTY,
                    token,
                    arguments: List::default(),
                });
                return segments;
            }
            let name = self.name_at(self.position);
            self.bump();
            let arguments = match self.kind {
                TokenKind::Less => self.type_arguments(),
                TokenKind::NotEqual => {
                    // `TFoo<>` in `TypeInfo(TFoo<>)`
                    self.bump();
                    List::default()
                }
                _ => List::default(),
            };
            segments.push(NameSegment {
                name,
                token,
                arguments,
            });
            if !self.eat(TokenKind::Dot) {
                return segments;
            }
        }
    }

    /// `<Integer, TList<string>, 16>`
    pub(super) fn type_arguments(&mut self) -> List<TypeId> {
        self.bump();
        let mut arguments = Vec::new();
        if self.kind == TokenKind::Greater {
            self.bump();
            return List::default();
        }
        loop {
            let start = self.position;
            let argument = match self.kind {
                TokenKind::Integer
                | TokenKind::Float
                | TokenKind::String
                | TokenKind::Minus
                | TokenKind::LeftBracket
                | TokenKind::LeftParen
                | TokenKind::Keyword(Keyword::Nil) => {
                    let value = self.binary_expression(Level::Additive);
                    self.push_type(start, TypeKind::ConstantArgument(value))
                }
                TokenKind::Identifier if self.is_constant_expression_ahead() => {
                    let value = self.binary_expression(Level::Additive);
                    self.push_type(start, TypeKind::ConstantArgument(value))
                }
                _ => self.type_expression(),
            };
            arguments.push(argument);
            if !self.eat(TokenKind::Comma) {
                // `procedure TFoo<T; U>.Bar` separates like the declaration does.
                if self.kind == TokenKind::Semicolon && self.next_kind() == TokenKind::Identifier {
                    self.bump();
                    continue;
                }
                break;
            }
        }
        if self.kind == TokenKind::Colon {
            // The constraints of `procedure TFoo<T: class>.Bar` may be repeated.
            while matches!(
                self.kind,
                TokenKind::Colon
                    | TokenKind::Identifier
                    | TokenKind::Comma
                    | TokenKind::Semicolon
                    | TokenKind::Dot
                    | TokenKind::Keyword(Keyword::Class | Keyword::Record | Keyword::Constructor)
            ) {
                self.bump();
            }
        }
        self.expect_greater();
        arguments.into()
    }

    fn is_constant_expression_ahead(&self) -> bool {
        matches!(
            self.next_kind(),
            TokenKind::Plus
                | TokenKind::Minus
                | TokenKind::Star
                | TokenKind::Slash
                | TokenKind::LeftParen
                | TokenKind::Keyword(Keyword::Div | Keyword::Mod | Keyword::Shl | Keyword::Shr)
        )
    }

    fn packed_type(&mut self, start: usize) -> TypeId {
        let kind = match self.kind {
            TokenKind::Keyword(Keyword::Array) => self.array_type(true),
            TokenKind::Keyword(Keyword::Set) => self.set_type(true),
            TokenKind::Keyword(Keyword::Record | Keyword::Object | Keyword::Class) => {
                return self.structure_type(start, true);
            }
            TokenKind::Keyword(Keyword::File) => return self.type_definition(start),
            _ => {
                self.error_expected("RECORD");
                TypeKind::Error
            }
        };
        self.push_type(start, kind)
    }

    fn set_type(&mut self, packed: bool) -> TypeKind {
        self.bump();
        self.expect_keyword(Keyword::Of);
        let element = self.type_expression();
        TypeKind::Set { element, packed }
    }

    fn array_type(&mut self, packed: bool) -> TypeKind {
        self.bump();
        let mut indexes = Vec::new();
        if self.eat(TokenKind::LeftBracket) {
            loop {
                if self.kind == TokenKind::RightBracket {
                    self.error_expected("identifier");
                    break;
                }
                indexes.push(self.type_expression());
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::RightBracket);
        }
        self.expect_keyword(Keyword::Of);
        if indexes.is_empty() && self.eat_keyword(Keyword::Const) {
            return TypeKind::ArrayOfConst;
        }
        let element = self.type_expression();
        TypeKind::Array {
            indexes,
            element,
            packed,
        }
    }

    fn enumeration_type(&mut self) -> TypeKind {
        let scoped = self
            .switches_at(self.position)
            .switches
            .contains(ModeSwitches::SCOPED_ENUMS);
        self.bump();
        let mut values = Vec::new();
        loop {
            let start = self.position;
            let attributes = self.attributes();
            if self.kind != TokenKind::Identifier || self.at_unfinished_value() {
                self.error_expected("identifier");
                break;
            }
            let name = self.name_at(self.position);
            let name_token = self.position;
            self.bump();
            let kind = DeclarationKind::EnumerationValue { value: None };
            let id = self.push_declaration(start, name, name_token, kind);
            values.push(id);
            let mut value = None;
            if self.eat(TokenKind::Equal) || self.eat(TokenKind::Assign) {
                value = Some(self.with_parent(id, Self::expression));
            }
            self.finish_declaration(
                id,
                DeclarationKind::EnumerationValue { value },
                attributes,
                List::default(),
            );
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect(TokenKind::RightParen);
        TypeKind::Enumeration { values, scoped }
    }

    /// `(A, B,` followed by the next declaration on another line.
    fn at_unfinished_value(&self) -> bool {
        self.next_kind() == TokenKind::Equal
            && self.is_first_on_line(self.position)
            && match self.kind_at(self.position + 2) {
                TokenKind::Keyword(_) | TokenKind::Caret => true,
                TokenKind::LeftParen => {
                    self.kind_at(self.position + 3) == TokenKind::Identifier
                        && self.kind_at(self.position + 4) == TokenKind::Comma
                }
                _ => false,
            }
    }

    /// The part behind `procedure`/`function`. `start` is the start of the whole type.
    pub(super) fn procedure_type(&mut self, start: usize, is_function: bool) -> TypeId {
        let mut procedure = ProcedureType {
            is_function,
            parameters: Vec::new(),
            result: None,
            of_object: false,
            is_nested: false,
            is_reference: false,
            directives: List::default(),
        };
        if self.kind == TokenKind::LeftParen {
            procedure.parameters = self.parameters();
        }
        if self.eat(TokenKind::Colon) {
            if self.at_type_boundary() {
                self.error_expected("identifier");
            } else {
                procedure.result = Some(self.type_expression());
            }
        }
        loop {
            if self.at_keyword(Keyword::Of)
                && self.next_kind() == TokenKind::Keyword(Keyword::Object)
            {
                self.bump();
                self.bump();
                procedure.of_object = true;
            } else if self.at_is_nested() {
                self.bump();
                procedure.is_nested |= self.at_word(names::NESTED);
                self.bump();
            } else {
                break;
            }
        }
        self.push_type(start, TypeKind::Procedure(Box::new(procedure)))
    }

    fn at_is_nested(&self) -> bool {
        // `is` is no keyword without `{$MODESWITCH CLASS}`.
        self.name_at(self.position) == Name::of_keyword(Keyword::Is)
            && (self.is_word(self.position + 1, names::NESTED)
                || self.is_word(self.position + 1, names::CBLOCK))
    }

    // -----------------------------------------------------------------------------------------
    // Structures
    // -----------------------------------------------------------------------------------------

    fn structure_type(&mut self, start: usize, packed: bool) -> TypeId {
        let kind = match self.kind {
            TokenKind::Keyword(Keyword::Class) => {
                if self.next_kind() == TokenKind::Keyword(Keyword::Of) {
                    self.bump();
                    self.bump();
                    let target = self.type_expression();
                    return self.push_type(start, TypeKind::ClassReference { target });
                }
                StructureKind::Class
            }
            TokenKind::Keyword(Keyword::Object) => StructureKind::Object,
            TokenKind::Keyword(Keyword::Interface) => StructureKind::Interface,
            TokenKind::Keyword(Keyword::DispInterface) => StructureKind::DispInterface,
            TokenKind::Keyword(_) => StructureKind::Record,
            _ => match self.name_at(self.position) {
                names::CPPCLASS => StructureKind::CppClass,
                names::OBJCCLASS => StructureKind::ObjectiveCClass,
                names::OBJCPROTOCOL => StructureKind::ObjectiveCProtocol,
                _ => StructureKind::ObjectiveCCategory,
            },
        };
        self.bump();
        let kind = self.structure(kind, packed);
        self.push_type(start, kind)
    }

    /// The part behind `class`, `record`, ...
    fn structure(&mut self, kind: StructureKind, packed: bool) -> TypeKind {
        // The name of the type, or the variable, is on this line.
        let column = self.line_indentation(self.position.saturating_sub(1));
        let mut structure = StructureType {
            kind,
            packed,
            is_abstract: false,
            is_sealed: false,
            ancestors: Vec::new(),
            helper_for: None,
            guid: None,
            is_forward: false,
            members: Vec::new(),
            sections: Vec::new(),
            end_token: None,
            variant_selectors: List::default(),
            variant_labels: List::default(),
            directives: List::default(),
        };
        let mut directives = Vec::new();
        self.structure_header(&mut structure, &mut directives);

        let has_no_body = structure.kind != StructureKind::Record
            && (self.kind == TokenKind::Semicolon
                || (self.name_at(self.position) == names::DEPRECATED
                    && matches!(self.next_kind(), TokenKind::Semicolon | TokenKind::String)));
        if has_no_body {
            structure.is_forward = structure.ancestors.is_empty() && !structure.kind.is_helper();
            structure.directives = directives.into();
            return TypeKind::Structure(Box::new(structure));
        }

        if structure.kind.is_interface() && self.at_interface_identifier() {
            self.bump();
            structure.guid = Some(self.expression());
            self.expect(TokenKind::RightBracket);
        }

        let mut variants = Variants::default();
        self.members(&mut structure, &mut variants, column);
        structure.variant_selectors = variants.selectors.into();
        structure.variant_labels = variants.labels.into();

        self.synchronized();
        if self.at_keyword(Keyword::End) {
            structure.end_token = Some(self.index());
            self.bump();
        } else {
            self.error_expected("END");
        }
        if structure.kind == StructureKind::Record && self.at_word(names::ALIGN) {
            let start = self.position;
            self.bump();
            let alignment = self.expression();
            directives.push(ProcedureDirective {
                name: names::ALIGN,
                span: self.span_from(start),
                arguments: vec![alignment].into(),
            });
        }
        structure.directives = directives.into();
        TypeKind::Structure(Box::new(structure))
    }

    /// `helper` can be the name of a type too: `type TFoo = type helper;`
    pub(super) fn at_helper(&self, position: usize) -> bool {
        self.is_word(position, names::HELPER)
            && matches!(
                self.kind_at(position + 1),
                TokenKind::Keyword(Keyword::For) | TokenKind::LeftParen
            )
    }

    fn structure_header(
        &mut self,
        structure: &mut StructureType,
        directives: &mut Vec<ProcedureDirective>,
    ) {
        if self.at_helper(self.position) {
            self.bump();
            structure.kind = if structure.kind == StructureKind::Record {
                StructureKind::RecordHelper
            } else {
                StructureKind::ClassHelper
            };
        }
        self.structure_modifiers(structure, directives);
        if structure.kind != StructureKind::Record && self.eat(TokenKind::LeftParen) {
            loop {
                if self.kind == TokenKind::RightParen {
                    if !structure.ancestors.is_empty() {
                        self.error_expected("identifier");
                    }
                    break;
                }
                let is_member =
                    self.next_kind() == TokenKind::Colon && self.is_first_on_line(self.position);
                if self.kind != TokenKind::Identifier || is_member {
                    self.error_expected("identifier");
                    break;
                }
                structure.ancestors.push(self.type_expression());
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            if !self.expect(TokenKind::RightParen) {
                self.skip_to_closing_parenthesis();
            }
            self.structure_modifiers(structure, directives);
        }
        if structure.kind.is_helper() {
            if self.expect_keyword(Keyword::For) {
                structure.helper_for = Some(self.type_expression());
            }
        }
    }

    /// `abstract`, `sealed` and `external 'package' name 'Foo'`
    fn structure_modifiers(
        &mut self,
        structure: &mut StructureType,
        directives: &mut Vec<ProcedureDirective>,
    ) {
        if structure.kind == StructureKind::Record {
            return;
        }
        while self.kind == TokenKind::Identifier
            && !matches!(
                self.next_kind(),
                TokenKind::Colon | TokenKind::Comma | TokenKind::Equal
            )
        {
            let start = self.position;
            let name = self.name_at(start);
            match name {
                names::ABSTRACT => {
                    self.bump();
                    structure.is_abstract = true;
                }
                names::SEALED => {
                    self.bump();
                    structure.is_sealed = true;
                }
                names::EXTERNAL => {
                    self.bump();
                    let mut arguments = Vec::new();
                    if self.kind == TokenKind::String {
                        arguments.push(self.expression());
                    }
                    if self.eat_word(names::NAME) {
                        arguments.push(self.expression());
                    }
                    directives.push(ProcedureDirective {
                        name,
                        span: self.span_from(start),
                        arguments: arguments.into(),
                    });
                }
                _ => return,
            }
        }
    }

    /// Error recovery behind an unfinished list in parentheses.
    fn skip_to_closing_parenthesis(&mut self) {
        while !self.is_first_on_line(self.position) {
            match self.kind {
                TokenKind::RightParen => {
                    self.bump();
                    return;
                }
                TokenKind::Semicolon | TokenKind::EndOfFile | TokenKind::Keyword(_) => return,
                _ => self.bump(),
            }
        }
    }

    /// `['{00000000-0000-0000-C000-000000000046}']` or a constant with it.
    fn at_interface_identifier(&self) -> bool {
        self.kind == TokenKind::LeftBracket
            && (self.next_kind() == TokenKind::String
                || !self
                    .switches_at(self.position)
                    .switches
                    .contains(ModeSwitches::PREFIXED_ATTRIBUTES))
    }

    /// The visibility which the current word starts, and the number of its tokens.
    pub(super) fn at_visibility(&self) -> Option<(Visibility, usize)> {
        if self.kind != TokenKind::Identifier {
            return None;
        }
        let visibility = match self.name_at(self.position) {
            names::PRIVATE => Visibility::Private,
            names::PROTECTED => Visibility::Protected,
            names::PUBLIC => Visibility::Public,
            names::PUBLISHED => Visibility::Published,
            names::AUTOMATED => Visibility::Automated,
            names::REQUIRED => Visibility::Required,
            names::OPTIONAL => Visibility::Optional,
            names::STRICT => {
                let visibility = match self.name_at(self.position + 1) {
                    names::PRIVATE => Visibility::StrictPrivate,
                    names::PROTECTED => Visibility::StrictProtected,
                    _ => return None,
                };
                return Some((visibility, 2));
            }
            _ => return None,
        };
        let is_name = matches!(
            self.next_kind(),
            TokenKind::Colon
                | TokenKind::Comma
                | TokenKind::Equal
                | TokenKind::Assign
                | TokenKind::Dot
                | TokenKind::LeftParen
        ) || self.is_escaped(self.position);
        (!is_name).then_some((visibility, 1))
    }

    fn open_section(
        &mut self,
        structure: &mut StructureType,
        start: usize,
        visibility: Visibility,
        explicit: bool,
    ) {
        self.close_section(structure, start);
        self.visibility = visibility;
        structure.sections.push(VisibilitySection {
            visibility,
            span: self.span_from(start),
            explicit,
        });
    }

    fn close_section(&mut self, structure: &mut StructureType, end: usize) {
        if let Some(section) = structure.sections.last_mut() {
            section.span.end = super::TokenIndex(end as u32);
        }
    }

    /// Everything up to the `end` of a structure. `column` is the indentation of its first line.
    fn members(&mut self, structure: &mut StructureType, variants: &mut Variants, column: usize) {
        let outer_visibility = self.visibility;
        let default_visibility = if structure.kind == StructureKind::Class {
            Visibility::Published
        } else {
            Visibility::Public
        };
        self.visibility = default_visibility;
        let default_section = MemberSection::Fields(VariableKind::Field);
        let mut section = default_section;
        let mut interrupted_section = default_section;

        loop {
            self.synchronized();
            let start = self.position;
            if self.kind == TokenKind::Semicolon {
                self.error_expected("identifier");
                self.bump();
                continue;
            }
            // Free Pascal lets a `type` section go on behind methods.
            if section == default_section
                && self.kind == TokenKind::Identifier
                && self.next_kind() == TokenKind::Equal
            {
                section = interrupted_section;
            }
            if self.at_members_end(section, column) {
                break;
            }
            if let Some((visibility, length)) = self.at_visibility()
                && (!matches!(visibility, Visibility::Required | Visibility::Optional)
                    || structure.kind == StructureKind::ObjectiveCProtocol)
            {
                self.open_section(structure, start, visibility, true);
                for _ in 0..length {
                    self.bump();
                }
                section = default_section;
                interrupted_section = default_section;
                continue;
            }
            if structure.sections.is_empty() {
                self.open_section(structure, start, default_visibility, false);
            }

            let attributes = self.attributes();
            match self.kind {
                TokenKind::Keyword(Keyword::Class)
                    if matches!(
                        self.next_kind(),
                        TokenKind::Keyword(
                            Keyword::Var | Keyword::ThreadVar | Keyword::Const | Keyword::Type
                        )
                    ) =>
                {
                    self.bump();
                    section = match self.kind {
                        TokenKind::Keyword(Keyword::Const) => MemberSection::Constants,
                        TokenKind::Keyword(Keyword::Type) => MemberSection::Types,
                        _ => MemberSection::Fields(VariableKind::ClassVariable),
                    };
                    self.bump();
                }
                TokenKind::Keyword(Keyword::Class)
                    if self.next_kind() == TokenKind::Keyword(Keyword::Property) =>
                {
                    self.bump();
                    let member = self.property_declaration(start, attributes, true);
                    structure.members.push(member);
                    section = default_section;
                }
                TokenKind::Keyword(
                    Keyword::Procedure
                    | Keyword::Function
                    | Keyword::Constructor
                    | Keyword::Destructor
                    | Keyword::Class,
                ) => {
                    let member = self.procedure_declaration(start, attributes, Scope::Member);
                    structure.members.push(member);
                    if section != default_section {
                        interrupted_section = section;
                        section = default_section;
                    }
                }
                TokenKind::Keyword(Keyword::Property) => {
                    let member = self.property_declaration(start, attributes, false);
                    structure.members.push(member);
                    section = default_section;
                }
                TokenKind::Keyword(Keyword::Var) => {
                    self.bump();
                    section = MemberSection::Fields(VariableKind::Field);
                }
                TokenKind::Keyword(Keyword::ThreadVar) => {
                    self.bump();
                    section = MemberSection::Fields(VariableKind::ClassVariable);
                }
                TokenKind::Keyword(Keyword::Const) => {
                    self.bump();
                    section = MemberSection::Constants;
                }
                TokenKind::Keyword(Keyword::Type) => {
                    self.bump();
                    section = MemberSection::Types;
                }
                TokenKind::Keyword(Keyword::Case) => {
                    self.variant_part(structure, variants);
                }
                TokenKind::Identifier => {
                    self.identifier_member(start, attributes, section, structure);
                }
                _ => {
                    self.error_expected("identifier");
                    self.bump();
                    self.skip_to_declaration();
                }
            }
            if self.position == start {
                self.bump();
            }
        }
        self.close_section(structure, self.position);
        self.visibility = outer_visibility;
    }

    fn identifier_member(
        &mut self,
        start: usize,
        attributes: List<ExpressionId>,
        section: MemberSection,
        structure: &mut StructureType,
    ) {
        let next = self.next_kind();
        if self.at_word(names::GENERIC)
            && matches!(
                next,
                TokenKind::Keyword(Keyword::Procedure | Keyword::Function | Keyword::Class)
            )
        {
            let member = self.procedure_declaration(start, attributes, Scope::Member);
            structure.members.push(member);
            return;
        }
        if self.at_word(names::FINAL)
            && matches!(
                next,
                TokenKind::Identifier | TokenKind::Keyword(Keyword::Var | Keyword::Class)
            )
        {
            // Fields of Java classes.
            self.bump();
            return;
        }
        match section {
            MemberSection::Types if next != TokenKind::Colon && next != TokenKind::Comma => {
                self.type_declaration(start, attributes, &mut structure.members);
            }
            MemberSection::Constants if next != TokenKind::Comma => {
                self.constant_declaration(Scope::Member, false, true, &mut structure.members);
            }
            MemberSection::Fields(kind) => {
                self.variable_declaration(
                    start,
                    attributes,
                    Scope::Member,
                    kind,
                    &mut structure.members,
                );
            }
            MemberSection::Types | MemberSection::Constants => {
                self.variable_declaration(
                    start,
                    attributes,
                    Scope::Member,
                    VariableKind::Field,
                    &mut structure.members,
                );
            }
        }
    }

    /// The `end` of the structure, or something that can not be inside of one because the `end` is
    /// missing.
    fn at_members_end(&self, section: MemberSection, column: usize) -> bool {
        match self.kind {
            TokenKind::EndOfFile => true,
            TokenKind::Keyword(keyword) => match keyword {
                Keyword::End
                | Keyword::Implementation
                | Keyword::Initialization
                | Keyword::Finalization
                | Keyword::Uses
                | Keyword::ResourceString
                | Keyword::Exports
                | Keyword::Begin
                | Keyword::Interface
                | Keyword::Program
                | Keyword::Unit
                | Keyword::Library
                | Keyword::Label => true,
                Keyword::Procedure
                | Keyword::Function
                | Keyword::Constructor
                | Keyword::Destructor => {
                    self.is_method_implementation(self.position + 1)
                        || (self.indentation_recovery
                            && self.is_outdented(self.position, column.saturating_sub(1)))
                }
                Keyword::Class => {
                    matches!(
                        self.next_kind(),
                        TokenKind::Keyword(
                            Keyword::Procedure
                                | Keyword::Function
                                | Keyword::Constructor
                                | Keyword::Destructor
                        )
                    ) && self.is_method_implementation(self.position + 2)
                        || self.is_word(self.position + 1, names::OPERATOR)
                            && self.is_method_implementation(self.position + 2)
                }
                Keyword::Type | Keyword::Const | Keyword::Var | Keyword::ThreadVar => {
                    self.indentation_recovery
                        && self.is_outdented(self.position, column.saturating_sub(1))
                }
                _ => false,
            },
            TokenKind::Identifier => match self.next_kind() {
                TokenKind::Equal => {
                    matches!(section, MemberSection::Fields(_))
                        || (self.indentation_recovery && self.is_outdented(self.position, column))
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// The implementation of a method in the interface of a unit which has no `implementation`
    /// keyword yet.
    pub(super) fn at_unmarked_implementation(&self) -> bool {
        if self.limit != self.stream.tokens.len() {
            return false;
        }
        match self.kind {
            TokenKind::Keyword(Keyword::Class) => self.is_method_implementation(self.position + 2),
            TokenKind::Keyword(
                Keyword::Procedure | Keyword::Function | Keyword::Constructor | Keyword::Destructor,
            ) => self.is_method_implementation(self.position + 1),
            _ => false,
        }
    }

    /// `procedure TFoo.Bar;`, but not the resolution clause `procedure IFoo.Bar = Baz;`.
    fn is_method_implementation(&self, position: usize) -> bool {
        if !self.is_qualified_procedure(position) {
            return false;
        }
        (position..position + MAX_LOOKAHEAD)
            .map(|position| self.kind_at(position))
            .take_while(|kind| {
                !matches!(
                    kind,
                    TokenKind::Semicolon | TokenKind::LeftParen | TokenKind::EndOfFile
                )
            })
            .all(|kind| kind != TokenKind::Equal)
    }

    /// `case Kind: Integer of 0: (A: Integer); 1: (B: Single);`
    fn variant_part(&mut self, structure: &mut StructureType, variants: &mut Variants) {
        self.bump();
        if !self.enter() {
            return;
        }
        if self.kind == TokenKind::Identifier && self.next_kind() == TokenKind::Colon {
            let start = self.position;
            let mut selector = VariableDeclaration {
                kind: VariableKind::Field,
                ty: None,
                value: None,
                absolute: None,
                directives: List::default(),
            };
            let name = self.name_at(start);
            let kind = DeclarationKind::Variable(selector.clone());
            let id: DeclarationId = self.push_declaration(start, name, start, kind);
            structure.members.push(id);
            self.bump();
            self.bump();
            let ty = self.with_parent(id, Self::type_expression);
            variants.selectors.push(ty);
            selector.ty = Some(ty);
            self.finish_declaration(
                id,
                DeclarationKind::Variable(selector),
                List::default(),
                List::default(),
            );
        } else {
            variants.selectors.push(self.type_expression());
        }
        self.expect_keyword(Keyword::Of);

        loop {
            self.synchronized();
            while self.eat(TokenKind::Semicolon) {}
            if matches!(
                self.kind,
                TokenKind::Keyword(Keyword::End) | TokenKind::RightParen | TokenKind::EndOfFile
            ) {
                break;
            }
            let start = self.position;
            loop {
                variants.labels.push(self.range_expression());
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::Colon);
            if !self.expect(TokenKind::LeftParen) {
                if self.position == start {
                    self.bump();
                }
                if self.at_variant_boundary() {
                    break;
                }
                self.skip_to_declaration();
                continue;
            }
            self.variant_fields(structure, variants);
            if !self.expect(TokenKind::RightParen) && self.at_variant_boundary() {
                break;
            }
            if !self.eat(TokenKind::Semicolon)
                && !matches!(
                    self.kind,
                    TokenKind::Keyword(Keyword::End) | TokenKind::RightParen
                )
            {
                self.error_expected(";");
                if self.at_variant_boundary() {
                    break;
                }
            }
        }
        self.leave();
    }

    fn at_variant_boundary(&self) -> bool {
        match self.kind {
            TokenKind::EndOfFile => true,
            TokenKind::Keyword(
                Keyword::Type
                | Keyword::Var
                | Keyword::Const
                | Keyword::Procedure
                | Keyword::Function
                | Keyword::Implementation
                | Keyword::Begin
                | Keyword::End,
            ) => true,
            TokenKind::Identifier => {
                self.next_kind() == TokenKind::Equal && self.is_first_on_line(self.position)
            }
            _ => false,
        }
    }

    fn variant_fields(&mut self, structure: &mut StructureType, variants: &mut Variants) {
        loop {
            self.synchronized();
            let start = self.position;
            let attributes = self.attributes();
            match self.kind {
                TokenKind::Semicolon => self.bump(),
                TokenKind::Keyword(Keyword::Case) => self.variant_part(structure, variants),
                TokenKind::Identifier if self.next_kind() != TokenKind::Equal => {
                    self.variable_declaration(
                        start,
                        attributes,
                        Scope::Member,
                        VariableKind::Field,
                        &mut structure.members,
                    );
                }
                _ => return,
            }
            if self.position == start {
                return;
            }
        }
    }
}

#[derive(Default)]
struct Variants {
    selectors: Vec<TypeId>,
    labels: Vec<ExpressionId>,
}
