//! The outline of a document, arranged like the code explorer of Lazarus.

use lsp_types::{DocumentSymbol, SymbolKind, SymbolTag, Uri};

use super::{FeatureResult, FileView, span_in_file};
use crate::{
    syntax::{
        ParsedUnit,
        ast::{
            Declaration, DeclarationId, DeclarationKind, ProcedureDeclaration, ProcedureKind,
            Section, StatementId, StructureKind, TypeId, TypeKind, UsesClause, UsesKind,
            VariableKind,
        },
        names,
        token::{FileIndex, FileRange, TokenIndex, TokenSpan},
    },
    text::SourceText,
    workspace::Workspace,
};

const MAXIMUM_DETAIL_LENGTH: usize = 200;
/// Types can be nested into each other without limit in a malicious file.
const MAXIMUM_DEPTH: usize = 64;

pub fn document_symbols(workspace: &Workspace, uri: &Uri) -> FeatureResult<Vec<DocumentSymbol>> {
    Ok(match FileView::new(workspace, uri)? {
        Some(view) => symbols_of_file(&view.parsed, view.file, &view.source),
        None => Vec::new(),
    })
}

/// The symbols of one file of a unit. Declarations in other files are left out, but not what they
/// contain in this one: the members of a class can come from an include file.
pub fn symbols_of_file(
    parsed: &ParsedUnit,
    file: FileIndex,
    source: &SourceText,
) -> Vec<DocumentSymbol> {
    let outline = Outline {
        parsed,
        file,
        source,
    };
    let mut symbols = Vec::new();
    if let Some(section) = &parsed.interface {
        outline.unit_section("interface", section, &mut symbols);
    }
    if let Some(section) = &parsed.implementation {
        if parsed.interface.is_some() {
            outline.unit_section("implementation", section, &mut symbols);
        } else {
            outline.section_content(section, &mut symbols);
        }
    }
    outline.block("initialization", parsed.initialization, &mut symbols);
    outline.block("finalization", parsed.finalization, &mut symbols);
    symbols
}

struct Outline<'a> {
    parsed: &'a ParsedUnit,
    file: FileIndex,
    source: &'a SourceText,
}

