//! Renders a syntax tree as normalized, fully parenthesized Pascal, for tests and for looking at
//! what the parser made of a file.

use super::{
    ast::{
        Argument, AssignmentOperator, BinaryOperator, DeclarationId, DeclarationKind, ExpressionId,
        ExpressionKind, ForVariable, NameSegment, ParameterModifier, ParsedUnit,
        ProcedureDirective, ProcedureKind, Section, StatementId, StatementKind, StructureKind,
        StructureType, TypeId, TypeKind, UnaryOperator, UsesKind, VariableKind, Visibility,
    },
    name::Name,
    token::TokenIndex,
};

const MISSING: &str = "<missing>";
const ERROR: &str = "<error>";

/// The whole unit, without its errors.
pub fn dump(unit: &ParsedUnit) -> String {
    let mut dumper = Dumper::new(unit);
    let name = unit
        .name
        .as_ref()
        .map(|name| dumper.qualified(&name.parts))
        .unwrap_or_default();
    let hints = dumper.directives(&unit.hints);
    let kind = format!("{:?}", unit.kind).to_lowercase();
    dumper.line(format!("{kind} {name}{hints}").trim_end());
    if let Some(section) = &unit.interface {
        dumper.section("interface", section);
    }
    if let Some(section) = &unit.implementation {
        dumper.section("implementation", section);
    }
    if let Some(statement) = unit.initialization {
        dumper.line("initialization");
        dumper.nested(|this| this.statement(statement));
    }
    if let Some(statement) = unit.finalization {
        dumper.line("finalization");
        dumper.nested(|this| this.statement(statement));
    }
    dumper.output
}

/// A single expression.
pub fn dump_expression(unit: &ParsedUnit, expression: ExpressionId) -> String {
    Dumper::new(unit).expression(expression)
}

/// A single type. The members of structures are left out.
pub fn dump_type(unit: &ParsedUnit, ty: TypeId) -> String {
    Dumper::new(unit).type_expression(ty)
}

struct Dumper<'a> {
    unit: &'a ParsedUnit,
    output: String,
    indentation: usize,
}

impl<'a> Dumper<'a> {
    fn new(unit: &'a ParsedUnit) -> Self {
        Self {
            unit,
            output: String::new(),
            indentation: 0,
        }
    }

    fn line(&mut self, text: impl AsRef<str>) {
        for _ in 0..self.indentation {
            self.output.push_str("  ");
        }
        self.output.push_str(text.as_ref());
        self.output.push('\n');
    }

    fn nested(&mut self, dump: impl FnOnce(&mut Self)) {
        self.indentation += 1;
        dump(self);
        self.indentation -= 1;
    }