impl Outline<'_> {
    fn range(&self, range: FileRange) -> lsp_types::Range {
        self.source.range(range.start as usize, range.end as usize)
    }

    /// `None` when the name is in another file.
    #[allow(deprecated, reason = "the field has no default")]
    fn symbol(
        &self,
        name: String,
        kind: SymbolKind,
        span: TokenSpan,
        name_span: TokenSpan,
    ) -> Option<DocumentSymbol> {
        let name_token = self.parsed.token(name_span.start)?;
        if name_token.file != self.file {
            return None;
        }
        let selection = span_in_file(self.parsed, name_span, self.file)?;
        let mut range = span_in_file(self.parsed, span, self.file).unwrap_or(selection);
        range.start = range.start.min(selection.start);
        range.end = range.end.max(selection.end);
        Some(DocumentSymbol {
            name,
            detail: None,
            kind,
            tags: None,
            deprecated: None,
            range: self.range(range),
            selection_range: self.range(selection),
            children: None,
        })
    }

    fn unit_section(&self, name: &str, section: &Section, output: &mut Vec<DocumentSymbol>) {
        let mut children = Vec::new();
        self.section_content(section, &mut children);
        self.push(
            self.symbol(
                name.to_owned(),
                SymbolKind::NAMESPACE,
                section.span,
                single(section.span.start),
            ),
            children,
            output,
        );
    }

    /// Without a symbol of its own, what is inside moves up.
    fn push(
        &self,
        symbol: Option<DocumentSymbol>,
        mut children: Vec<DocumentSymbol>,
        output: &mut Vec<DocumentSymbol>,
    ) {
        match symbol {
            Some(mut symbol) => {
                if !children.is_empty() {
                    symbol.children = Some(children);
                }
                output.push(symbol);
            }
            None => output.append(&mut children),
        }
    }

    fn section_content(&self, section: &Section, output: &mut Vec<DocumentSymbol>) {
        for clause in &section.uses {
            self.uses(clause, output);
        }
        self.declarations(&section.declarations, 0, output);
    }

    fn uses(&self, clause: &UsesClause, output: &mut Vec<DocumentSymbol>) {
        let children = clause
            .units
            .iter()
            .filter_map(|unit| {
                let parts = &unit.name.parts;
                let (first, last) = (*parts.first()?, *parts.last()?);
                self.symbol(
                    self.joined(parts),
                    SymbolKind::MODULE,
                    unit.span,
                    TokenSpan::new(first, next(last)),
                )
            })
            .collect();
        let name = match clause.kind {
            UsesKind::Uses => "uses",
            UsesKind::Requires => "requires",
            UsesKind::Contains => "contains",
        };
        self.push(
            self.symbol(
                name.to_owned(),
                SymbolKind::PACKAGE,
                clause.span,
                single(clause.span.start),
            ),
            children,
            output,
        );
    }

    fn joined(&self, parts: &[TokenIndex]) -> String {
        let parts: Vec<&str> = parts
            .iter()
            .map(|part| self.parsed.token_text(*part).trim_start_matches('&'))
            .collect();
        parts.join(".")
    }

    /// `initialization` or the main `begin ... end.` of a program.
    fn block(
        &self,
        keyword: &str,
        statement: Option<StatementId>,
        output: &mut Vec<DocumentSymbol>,
    ) {
        let Some(statement) = statement.and_then(|id| self.parsed.statements.get(id)) else {
            return;
        };
        let text = |token: TokenIndex| self.parsed.token_text(token).to_ascii_lowercase();
        let mut span = statement.span;
        // The span of a statement list starts behind the keyword.
        if let Some(previous) = span.start.0.checked_sub(1).map(TokenIndex)
            && text(previous) == keyword
        {
            span.start = previous;
        }
        let name = text(span.start);
        if name == keyword || name == "begin" {
            output.extend(self.symbol(name, SymbolKind::NAMESPACE, span, single(span.start)));
        }
    }

    fn declarations(&self, ids: &[DeclarationId], depth: usize, output: &mut Vec<DocumentSymbol>) {
        for id in ids {
            if let Some(declaration) = self.parsed.declarations.get(*id) {
                self.declaration(declaration, depth, output);
            }
        }
    }

    fn declaration(
        &self,
        declaration: &Declaration,
        depth: usize,
        output: &mut Vec<DocumentSymbol>,
    ) {
        let mut children = Vec::new();
        if depth < MAXIMUM_DEPTH {
            match &declaration.kind {
                DeclarationKind::Type(node) => {
                    self.type_members(node.definition, depth + 1, &mut children);
                }
                DeclarationKind::Variable(node) => {
                    self.type_members(node.ty, depth + 1, &mut children);
                }
                DeclarationKind::Constant(node) => {
                    self.type_members(node.ty, depth + 1, &mut children);
                }
                DeclarationKind::Procedure(node) => {
                    if let Some(body) = &node.body {
                        let is_nested = |id: &&DeclarationId| {
                            self.parsed.declarations.get(**id).is_some_and(|local| {
                                matches!(
                                    local.kind,
                                    DeclarationKind::Procedure(_) | DeclarationKind::Type(_)
                                )
                            })
                        };
                        let nested: Vec<DeclarationId> = body
                            .declarations
                            .iter()
                            .filter(is_nested)
                            .copied()
                            .collect();
                        self.declarations(&nested, depth + 1, &mut children);
                    }
                }
                _ => {}
            }
        }

        let mut name_span = single(declaration.name_token);
        let mut name = self
            .parsed
            .token_text(declaration.name_token)
            .trim_start_matches('&')
            .to_owned();
        if let DeclarationKind::Procedure(node) = &declaration.kind
            && let Some(first) = node.qualifier.first()
        {
            name_span.start = first.token;
            name = node
                .qualifier
                .iter()
                .map(|segment| {
                    self.parsed
                        .token_text(segment.token)
                        .trim_start_matches('&')
                })
                .chain([name.as_str()])
                .collect::<Vec<_>>()
                .join(".");
        }
        if name.is_empty() {
            output.append(&mut children);
            return;
        }
        let symbol = self
            .symbol(name, self.kind(declaration), declaration.span, name_span)
            .map(|mut symbol| {
                symbol.detail = self.detail(declaration);
                let is_deprecated = declaration
                    .hints
                    .iter()
                    .any(|hint| hint.name == names::DEPRECATED);
                symbol.tags = is_deprecated.then(|| vec![SymbolTag::DEPRECATED]);
                symbol
            });
        self.push(symbol, children, output);
    }

    fn type_members(
        &self,
        definition: Option<TypeId>,
        depth: usize,
        output: &mut Vec<DocumentSymbol>,
    ) {
        let mut next = definition;
        for _ in 0..MAXIMUM_DEPTH {
            let Some(node) = next.and_then(|id| self.parsed.types.get(id)) else {
                return;
            };
            next = match &node.kind {
                TypeKind::Structure(structure) => {
                    self.declarations(&structure.members, depth, output);
                    return;
                }
                TypeKind::Enumeration { values, .. } => {
                    self.declarations(values, depth, output);
                    return;
                }
                TypeKind::Set { element, .. } | TypeKind::Array { element, .. } => Some(*element),
                TypeKind::Pointer { target } => Some(*target),
                TypeKind::File { element } => *element,
                _ => return,
            };
        }
    }

    fn kind(&self, declaration: &Declaration) -> SymbolKind {
        match &declaration.kind {
            DeclarationKind::Type(node) => {
                match node
                    .definition
                    .and_then(|id| self.parsed.types.get(id))
                    .map(|node| &node.kind)
                {
                    Some(TypeKind::Structure(structure)) => match structure.kind {
                        StructureKind::Record => SymbolKind::STRUCT,
                        kind if kind.is_interface() => SymbolKind::INTERFACE,
                        _ => SymbolKind::CLASS,
                    },
                    Some(TypeKind::Enumeration { .. }) => SymbolKind::ENUM,
                    // The protocol has no kind for other types.
                    _ => SymbolKind::TYPE_PARAMETER,
                }
            }
            DeclarationKind::TypeParameter(_) => SymbolKind::TYPE_PARAMETER,
            DeclarationKind::Constant(_) => SymbolKind::CONSTANT,
            DeclarationKind::Variable(node) => match node.kind {
                VariableKind::Field | VariableKind::ClassVariable => SymbolKind::FIELD,
                _ => SymbolKind::VARIABLE,
            },
            DeclarationKind::Parameter(_) => SymbolKind::VARIABLE,
            DeclarationKind::EnumerationValue { .. } => SymbolKind::ENUM_MEMBER,
            DeclarationKind::Procedure(node) => self.procedure_kind(declaration, node),
            DeclarationKind::Property(_) => SymbolKind::PROPERTY,
            DeclarationKind::Label => SymbolKind::KEY,
        }
    }

    fn procedure_kind(&self, declaration: &Declaration, node: &ProcedureDeclaration) -> SymbolKind {
        let is_member = !node.qualifier.is_empty()
            || declaration.parent.is_some_and(|parent| {
                self.parsed
                    .declarations
                    .get(parent)
                    .is_some_and(|parent| matches!(parent.kind, DeclarationKind::Type(_)))
            });
        match node.kind {
            ProcedureKind::Constructor => SymbolKind::CONSTRUCTOR,
            ProcedureKind::Operator => SymbolKind::OPERATOR,
            _ if is_member => SymbolKind::METHOD,
            _ => SymbolKind::FUNCTION,
        }
    }

    /// The parameters of routines and the types of everything else, as they are in the source.
    fn detail(&self, declaration: &Declaration) -> Option<String> {
        let type_span = |id: TypeId| self.parsed.types.get(id).map(|node| node.span);
        let text = match &declaration.kind {
            DeclarationKind::Procedure(node) => {
                let start = next(declaration.name_token);
                let end = node
                    .directives
                    .first()
                    .map_or(node.header_end, |directive| directive.span.start);
                let text = self.text(TokenSpan::new(start, end));
                text.trim_end_matches([';', ' ']).to_owned()
            }
            DeclarationKind::Type(node) => {
                let definition = self.parsed.types.get(node.definition?)?;
                match &definition.kind {
                    TypeKind::Structure(structure) => {
                        // Only `class(TForm, IFoo)`.
                        let end = structure
                            .ancestors
                            .last()
                            .copied()
                            .or(structure.helper_for)
                            .and_then(type_span)
                            .map_or(next(definition.span.start), |span| span.end);
                        let mut text = self.text(TokenSpan::new(definition.span.start, end));
                        if text.contains('(') && !text.ends_with(')') {
                            text.push(')');
                        }
                        text
                    }
                    TypeKind::Enumeration { .. } => return None,
                    _ => self.text(definition.span),
                }
            }
            DeclarationKind::Variable(node) => self.text(type_span(node.ty?)?),
            DeclarationKind::Parameter(node) => self.text(type_span(node.ty?)?),
            DeclarationKind::Property(node) => self.text(type_span(node.ty?)?),
            DeclarationKind::Constant(node) => match (node.ty, node.value) {
                (Some(ty), _) => self.text(type_span(ty)?),
                (None, Some(value)) => {
                    format!("= {}", self.text(self.parsed.expressions.get(value)?.span))
                }
                (None, None) => return None,
            },
            _ => return None,
        };
        (!text.is_empty()).then_some(text)
    }

    /// The source on one line and without comments.
    fn text(&self, span: TokenSpan) -> String {
        let mut text = String::new();
        let mut previous_end = None;
        for index in span.start.0..span.end.0 {
            let Some(token) = self.parsed.token(TokenIndex(index)) else {
                break;
            };
            if previous_end.is_some_and(|end| end != (token.file, token.start)) {
                text.push(' ');
            }
            previous_end = Some((token.file, token.end));
            text.push_str(self.parsed.text(token.range()));
            if text.len() > MAXIMUM_DETAIL_LENGTH {
                let end = text
                    .char_indices()
                    .map(|(index, _)| index)
                    .take_while(|index| *index <= MAXIMUM_DETAIL_LENGTH)
                    .last()
                    .unwrap_or_default();
                text.truncate(end);
                text.push('…');
                break;
            }
        }
        text
    }
}

fn next(token: TokenIndex) -> TokenIndex {
    TokenIndex(token.0.saturating_add(1))
}

fn single(token: TokenIndex) -> TokenSpan {
    TokenSpan::new(token, next(token))
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::features::test_support::TestWorkspace;

    fn outline(workspace: &TestWorkspace, name: &str) -> String {
        fn write(symbols: &[DocumentSymbol], depth: usize, source: &SourceText, text: &mut String) {
            for symbol in symbols {
                assert!(symbol.range.start <= symbol.selection_range.start);
                assert!(symbol.selection_range.end <= symbol.range.end);
                let selected = source
                    .text
                    .get(
                        source.offset(symbol.selection_range.start)
                            ..source.offset(symbol.selection_range.end),
                    )
                    .unwrap();
                *text += &"  ".repeat(depth);
                *text += &format!("{:?} {}", symbol.kind, symbol.name);
                if selected != symbol.name {
                    *text += &format!(" [{selected}]");
                }
                if let Some(detail) = &symbol.detail {
                    *text += &format!(" | {detail}");
                }
                *text += &format!(" {}-{}\n", symbol.range.start.line, symbol.range.end.line);
                write(
                    symbol.children.as_deref().unwrap_or_default(),
                    depth + 1,
                    source,
                    text,
                );
            }
        }
        let symbols = document_symbols(&workspace.workspace, &workspace.uri(name)).unwrap();
        let mut text = String::new();
        write(&symbols, 0, &workspace.view(name).source, &mut text);
        text
    }

    #[test]
    fn units() {
        let workspace = TestWorkspace::new(&[(
            "main.pas",
            indoc! {"
                unit Main;
                interface
                uses Classes, System.SysUtils;
                type
                  TKind = (kOne, kTwo);
                  TForm1 = class(TForm, IFoo)
                    Button1: TButton;
                  private
                    FCount, FSize: Integer;
                    procedure Click(Sender: TObject;
                      Shift: TShiftState); virtual;
                  public
                    constructor Create;
                    property Count: Integer read FCount;
                  end deprecated;
                const
                  Limit = 10 * 2;
                procedure Run(A: Integer = 1): Boolean; stdcall;
                implementation
                procedure TForm1.Click(Sender: TObject; Shift: TShiftState);
                  procedure Nested;
                  begin
                  end;
                begin
                end;
                var Global: string;
                initialization
                  Run;
                finalization
                end.
            "},
        )]);
        assert_eq!(
            outline(&workspace, "main.pas"),
            indoc! {"
                Namespace interface 1-17
                  Package uses 2-2
                    Module Classes 2-2
                    Module System.SysUtils 2-2
                  Enum TKind 4-4
                    EnumMember kOne 4-4
                    EnumMember kTwo 4-4
                  Class TForm1 | class(TForm, IFoo) 5-14
                    Field Button1 | TButton 6-6
                    Field FCount | Integer 8-8
                    Field FSize | Integer 8-8
                    Method Click | (Sender: TObject; Shift: TShiftState) 9-10
                    Constructor Create 12-12
                    Property Count | Integer 13-13
                  Constant Limit | = 10 * 2 16-16
                  Function Run | (A: Integer = 1): Boolean 17-17
                Namespace implementation 18-25
                  Method TForm1.Click | (Sender: TObject; Shift: TShiftState) 19-24
                    Function Nested 20-22
                  Variable Global | string 25-25
                Namespace initialization 26-27
                Namespace finalization 28-28
            "}
        );
    }

    #[test]
    fn programs() {
        let workspace = TestWorkspace::new(&[(
            "app.lpr",
            "program App;\nuses Foo in 'foo.pas';\nbegin\n  Run;\nend.\n",
        )]);
        assert_eq!(
            outline(&workspace, "app.lpr"),
            indoc! {"
                Package uses 1-1
                  Module Foo 1-1
                Namespace begin 2-4
            "}
        );
    }
}