    fn text(&self, token: TokenIndex) -> &'a str {
        self.unit.token_text(token)
    }

    /// The spelling in the source, or the name for something that comes from a macro.
    fn spelling(&self, name: Name, token: TokenIndex) -> &'a str {
        if name.is_empty() {
            return MISSING;
        }
        let text = self.text(token);
        if Name::new(text.trim_start_matches('&')) == name {
            text
        } else {
            name.as_str()
        }
    }

    fn qualified(&self, parts: &[TokenIndex]) -> String {
        let parts: Vec<_> = parts.iter().map(|part| self.text(*part)).collect();
        parts.join(".")
    }

    fn list<T: Copy>(&self, items: &[T], render: impl Fn(T) -> String) -> String {
        let items: Vec<_> = items.iter().map(|item| render(*item)).collect();
        items.join(", ")
    }

    fn section(&mut self, title: &str, section: &Section) {
        self.line(title);
        self.nested(|this| {
            for clause in &section.uses {
                let keyword = match clause.kind {
                    UsesKind::Uses => "uses",
                    UsesKind::Requires => "requires",
                    UsesKind::Contains => "contains",
                };
                let units: Vec<_> = clause
                    .units
                    .iter()
                    .map(|unit| {
                        let mut text = this.qualified(&unit.name.parts);
                        if let Some(file) = unit.in_file {
                            text.push_str(" in ");
                            text.push_str(this.text(file));
                        }
                        text
                    })
                    .collect();
                this.line(format!("{keyword} {}", units.join(", ")));
            }
            this.declarations(&section.declarations);
            if !section.exports.is_empty() {
                let exports = this.list(&section.exports, |id| this.expression(id));
                this.line(format!("exports {exports}"));
            }
        });
    }

    // -----------------------------------------------------------------------------------------
    // Declarations
    // -----------------------------------------------------------------------------------------

    fn declarations(&mut self, declarations: &[DeclarationId]) {
        for id in declarations {
            self.declaration(*id);
        }
    }

    fn declaration(&mut self, id: DeclarationId) {
        let Some(declaration) = self.unit.declarations.get(id) else {
            return;
        };
        if !declaration.attributes.is_empty() {
            let attributes = self.list(&declaration.attributes, |id| self.expression(id));
            self.line(format!("[{attributes}]"));
        }
        let hints = self.directives(&declaration.hints);
        let name = self.spelling(declaration.name, declaration.name_token);
        match &declaration.kind {
            DeclarationKind::Type(definition) => {
                let mut text = format!(
                    "type {name}{} = ",
                    self.type_parameters(&definition.type_parameters)
                );
                if definition.distinct {
                    text.push_str("type ");
                }
                match definition.definition {
                    Some(ty) => text.push_str(&self.type_expression(ty)),
                    None => text.push_str(MISSING),
                }
                self.line(text + &hints);
                if let Some(ty) = definition.definition {
                    self.members_of(ty);
                }
            }
            DeclarationKind::Constant(constant) => {
                let keyword = if constant.is_resource_string {
                    "resourcestring"
                } else {
                    "const"
                };
                let mut text = format!("{keyword} {name}");
                self.typed(&mut text, constant.ty);
                if let Some(value) = constant.value {
                    write_part(&mut text, " = ", &self.expression(value));
                }
                self.line(text + &hints);
                self.members_of_optional(constant.ty);
            }
            DeclarationKind::Variable(variable) => {
                let keyword = match variable.kind {
                    VariableKind::Variable => "var",
                    VariableKind::ThreadVariable => "threadvar",
                    VariableKind::Field => "field",
                    VariableKind::ClassVariable => "class var",
                    VariableKind::Inline => "inline var",
                    VariableKind::InlineConstant => "inline const",
                    VariableKind::ExceptionVariable => "on",
                };
                let mut text = format!("{keyword} {name}");
                self.typed(&mut text, variable.ty);
                if let Some(value) = variable.value {
                    write_part(&mut text, " = ", &self.expression(value));
                }
                if let Some(address) = variable.absolute {
                    write_part(&mut text, " absolute ", &self.expression(address));
                }
                text.push_str(&self.directives(&variable.directives));
                self.line(text + &hints);
                self.members_of_optional(variable.ty);
            }
            DeclarationKind::Procedure(procedure) => {
                let mut text = String::new();
                if procedure.is_generic {
                    text.push_str("generic ");
                }
                if procedure.is_class_member {
                    text.push_str("class ");
                }
                text.push_str(match procedure.kind {
                    ProcedureKind::Procedure => "procedure ",
                    ProcedureKind::Function => "function ",
                    ProcedureKind::Constructor => "constructor ",
                    ProcedureKind::Destructor => "destructor ",
                    ProcedureKind::Operator => "operator ",
                });
                for segment in &procedure.qualifier {
                    write_part(&mut text, &self.segment(segment), ".");
                }
                text.push_str(if procedure.kind == ProcedureKind::Operator {
                    declaration.name.as_str()
                } else {
                    name
                });
                text.push_str(&self.type_parameters(&procedure.type_parameters));
                if !procedure.parameters.is_empty() {
                    write_part(&mut text, &self.parameters(&procedure.parameters), "");
                }
                if let Some(result) = procedure.result {
                    text.push_str(": ");
                    if let Some(name) = procedure
                        .result_name
                        .and_then(|id| self.unit.declarations.get(id))
                    {
                        write_part(&mut text, name.name.as_str(), ": ");
                    }
                    text.push_str(&self.type_expression(result));
                }
                if let Some(target) = procedure.resolution_target {
                    write_part(&mut text, " = ", self.text(target));
                }
                text.push_str(&self.directives(&procedure.directives));
                self.line(text + &hints);
                if let Some(body) = &procedure.body {
                    self.nested(|this| {
                        this.declarations(&body.declarations);
                        this.statement(body.block);
                    });
                }
            }
            DeclarationKind::Property(property) => {
                let mut text = String::new();
                if property.is_class_member {
                    text.push_str("class ");
                }
                write_part(&mut text, "property ", name);
                if !property.parameters.is_empty() {
                    let parameters = self.parameters(&property.parameters);
                    let parameters = parameters.trim_matches(['(', ')']);
                    write_part(&mut text, "[", parameters);
                    text.push(']');
                }
                self.typed(&mut text, property.ty);
                for (keyword, value) in [
                    (" index ", property.index),
                    (" read ", property.read),
                    (" write ", property.write),
                    (" stored ", property.stored),
                    (" default ", property.default),
                ] {
                    if let Some(value) = value {
                        write_part(&mut text, keyword, &self.expression(value));
                    }
                }
                if property.no_default {
                    text.push_str(" nodefault");
                }
                if !property.implements.is_empty() {
                    let interfaces = self.list(&property.implements, |id| self.type_expression(id));
                    write_part(&mut text, " implements ", &interfaces);
                }
                if property.is_default_array {
                    text.push_str("; default");
                }
                text.push_str(&self.directives(&property.directives));
                self.line(text + &hints);
            }
            DeclarationKind::Label => {
                self.line(format!("label {}", self.text(declaration.name_token)))
            }
            DeclarationKind::TypeParameter(_)
            | DeclarationKind::Parameter(_)
            | DeclarationKind::EnumerationValue { .. } => self.line(name),
        }
    }

    fn typed(&self, text: &mut String, ty: Option<TypeId>) {
        if let Some(ty) = ty {
            write_part(text, ": ", &self.type_expression(ty));
        }
    }

    fn directives(&self, directives: &[ProcedureDirective]) -> String {
        let mut text = String::new();
        for directive in directives {
            write_part(&mut text, "; ", directive.name.as_str());
            if !directive.arguments.is_empty() {
                let arguments = self.list(&directive.arguments, |id| self.expression(id));
                write_part(&mut text, " ", &arguments);
            }
        }
        text
    }

    fn type_parameters(&self, parameters: &[DeclarationId]) -> String {
        if parameters.is_empty() {
            return String::new();
        }
        let parameters = self.list(parameters, |id| {
            let Some(declaration) = self.unit.declarations.get(id) else {
                return String::new();
            };
            let mut text = self
                .spelling(declaration.name, declaration.name_token)
                .to_string();
            if let DeclarationKind::TypeParameter(parameter) = &declaration.kind {
                let mut constraints: Vec<String> = Vec::new();
                for (is_set, word) in [
                    (parameter.is_class, "class"),
                    (parameter.is_record, "record"),
                    (parameter.has_constructor, "constructor"),
                    (parameter.is_interface, "interface"),
                    (parameter.is_unmanaged, "unmanaged"),
                ] {
                    if is_set {
                        constraints.push(word.to_string());
                    }
                }
                constraints.extend(
                    parameter
                        .constraints
                        .iter()
                        .chain(&parameter.constant_type)
                        .map(|ty| self.type_expression(*ty)),
                );
                if parameter.constant_type.is_some() {
                    text.insert_str(0, "const ");
                }
                if !constraints.is_empty() {
                    write_part(&mut text, ": ", &constraints.join(" + "));
                }
            }
            text
        });
        format!("<{parameters}>")
    }

    fn parameters(&self, parameters: &[DeclarationId]) -> String {
        let parameters: Vec<_> = parameters
            .iter()
            .filter_map(|id| self.unit.declarations.get(*id))
            .map(|declaration| {
                let mut text = String::new();
                if !declaration.attributes.is_empty() {
                    let attributes = self.list(&declaration.attributes, |id| self.expression(id));
                    write_part(&mut text, "[", &attributes);
                    text.push_str("] ");
                }
                if let DeclarationKind::Parameter(parameter) = &declaration.kind {
                    text.push_str(match parameter.modifier {
                        ParameterModifier::Value => "",
                        ParameterModifier::Const => "const ",
                        ParameterModifier::Var => "var ",
                        ParameterModifier::Out => "out ",
                        ParameterModifier::ConstRef => "constref ",
                    });
                    text.push_str(self.spelling(declaration.name, declaration.name_token));
                    self.typed(&mut text, parameter.ty);
                    if let Some(default) = parameter.default {
                        write_part(&mut text, " = ", &self.expression(default));
                    }
                }
                text
            })
            .collect();
        format!("({})", parameters.join("; "))
    }

    fn members_of_optional(&mut self, ty: Option<TypeId>) {
        if let Some(ty) = ty {
            self.members_of(ty);
        }
    }

    /// The members of the structure which a declaration defines, possibly inside of a pointer or
    /// array.
    fn members_of(&mut self, ty: TypeId) {
        let Some(node) = self.unit.types.get(ty) else {
            return;
        };
        match &node.kind {
            TypeKind::Structure(structure) => self.nested(|this| this.members(structure)),
            TypeKind::Array { element, .. } => self.members_of(*element),
            TypeKind::Pointer { target } => self.members_of(*target),
            _ => {}
        }
    }

    fn members(&mut self, structure: &StructureType) {
        let mut sections = structure.sections.iter().peekable();
        for member in &structure.members {
            let start = self
                .unit
                .declarations
                .get(*member)
                .map(|declaration| declaration.span.start);
            while let Some(section) = sections.next_if(|section| Some(section.span.start) <= start)
            {
                self.visibility(section.visibility, section.explicit);
            }
            self.declaration(*member);
        }
        for section in sections {
            self.visibility(section.visibility, section.explicit);
        }
    }

    fn visibility(&mut self, visibility: Visibility, explicit: bool) {
        if explicit {
            self.line(match visibility {
                Visibility::StrictPrivate => "strict private",
                Visibility::Private => "private",
                Visibility::StrictProtected => "strict protected",
                Visibility::Protected => "protected",
                Visibility::Public => "public",
                Visibility::Published => "published",
                Visibility::Automated => "automated",
                Visibility::Required => "required",
                Visibility::Optional => "optional",
            });
        }
    }

    // -----------------------------------------------------------------------------------------
    // Types
    // -----------------------------------------------------------------------------------------

    fn segment(&self, segment: &NameSegment) -> String {
        let mut text = self.spelling(segment.name, segment.token).to_string();
        if !segment.arguments.is_empty() {
            let arguments = self.list(&segment.arguments, |id| self.type_expression(id));
            write_part(&mut text, "<", &arguments);
            text.push('>');
        }
        text
    }

    fn type_expression(&self, ty: TypeId) -> String {
        let Some(node) = self.unit.types.get(ty) else {
            return ERROR.into();
        };
        let packed = |packed: &bool| if *packed { "packed " } else { "" };
        match &node.kind {
            TypeKind::Named(segments) => {
                let segments: Vec<_> = segments
                    .iter()
                    .map(|segment| self.segment(segment))
                    .collect();
                segments.join(".")
            }
            TypeKind::String { length: None } => "string".into(),
            TypeKind::String {
                length: Some(length),
            } => format!("string[{}]", self.expression(*length)),
            TypeKind::Subrange { low, high } => {
                format!("{}..{}", self.expression(*low), self.expression(*high))
            }
            TypeKind::Enumeration { values, scoped } => {
                let values = self.list(values, |id| {
                    let Some(declaration) = self.unit.declarations.get(id) else {
                        return String::new();
                    };
                    let mut text = self
                        .spelling(declaration.name, declaration.name_token)
                        .to_string();
                    if let DeclarationKind::EnumerationValue { value: Some(value) } =
                        declaration.kind
                    {
                        write_part(&mut text, " = ", &self.expression(value));
                    }
                    text
                });
                let scoped = if *scoped { "scoped " } else { "" };
                format!("{scoped}({values})")
            }
            TypeKind::Set {
                element,
                packed: is_packed,
            } => format!(
                "{}set of {}",
                packed(is_packed),
                self.type_expression(*element)
            ),
            TypeKind::Array {
                indexes,
                element,
                packed: is_packed,
            } => {
                let mut text = format!("{}array", packed(is_packed));
                if !indexes.is_empty() {
                    let indexes = self.list(indexes, |id| self.type_expression(id));
                    write_part(&mut text, "[", &indexes);
                    text.push(']');
                }
                write_part(&mut text, " of ", &self.type_expression(*element));
                text
            }
            TypeKind::ArrayOfConst => "array of const".into(),
            TypeKind::File { element: None } => "file".into(),
            TypeKind::File {
                element: Some(element),
            } => format!("file of {}", self.type_expression(*element)),
            TypeKind::Pointer { target } => format!("^{}", self.type_expression(*target)),
            TypeKind::Procedure(procedure) => {
                let mut text = String::new();
                if procedure.is_reference {
                    text.push_str("reference to ");
                }
                text.push_str(if procedure.is_function {
                    "function"
                } else {
                    "procedure"
                });
                if !procedure.parameters.is_empty() {
                    text.push_str(&self.parameters(&procedure.parameters));
                }
                self.typed(&mut text, procedure.result);
                if procedure.of_object {
                    text.push_str(" of object");
                }
                if procedure.is_nested {
                    text.push_str(" is nested");
                }
                text.push_str(&self.directives(&procedure.directives));
                text
            }
            TypeKind::Structure(structure) => self.structure(structure),
            TypeKind::ClassReference { target } => {
                format!("class of {}", self.type_expression(*target))
            }
            TypeKind::ConstantArgument(value) => self.expression(*value),
            TypeKind::Error => ERROR.into(),
        }
    }

    fn structure(&self, structure: &StructureType) -> String {
        let mut text = String::new();
        if structure.packed {
            text.push_str("packed ");
        }
        text.push_str(match structure.kind {
            StructureKind::Class => "class",
            StructureKind::Object => "object",
            StructureKind::Record => "record",
            StructureKind::Interface => "interface",
            StructureKind::DispInterface => "dispinterface",
            StructureKind::ClassHelper => "class helper",
            StructureKind::RecordHelper => "record helper",
            StructureKind::TypeHelper => "type helper",
            StructureKind::ObjectiveCClass => "objcclass",
            StructureKind::ObjectiveCCategory => "objccategory",
            StructureKind::ObjectiveCProtocol => "objcprotocol",
            StructureKind::CppClass => "cppclass",
        });
        if structure.is_abstract {
            text.push_str(" abstract");
        }
        if structure.is_sealed {
            text.push_str(" sealed");
        }
        if !structure.ancestors.is_empty() {
            let ancestors = self.list(&structure.ancestors, |id| self.type_expression(id));
            write_part(&mut text, "(", &ancestors);
            text.push(')');
        }
        if let Some(ty) = structure.helper_for {
            write_part(&mut text, " for ", &self.type_expression(ty));
        }
        if let Some(guid) = structure.guid {
            write_part(&mut text, " ", &self.expression(guid));
        }
        text.push_str(&self.directives(&structure.directives));
        if structure.is_forward {
            text.push_str(" forward");
        }
        if !structure.variant_labels.is_empty() {
            let selectors = self.list(&structure.variant_selectors, |id| self.type_expression(id));
            let labels = self.list(&structure.variant_labels, |id| self.expression(id));
            write_part(&mut text, " case ", &selectors);
            write_part(&mut text, " of ", &labels);
        }
        text
    }

    // -----------------------------------------------------------------------------------------
    // Statements
    // -----------------------------------------------------------------------------------------

    /// The statement as the branch of another one.
    fn branch(&mut self, statement: StatementId) {
        self.nested(|this| this.statement(statement));
    }

    fn statement(&mut self, id: StatementId) {
        let Some(statement) = self.unit.statements.get(id) else {
            return;
        };
        match &statement.kind {
            StatementKind::Empty => self.line(";"),
            StatementKind::Expression(expression) => {
                let text = self.expression(*expression);
                self.line(text);
            }
            StatementKind::Assignment {
                operator,
                target,
                value,
            } => {
                let operator = match operator {
                    AssignmentOperator::Assign => ":=",
                    AssignmentOperator::Add => "+=",
                    AssignmentOperator::Subtract => "-=",
                    AssignmentOperator::Multiply => "*=",
                    AssignmentOperator::Divide => "/=",
                };
                let target = self.expression(*target);
                let value = self.expression(*value);
                self.line(format!("{target} {operator} {value}"));
            }
            StatementKind::Compound(statements) => {
                self.line("begin");
                self.nested(|this| {
                    for statement in statements {
                        this.statement(*statement);
                    }
                });
                self.line("end");
            }
            StatementKind::If { .. } => self.if_chain(id),
            StatementKind::Case {
                selector,
                arms,
                else_branch,
            } => {
                let selector = self.expression(*selector);
                self.line(format!("case {selector} of"));
                self.nested(|this| {
                    for arm in arms {
                        let labels = this.list(&arm.labels, |id| this.expression(id));
                        this.line(format!("{labels}:"));
                        this.branch(arm.body);
                    }
                    if let Some(statement) = else_branch {
                        this.line("else");
                        this.branch(*statement);
                    }
                });
            }
            StatementKind::While { condition, body } => {
                let condition = self.expression(*condition);
                self.line(format!("while {condition} do"));
                self.branch(*body);
            }
            StatementKind::Repeat { body, condition } => {
                self.line("repeat");
                self.branch(*body);
                let condition = self.expression(*condition);
                self.line(format!("until {condition}"));
            }
            StatementKind::For {
                variable,
                from,
                to,
                down,
                body,
            } => {
                let variable = self.for_variable(variable);
                let from = self.expression(*from);
                let to = self.expression(*to);
                let direction = if *down { "downto" } else { "to" };
                self.line(format!("for {variable} := {from} {direction} {to} do"));
                self.branch(*body);
            }
            StatementKind::ForIn {
                variable,
                collection,
                body,
            } => {
                let variable = self.for_variable(variable);
                let collection = self.expression(*collection);
                self.line(format!("for {variable} in {collection} do"));
                self.branch(*body);
            }
            StatementKind::With { subjects, body } => {
                let subjects = self.list(subjects, |id| self.expression(id));
                self.line(format!("with {subjects} do"));
                self.branch(*body);
            }
            StatementKind::TryFinally { body, finally } => {
                self.line("try");
                self.branch(*body);
                self.line("finally");
                self.branch(*finally);
            }
            StatementKind::TryExcept {
                body,
                handlers,
                default_handler,
            } => {
                self.line("try");
                self.branch(*body);
                self.line("except");
                self.nested(|this| {
                    for handler in handlers {
                        let ty = this.type_expression(handler.exception_type);
                        let variable = handler
                            .variable
                            .and_then(|id| this.unit.declarations.get(id))
                            .map(|declaration| {
                                format!(
                                    "{}: ",
                                    this.spelling(declaration.name, declaration.name_token)
                                )
                            })
                            .unwrap_or_default();
                        this.line(format!("on {variable}{ty} do"));
                        this.branch(handler.body);
                    }
                    if let Some(statement) = default_handler {
                        this.line("else");
                        this.branch(*statement);
                    }
                });
            }
            StatementKind::Raise { exception, at } => {
                let mut text = String::from("raise");
                if let Some(exception) = exception {
                    write_part(&mut text, " ", &self.expression(*exception));
                }
                if !at.is_empty() {
                    let at = self.list(at, |id| self.expression(id));
                    write_part(&mut text, " at ", &at);
                }
                self.line(text);
            }
            StatementKind::Goto { label } => self.line(format!("goto {}", self.text(*label))),
            StatementKind::Labeled { label, statement } => {
                self.line(format!("{}:", self.text(*label)));
                self.branch(*statement);
            }
            StatementKind::InlineDeclaration(declarations) => self.declarations(declarations),
            StatementKind::Assembler => self.line("asm"),
            StatementKind::Error => self.line(ERROR),
        }
    }

    /// Chains of `else if` can be too long for recursion.
    fn if_chain(&mut self, id: StatementId) {
        let mut current = Some(id);
        let mut prefix = "";
        while let Some(statement) = current.and_then(|id| self.unit.statements.get(id)) {
            let StatementKind::If {
                condition,
                then_branch,
                else_branch,
            } = &statement.kind
            else {
                break;
            };
            let condition = self.expression(*condition);
            self.line(format!("{prefix}if {condition} then"));
            self.branch(*then_branch);
            prefix = "else ";
            current = *else_branch;
        }
        if let Some(statement) = current {
            self.line("else");
            self.branch(statement);
        }
    }

    fn for_variable(&self, variable: &ForVariable) -> String {
        match variable {
            ForVariable::Existing(expression) => self.expression(*expression),
            ForVariable::Inline(id) => {
                let Some(declaration) = self.unit.declarations.get(*id) else {
                    return ERROR.into();
                };
                let mut text = format!(
                    "var {}",
                    self.spelling(declaration.name, declaration.name_token)
                );
                if let DeclarationKind::Variable(variable) = &declaration.kind {
                    self.typed(&mut text, variable.ty);
                }
                text
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Expressions
    // -----------------------------------------------------------------------------------------

    fn expression(&self, id: ExpressionId) -> String {
        // Sums nest without limit on their left side.
        let mut chain = Vec::new();
        let mut current = id;
        while let Some(expression) = self.unit.expressions.get(current) {
            let ExpressionKind::Binary {
                operator,
                left,
                right,
            } = expression.kind
            else {
                break;
            };
            chain.push((operator, right));
            current = left;
        }
        if chain.is_empty() {
            return self.operand(current);
        }
        let mut text = "(".repeat(chain.len()) + &self.operand(current);
        for (operator, right) in chain.into_iter().rev() {
            let operator = binary_operator(operator);
            write_part(&mut text, " ", operator);
            write_part(&mut text, " ", &self.expression(right));
            text.push(')');
        }
        text
    }

    fn operand(&self, id: ExpressionId) -> String {
        let Some(expression) = self.unit.expressions.get(id) else {
            return ERROR.into();
        };
        match &expression.kind {
            ExpressionKind::Name(name) => {
                // `specialize TFoo` starts with the keyword.
                let mut token = expression.span.start;
                if expression.span.end.0 > token.0 {
                    token = TokenIndex(expression.span.end.0 - 1);
                }
                self.spelling(*name, token).to_string()
            }
            ExpressionKind::Integer | ExpressionKind::Float | ExpressionKind::String => {
                self.text(expression.span.start).to_string()
            }
            ExpressionKind::Nil => "nil".into(),
            ExpressionKind::Binary { .. } => ERROR.into(),
            ExpressionKind::Unary { operator, operand } => {
                let operator = match operator {
                    UnaryOperator::Plus => "+",
                    UnaryOperator::Minus => "-",
                    UnaryOperator::Not => "not ",
                    UnaryOperator::AddressOf => "@",
                    UnaryOperator::DoubleAddressOf => "@@",
                };
                format!("{operator}{}", self.expression(*operand))
            }
            ExpressionKind::Parenthesized(inner) => format!("({})", self.expression(*inner)),
            ExpressionKind::Member { .. }
            | ExpressionKind::Index { .. }
            | ExpressionKind::Call { .. }
            | ExpressionKind::Dereference(_)
            | ExpressionKind::Specialize { .. } => self.designator(id),
            ExpressionKind::Inherited { name: None } => "inherited".into(),
            ExpressionKind::Inherited {
                name: Some((name, token)),
            } => format!("inherited {}", self.spelling(*name, *token)),
            ExpressionKind::SetConstructor(elements) => {
                format!("[{}]", self.list(elements, |id| self.expression(id)))
            }
            ExpressionKind::ArrayConstant(elements) => {
                format!("array({})", self.list(elements, |id| self.expression(id)))
            }
            ExpressionKind::RecordConstant(fields) => {
                let fields: Vec<_> = fields
                    .iter()
                    .map(|field| {
                        format!(
                            "{}: {}",
                            self.spelling(field.name, field.name_token),
                            self.expression(field.value)
                        )
                    })
                    .collect();
                format!("record({})", fields.join("; "))
            }
            ExpressionKind::Range { low, high } => {
                format!("{}..{}", self.expression(*low), self.expression(*high))
            }
            ExpressionKind::Conditional {
                condition,
                then_value,
                else_value,
            } => format!(
                "(if {} then {} else {})",
                self.expression(*condition),
                self.expression(*then_value),
                self.expression(*else_value)
            ),
            ExpressionKind::AnonymousProcedure(id) => {
                let mut dumper = Dumper::new(self.unit);
                dumper.declaration(*id);
                let lines: Vec<_> = dumper.output.lines().map(str::trim).collect();
                format!("{{{}}}", lines.join(" ").replace(MISSING, "anonymous"))
            }
            ExpressionKind::Type(ty) => self.type_expression(*ty),
            ExpressionKind::Error => ERROR.into(),
        }
    }

    fn designator(&self, id: ExpressionId) -> String {
        let mut suffixes = Vec::new();
        let mut current = id;
        while let Some(expression) = self.unit.expressions.get(current) {
            let (base, suffix) = match &expression.kind {
                ExpressionKind::Member {
                    base,
                    name,
                    name_token,
                } => (base, format!(".{}", self.spelling(*name, *name_token))),
                ExpressionKind::Index { base, arguments } => {
                    let arguments = self.list(arguments, |id| self.expression(id));
                    (base, format!("[{arguments}]"))
                }
                ExpressionKind::Call { base, arguments } => {
                    let arguments: Vec<_> = arguments
                        .iter()
                        .map(|argument| self.argument(argument))
                        .collect();
                    (base, format!("({})", arguments.join(", ")))
                }
                ExpressionKind::Dereference(base) => (base, "^".into()),
                ExpressionKind::Specialize { base, arguments } => {
                    let arguments = self.list(arguments, |id| self.type_expression(id));
                    (base, format!("<{arguments}>"))
                }
                _ => break,
            };
            suffixes.push(suffix);
            current = *base;
        }
        let mut text = self.expression(current);
        text.extend(suffixes.into_iter().rev());
        text
    }

    fn argument(&self, argument: &Argument) -> String {
        let mut text = String::new();
        if let Some(name) = argument.name {
            write_part(&mut text, self.text(name), " := ");
        }
        text.push_str(&self.expression(argument.value));
        for format in &argument.format {
            write_part(&mut text, ":", &self.expression(*format));
        }
        text
    }
}

fn write_part(text: &mut String, first: &str, second: &str) {
    text.push_str(first);
    text.push_str(second);
}

fn binary_operator(operator: BinaryOperator) -> &'static str {
    match operator {
        BinaryOperator::Add => "+",
        BinaryOperator::Subtract => "-",
        BinaryOperator::Multiply => "*",
        BinaryOperator::Divide => "/",
        BinaryOperator::IntegerDivide => "div",
        BinaryOperator::Modulo => "mod",
        BinaryOperator::Power => "**",
        BinaryOperator::And => "and",
        BinaryOperator::Or => "or",
        BinaryOperator::Xor => "xor",
        BinaryOperator::ShiftLeft => "shl",
        BinaryOperator::ShiftRight => "shr",
        BinaryOperator::Equal => "=",
        BinaryOperator::NotEqual => "<>",
        BinaryOperator::Less => "<",
        BinaryOperator::LessEqual => "<=",
        BinaryOperator::Greater => ">",
        BinaryOperator::GreaterEqual => ">=",
        BinaryOperator::SymmetricDifference => "><",
        BinaryOperator::In => "in",
        BinaryOperator::NotIn => "not in",
        BinaryOperator::Is => "is",
        BinaryOperator::IsNot => "is not",
        BinaryOperator::As => "as",
    }
}
