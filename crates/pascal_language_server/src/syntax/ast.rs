//! Arena based syntax tree of one Pascal source file after preprocessing.
//!
//! Every node lives in a flat arena of [`ParsedUnit`] and is addressed by a small copyable id. Ids
//! are assigned in source order while parsing, so parsing only the interface section of a unit
//! produces the same ids for the interface declarations as parsing the whole unit. Semantic code
//! relies on that to keep references to declarations valid across both.

use std::{
    marker::PhantomData,
    ops::{Deref, Index},
    path::PathBuf,
    sync::Arc,
};

use bitflags::bitflags;

use super::{
    name::Name,
    token::{FileIndex, FileRange, Token, TokenIndex, TokenSpan},
};

macro_rules! ids {
    ($($id:ident),* $(,)?) => {
        $(
            #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
            pub struct $id(pub u32);

            impl ArenaId for $id {
                fn from_index(index: usize) -> Self {
                    Self(index as u32)
                }

                fn index(self) -> usize {
                    self.0 as usize
                }
            }
        )*
    };
}

ids!(DeclarationId, TypeId, ExpressionId, StatementId);

pub trait ArenaId: Copy {
    fn from_index(index: usize) -> Self;
    fn index(self) -> usize;
}

#[derive(Clone, Debug)]
pub struct Arena<Id, T> {
    items: Vec<T>,
    marker: PhantomData<fn() -> Id>,
}

impl<Id, T> Default for Arena<Id, T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            marker: PhantomData,
        }
    }
}

impl<Id: ArenaId, T> Arena<Id, T> {
    pub fn push(&mut self, item: T) -> Id {
        let id = Id::from_index(self.items.len());
        self.items.push(item);
        id
    }

    pub fn get(&self, id: Id) -> Option<&T> {
        self.items.get(id.index())
    }

    pub fn get_mut(&mut self, id: Id) -> Option<&mut T> {
        self.items.get_mut(id.index())
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Drops the items from `length` on, when a part of the source is parsed again differently.
    pub(super) fn truncate(&mut self, length: usize) {
        self.items.truncate(length);
    }

    pub(super) fn shrink_to_fit(&mut self) {
        self.items.shrink_to_fit();
    }

    pub fn iter(&self) -> impl Iterator<Item = (Id, &T)> {
        self.items
            .iter()
            .enumerate()
            .map(|(index, item)| (Id::from_index(index), item))
    }
}

/// Ids only come from the arena they index, so indexing is infallible in practice. Use
/// [`Arena::get`] when an id may come from a different parse of the unit.
impl<Id: ArenaId, T> Index<Id> for Arena<Id, T> {
    type Output = T;

    fn index(&self, id: Id) -> &T {
        &self.items[id.index()]
    }
}

/// A vector for the rarely used lists of a node, such as attributes and directives. It is as small
/// as a pointer, which matters because thousands of units are kept in memory. Use it like a slice.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::box_collection)]
pub struct List<T>(Option<Box<Vec<T>>>);

impl<T> Default for List<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T> From<Vec<T>> for List<T> {
    fn from(mut items: Vec<T>) -> Self {
        if items.is_empty() {
            return Self(None);
        }
        items.shrink_to_fit();
        Self(Some(Box::new(items)))
    }
}

impl<T> Deref for List<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.0.as_ref().map_or(&[], |items| items.as_slice())
    }
}

impl<'a, T> IntoIterator for &'a List<T> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// One file that contributed tokens to a unit.
#[derive(Clone, Debug)]
pub struct SourceFile {
    pub path: PathBuf,
    pub text: Arc<str>,
    /// Range of the `{$I ...}` directive which included this file, `None` for the unit's own file.
    pub included_at: Option<FileRange>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentKind {
    /// `// ...`
    Line,
    /// `{ ... }`
    Brace,
    /// `(* ... *)`
    Parenthesis,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Comment {
    pub kind: CommentKind,
    pub range: FileRange,
    /// The first token after the comment, to attach documentation comments to declarations.
    pub next_token: TokenIndex,
}

#[derive(Clone, Debug)]
pub struct Directive {
    pub range: FileRange,
    /// Lowercase directive name: `ifdef`, `include`, `i`, `mode`, `region`, ...
    pub name: Name,
    /// Range of the argument text, without the closing brace and surrounding blanks.
    pub argument: FileRange,
    /// False when the directive itself sits in a skipped branch.
    pub active: bool,
    /// For include directives: the file it pulled in.
    pub included_file: Option<FileIndex>,
    /// For include directives naming a missing file, and `{$R x.lfm}` style resources: the resolved
    /// path of the referenced file.
    pub resolved_path: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntaxErrorKind {
    Syntax,
    /// An `{$I ...}` file could not be found.
    MissingInclude,
    /// Unbalanced `{$IFDEF}`/`{$ENDIF}` or an invalid directive.
    Directive,
}

#[derive(Clone, Debug)]
pub struct SyntaxError {
    pub kind: SyntaxErrorKind,
    pub range: FileRange,
    pub message: String,
}

/// The language dialect selected by `{$MODE}`, the project's compiler options or the file kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum CompilerMode {
    /// `{$MODE FPC}`
    Fpc,
    #[default]
    ObjFpc,
    Delphi,
    /// `{$MODE DELPHIUNICODE}`, and everything compiled by RAD Studio 2009 or newer.
    DelphiUnicode,
    TurboPascal,
    MacPascal,
    Iso,
    ExtendedPascal,
}

bitflags! {
    /// `{$MODESWITCH}`es and the switches that change parsing or name resolution.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
    pub struct ModeSwitches: u32 {
        const CLASS = 1 << 0;
        const OBJPAS = 1 << 1;
        /// `Result` is available inside functions.
        const RESULT = 1 << 2;
        const NESTED_COMMENTS = 1 << 3;
        const TYPE_HELPERS = 1 << 4;
        const ADVANCED_RECORDS = 1 << 5;
        const ANONYMOUS_FUNCTIONS = 1 << 6;
        const FUNCTION_REFERENCES = 1 << 7;
        const NESTED_PROCEDURE_VARIABLES = 1 << 8;
        const MULTI_HELPERS = 1 << 9;
        const IMPLICIT_FUNCTION_SPECIALIZATION = 1 << 10;
        const PREFIXED_ATTRIBUTES = 1 << 11;
        const UNICODE_STRINGS = 1 << 12;
        const ANSI_STRINGS = 1 << 13;
        const OBJECTIVE_C = 1 << 14;
        /// `{$SCOPEDENUMS ON}` at the end of the unit; per enum see [`TypeKind::Enumeration`].
        const SCOPED_ENUMS = 1 << 15;
        const POINTER_MATH = 1 << 16;
        /// `^` directly after a procedure variable or class pointer may be left out.
        const AUTO_DEREFERENCE = 1 << 17;
        const INLINE_VARIABLES = 1 << 18;
        const MACROS = 1 << 19;
        const DEFAULT_PARAMETERS = 1 << 20;
        /// A procedure variable's name alone calls it (Delphi and TP modes).
        const PROCEDURE_VARIABLES_CALL = 1 << 21;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnitKind {
    Program,
    Library,
    /// `package Foo;` in a Delphi .dpk file.
    Package,
    Unit,
    /// A file without a module header: an include file opened on its own. Its content is parsed as
    /// declarations (and statements when it starts with some) on a best effort basis.
    Fragment,
}

/// How much of the source has been parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ParseDepth {
    /// Up to the `implementation` keyword. The token stream ends there too.
    Interface,
    Full,
}

/// The mode and switches in effect from a token on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwitchChange {
    pub token: TokenIndex,
    pub mode: CompilerMode,
    pub switches: ModeSwitches,
}

#[derive(Debug)]
pub struct ParsedUnit {
    pub kind: UnitKind,
    /// `Full` also when only the interface was asked for but the file is no unit, or has no
    /// `implementation`.
    pub depth: ParseDepth,
    /// The mode and switches at the end of the parsed text. See [`Self::switches_at`].
    pub mode: CompilerMode,
    pub switches: ModeSwitches,
    /// In source order; the first entry holds for the first token.
    pub switch_changes: Vec<SwitchChange>,

    pub files: Vec<SourceFile>,
    /// Always ends with an `EndOfFile` token.
    pub tokens: Vec<Token>,
    pub comments: Vec<Comment>,
    pub directives: Vec<Directive>,
    /// Ranges skipped by conditional compilation, including the text between the directives only.
    pub inactive_ranges: Vec<FileRange>,
    pub errors: Vec<SyntaxError>,

    /// `unit Foo.Bar;`: the dotted name of the module. `None` when the header is missing.
    pub name: Option<QualifiedName>,
    /// `unit Foo deprecated 'use Bar';`
    pub hints: Vec<ProcedureDirective>,
    /// For programs, libraries, packages and fragments all declarations are in `implementation`.
    pub interface: Option<Section>,
    /// `None` when `depth` is [`ParseDepth::Interface`].
    pub implementation: Option<Section>,
    /// The `begin ... end.` of a program or unit, or the `initialization` part.
    pub initialization: Option<StatementId>,
    pub finalization: Option<StatementId>,

    pub declarations: Arena<DeclarationId, Declaration>,
    pub types: Arena<TypeId, TypeNode>,
    pub expressions: Arena<ExpressionId, Expression>,
    pub statements: Arena<StatementId, Statement>,
}

impl ParsedUnit {
    /// `{$H}`, `{$POINTERMATH}`, `{$SCOPEDENUMS}` and `{$MODESWITCH}` can change inside of a unit.
    pub fn switches_at(&self, token: TokenIndex) -> SwitchChange {
        let count = self
            .switch_changes
            .partition_point(|change| change.token <= token);
        count
            .checked_sub(1)
            .and_then(|index| self.switch_changes.get(index))
            .copied()
            .unwrap_or(SwitchChange {
                token,
                mode: self.mode,
                switches: self.switches,
            })
    }

    pub fn token(&self, index: TokenIndex) -> Option<&Token> {
        self.tokens.get(index.0 as usize)
    }

    pub fn text(&self, range: FileRange) -> &str {
        self.files
            .get(range.file.0 as usize)
            .and_then(|file| file.text.get(range.start as usize..range.end as usize))
            .unwrap_or_default()
    }

    /// The spelling of a token in the source. For a token which comes from a macro this is the
    /// macro's name.
    pub fn token_text(&self, index: TokenIndex) -> &str {
        self.token(index)
            .map_or("", |token| self.text(token.range()))
    }
}

#[derive(Clone, Debug)]
pub struct Section {
    /// Includes the `interface`/`implementation` keyword.
    pub span: TokenSpan,
    pub uses: Vec<UsesClause>,
    /// Top level declarations in source order.
    pub declarations: Vec<DeclarationId>,
    /// `requires`/`contains` of a Delphi package are stored as uses clauses, `exports` of a library
    /// here.
    pub exports: Vec<ExpressionId>,
    /// The `name`, `index` and `resident` values of all `exports` entries.
    pub export_arguments: Vec<ExpressionId>,
}

#[derive(Clone, Debug)]
pub struct UsesClause {
    pub kind: UsesKind,
    /// From the `uses` keyword to the semicolon, inclusive.
    pub span: TokenSpan,
    pub units: Vec<UsedUnit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsesKind {
    Uses,
    /// Delphi package `requires`.
    Requires,
    /// Delphi package `contains`.
    Contains,
}

#[derive(Clone, Debug)]
pub struct UsedUnit {
    pub name: QualifiedName,
    /// The string constant of `in '..\Foo.pas'`.
    pub in_file: Option<TokenIndex>,
    pub span: TokenSpan,
}

/// A dotted name such as `System.Generics.Collections`. Never empty; each entry is the token of one
/// identifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualifiedName {
    pub parts: Vec<TokenIndex>,
}

// ---------------------------------------------------------------------------------------------
// Declarations
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Declaration {
    /// `Name::EMPTY` for anonymous procedures.
    pub name: Name,
    /// The identifier token. For `procedure TFoo.Bar` this is `Bar`. For anonymous procedures the
    /// `procedure`/`function` keyword. For operators the operator token.
    pub name_token: TokenIndex,
    /// The whole declaration including its terminating semicolon and body. For `a, b: Integer;` each
    /// variable spans its own name up to the end of the shared declaration.
    pub span: TokenSpan,
    /// The enclosing declaration: a type for members and enumeration values, a procedure for
    /// parameters, locals and nested procedures. `None` at unit level.
    pub parent: Option<DeclarationId>,
    pub visibility: Visibility,
    /// Attributes (`[Weak]`) written in front of the declaration.
    pub attributes: List<ExpressionId>,
    /// `deprecated`, `platform`, `experimental`, `library`, `unimplemented` after the declaration.
    /// They are not repeated in the directives of the declaration.
    pub hints: List<ProcedureDirective>,
    pub kind: DeclarationKind,
}

/// Members of a class in front of the first visibility keyword are `Published`, as in the classes
/// which LCL and VCL forms descend from. Elsewhere they are `Public`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub enum Visibility {
    StrictPrivate,
    Private,
    StrictProtected,
    Protected,
    #[default]
    Public,
    Published,
    Automated,
    /// Objective-C protocols.
    Required,
    Optional,
}

#[derive(Clone, Debug)]
pub enum DeclarationKind {
    Type(TypeDeclaration),
    /// `T` in `TList<T: class>`.
    TypeParameter(TypeParameter),
    Constant(ConstantDeclaration),
    Variable(VariableDeclaration),
    Parameter(ParameterDeclaration),
    EnumerationValue {
        value: Option<ExpressionId>,
    },
    Procedure(Box<ProcedureDeclaration>),
    Property(Box<PropertyDeclaration>),
    Label,
}

#[derive(Clone, Debug)]
pub struct TypeDeclaration {
    pub type_parameters: List<DeclarationId>,
    /// `None` only after a syntax error.
    pub definition: Option<TypeId>,
    /// `type TFoo = type Integer`.
    pub distinct: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TypeParameter {
    /// Type constraints: ancestor class and interfaces.
    pub constraints: List<TypeId>,
    pub is_class: bool,
    pub is_record: bool,
    pub has_constructor: bool,
    /// `T: interface` of Delphi 13.
    pub is_interface: bool,
    /// `T: unmanaged` of Delphi 13.
    pub is_unmanaged: bool,
    /// `const N: Integer` parameters of FPC generics.
    pub constant_type: Option<TypeId>,
}

#[derive(Clone, Debug)]
pub struct ConstantDeclaration {
    pub is_resource_string: bool,
    pub is_class_member: bool,
    pub ty: Option<TypeId>,
    pub value: Option<ExpressionId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VariableKind {
    /// Unit level or local variable in a `var` section.
    Variable,
    ThreadVariable,
    /// Field of a class, object or record, including variant record fields and selectors.
    Field,
    /// `class var`, and `var` sections inside a type which follow `class var` semantics.
    ClassVariable,
    /// Delphi inline variable or constant declared in a statement, `for var I := ...`.
    Inline,
    InlineConstant,
    /// `on E: Exception do`.
    ExceptionVariable,
}

#[derive(Clone, Debug)]
pub struct VariableDeclaration {
    pub kind: VariableKind,
    /// `None` for inferred inline variables.
    pub ty: Option<TypeId>,
    pub value: Option<ExpressionId>,
    pub absolute: Option<ExpressionId>,
    /// `external`, `public name`, `cvar`, `static`, ...
    pub directives: List<ProcedureDirective>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParameterModifier {
    Value,
    Const,
    Var,
    Out,
    ConstRef,
}

#[derive(Clone, Debug)]
pub struct ParameterDeclaration {
    pub modifier: ParameterModifier,
    /// `None` for untyped `const`/`var`/`out` parameters.
    pub ty: Option<TypeId>,
    pub default: Option<ExpressionId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProcedureKind {
    Procedure,
    Function,
    Constructor,
    Destructor,
    Operator,
}

#[derive(Clone, Debug)]
pub struct ProcedureDeclaration {
    pub kind: ProcedureKind,
    pub is_class_member: bool,
    /// Declared with the FPC `generic` keyword.
    pub is_generic: bool,
    /// The `TFoo` of `procedure TFoo.Bar`, with the generic arguments written there
    /// (`procedure TFoo<T>.Bar`). Empty for plain declarations.
    pub qualifier: List<NameSegment>,
    pub type_parameters: List<DeclarationId>,
    pub parameters: Vec<DeclarationId>,
    pub result: Option<TypeId>,
    /// `operator + (a, b: T) sum: T`: a named result. Points to a `Variable` declaration.
    pub result_name: Option<DeclarationId>,
    pub directives: List<ProcedureDirective>,
    /// `procedure IFoo.Bar = Baz;` and Delphi's `property`-less method resolution clauses: the
    /// implementing method's name.
    pub resolution_target: Option<TokenIndex>,
    /// Token after the header, i.e. the end of `procedure Foo(...): T; stdcall;`.
    pub header_end: TokenIndex,
    pub body: Option<Body>,
}

impl ProcedureDeclaration {
    pub fn has_directive(&self, name: &str) -> bool {
        self.directives
            .iter()
            .any(|directive| directive.name == name)
    }
}

/// `virtual`, `overload`, `stdcall`, `external 'lib' name 'x'`, `message WM_X`, `deprecated '...'`.
#[derive(Clone, Debug)]
pub struct ProcedureDirective {
    pub name: Name,
    pub span: TokenSpan,
    pub arguments: List<ExpressionId>,
}

#[derive(Clone, Debug)]
pub struct Body {
    /// Local declarations, including nested procedures, in source order.
    pub declarations: Vec<DeclarationId>,
    /// Local `uses`-less body. The compound or `asm` statement.
    pub block: StatementId,
}

#[derive(Clone, Debug)]
pub struct PropertyDeclaration {
    pub is_class_member: bool,
    pub parameters: List<DeclarationId>,
    /// `None` when an inherited property is redeclared.
    pub ty: Option<TypeId>,
    pub index: Option<ExpressionId>,
    pub read: Option<ExpressionId>,
    pub write: Option<ExpressionId>,
    pub stored: Option<ExpressionId>,
    pub default: Option<ExpressionId>,
    pub no_default: bool,
    /// `; default;`: the class' default array property.
    pub is_default_array: bool,
    pub implements: List<TypeId>,
    /// `dispid N`, `readonly`, `writeonly`, `enumerator Current`, ...
    pub directives: List<ProcedureDirective>,
}

// ---------------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------------

/// `TDictionary<string, Integer>` in `System.Generics.Collections.TDictionary<string, Integer>.TPair`.
#[derive(Clone, Debug)]
pub struct NameSegment {
    pub name: Name,
    pub token: TokenIndex,
    pub arguments: List<TypeId>,
}

#[derive(Clone, Debug)]
pub struct TypeNode {
    pub span: TokenSpan,
    pub kind: TypeKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StructureKind {
    Class,
    /// Turbo Pascal style `object`.
    Object,
    Record,
    Interface,
    DispInterface,
    ClassHelper,
    RecordHelper,
    TypeHelper,
    ObjectiveCClass,
    ObjectiveCCategory,
    ObjectiveCProtocol,
    CppClass,
}

impl StructureKind {
    pub fn is_helper(self) -> bool {
        matches!(
            self,
            StructureKind::ClassHelper | StructureKind::RecordHelper | StructureKind::TypeHelper
        )
    }

    pub fn is_interface(self) -> bool {
        matches!(
            self,
            StructureKind::Interface
                | StructureKind::DispInterface
                | StructureKind::ObjectiveCProtocol
        )
    }
}

#[derive(Clone, Debug)]
pub struct StructureType {
    pub kind: StructureKind,
    pub packed: bool,
    pub is_abstract: bool,
    pub is_sealed: bool,
    /// Ancestor class and implemented interfaces, or the ancestor helper.
    pub ancestors: Vec<TypeId>,
    /// `class helper for TFoo`.
    pub helper_for: Option<TypeId>,
    /// `['{...}']` of an interface.
    pub guid: Option<ExpressionId>,
    /// `TFoo = class;`: a forward declaration completed later in the same section.
    pub is_forward: bool,
    /// Fields (variant parts flattened), methods, properties, nested types and constants in source
    /// order.
    pub members: Vec<DeclarationId>,
    /// One entry per visibility section keyword, in source order, for code insertion and folding.
    pub sections: Vec<VisibilitySection>,
    /// The `end` token, `None` for `class;` and `class(TBar);`.
    pub end_token: Option<TokenIndex>,
    /// Types of `case Integer of` selectors, and of named ones too.
    pub variant_selectors: List<TypeId>,
    /// The values in front of the variant parts of a record.
    pub variant_labels: List<ExpressionId>,
    /// `external 'x' name 'y'` of Objective-C, Java and C++ classes, `align 16` behind a record.
    pub directives: List<ProcedureDirective>,
}

#[derive(Clone, Debug)]
pub struct VisibilitySection {
    pub visibility: Visibility,
    /// From the visibility keyword (or the first member for the implicit first section) to the next
    /// section or `end`.
    pub span: TokenSpan,
    /// False for the members in front of the first visibility keyword.
    pub explicit: bool,
}

#[derive(Clone, Debug)]
pub struct ProcedureType {
    pub is_function: bool,
    pub parameters: Vec<DeclarationId>,
    pub result: Option<TypeId>,
    /// `of object`
    pub of_object: bool,
    /// `is nested`
    pub is_nested: bool,
    /// `reference to procedure`
    pub is_reference: bool,
    /// Including the ones after the semicolon: `TFoo = procedure; stdcall;`.
    pub directives: List<ProcedureDirective>,
}

#[derive(Clone, Debug)]
pub enum TypeKind {
    /// `Integer`, `Classes.TList`, `TList<T>.TEnumerator`, `specialize TFPGList<T>`.
    Named(Vec<NameSegment>),
    /// `string`, `string[80]`, `AnsiString(1252)`, `type AnsiString(CP_UTF8)`.
    String {
        length: Option<ExpressionId>,
    },
    /// `1..10`, `'a'..'z'`, `-MaxInt..0`.
    Subrange {
        low: ExpressionId,
        high: ExpressionId,
    },
    Enumeration {
        values: Vec<DeclarationId>,
        /// `{$SCOPEDENUMS ON}` was active: values need the `TEnum.` prefix.
        scoped: bool,
    },
    Set {
        element: TypeId,
        packed: bool,
    },
    Array {
        /// Empty for dynamic and open arrays.
        indexes: Vec<TypeId>,
        element: TypeId,
        packed: bool,
    },
    /// `array of const`
    ArrayOfConst,
    File {
        element: Option<TypeId>,
    },
    Pointer {
        target: TypeId,
    },
    Procedure(Box<ProcedureType>),
    Structure(Box<StructureType>),
    /// `class of TFoo`
    ClassReference {
        target: TypeId,
    },
    /// The argument for a `const N: Integer` parameter of a generic: `TBuffer<16>`. A constant's
    /// name is parsed as `Named`, since only name resolution can tell.
    ConstantArgument(ExpressionId),
    Error,
}

// ---------------------------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Statement {
    pub span: TokenSpan,
    pub kind: StatementKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AssignmentOperator {
    Assign,
    Add,
    Subtract,
    Multiply,
    Divide,
}

#[derive(Clone, Debug)]
pub enum StatementKind {
    Empty,
    /// A procedure call.
    Expression(ExpressionId),
    Assignment {
        operator: AssignmentOperator,
        target: ExpressionId,
        value: ExpressionId,
    },
    /// `begin ... end`, and the statement lists of `repeat`, `try`, `initialization`, ...
    Compound(Vec<StatementId>),
    /// `else if` chains nest in `else_branch` without limit, so follow them in a loop instead of
    /// recursively.
    If {
        condition: ExpressionId,
        then_branch: StatementId,
        else_branch: Option<StatementId>,
    },
    Case {
        selector: ExpressionId,
        arms: Vec<CaseArm>,
        /// A `Compound` with the statements of `else`/`otherwise`.
        else_branch: Option<StatementId>,
    },
    While {
        condition: ExpressionId,
        body: StatementId,
    },
    Repeat {
        body: StatementId,
        condition: ExpressionId,
    },
    For {
        variable: ForVariable,
        from: ExpressionId,
        to: ExpressionId,
        down: bool,
        body: StatementId,
    },
    ForIn {
        variable: ForVariable,
        collection: ExpressionId,
        body: StatementId,
    },
    With {
        subjects: Vec<ExpressionId>,
        body: StatementId,
    },
    TryFinally {
        body: StatementId,
        finally: StatementId,
    },
    TryExcept {
        body: StatementId,
        handlers: Vec<ExceptionHandler>,
        /// The statements of an `except` part without `on`, or after `else`.
        default_handler: Option<StatementId>,
    },
    Raise {
        exception: Option<ExpressionId>,
        at: Vec<ExpressionId>,
    },
    Goto {
        label: TokenIndex,
    },
    /// `name: statement`
    Labeled {
        label: TokenIndex,
        statement: StatementId,
    },
    /// Delphi inline `var A, B: Integer := 1;` or `const X = 1;`.
    InlineDeclaration(Vec<DeclarationId>),
    Assembler,
    Error,
}

#[derive(Clone, Debug)]
pub struct CaseArm {
    pub span: TokenSpan,
    /// Values and `Range` expressions.
    pub labels: Vec<ExpressionId>,
    pub body: StatementId,
}

#[derive(Clone, Copy, Debug)]
pub enum ForVariable {
    Existing(ExpressionId),
    Inline(DeclarationId),
}

#[derive(Clone, Debug)]
pub struct ExceptionHandler {
    pub span: TokenSpan,
    pub variable: Option<DeclarationId>,
    pub exception_type: TypeId,
    pub body: StatementId,
}

// ---------------------------------------------------------------------------------------------
// Expressions
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Expression {
    pub span: TokenSpan,
    pub kind: ExpressionKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinaryOperator {
    Add,
    Subtract,
    Multiply,
    Divide,
    IntegerDivide,
    Modulo,
    Power,
    And,
    Or,
    Xor,
    ShiftLeft,
    ShiftRight,
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    SymmetricDifference,
    In,
    /// Delphi 13 `not in`.
    NotIn,
    Is,
    /// Delphi 13 `is not`.
    IsNot,
    As,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnaryOperator {
    Plus,
    Minus,
    Not,
    /// `@x`
    AddressOf,
    /// `@@x`
    DoubleAddressOf,
}

#[derive(Clone, Debug)]
pub enum ExpressionKind {
    /// Also `string`/`file` keywords used as a cast: `string(x)`, and names of types.
    Name(Name),
    Integer,
    Float,
    String,
    Nil,
    /// `a + b + c + ...` nests in `left` without limit, so walk down that side in a loop instead of
    /// recursively. The operands of `a.b.c` nest up to 500 levels deep, everything else up to 200.
    Binary {
        operator: BinaryOperator,
        left: ExpressionId,
        right: ExpressionId,
    },
    Unary {
        operator: UnaryOperator,
        operand: ExpressionId,
    },
    Parenthesized(ExpressionId),
    /// The name is empty for an unfinished `Foo.`, whose `name_token` is the token after the dot.
    Member {
        base: ExpressionId,
        name: Name,
        name_token: TokenIndex,
    },
    Index {
        base: ExpressionId,
        arguments: Vec<ExpressionId>,
    },
    /// The argument behind the last comma of an unfinished `Foo(a, ` is an `Error` expression.
    Call {
        base: ExpressionId,
        arguments: Vec<Argument>,
    },
    Dereference(ExpressionId),
    /// `Foo<Integer>` or `specialize Foo<Integer>` inside an expression.
    Specialize {
        base: ExpressionId,
        arguments: List<TypeId>,
    },
    /// `inherited` or `inherited Foo`; calls and members wrap it like any other expression.
    Inherited {
        name: Option<(Name, TokenIndex)>,
    },
    /// `[a, b..c]`: a set or an open/dynamic array constructor.
    SetConstructor(Vec<ExpressionId>),
    /// `(1, 2, 3)` in typed constants.
    ArrayConstant(Vec<ExpressionId>),
    /// `(X: 1; Y: 2)` in typed constants.
    RecordConstant(Vec<FieldValue>),
    /// `a..b` in sets, case labels and array constructors.
    Range {
        low: ExpressionId,
        high: ExpressionId,
    },
    /// Delphi 13 `if c then a else b`.
    Conditional {
        condition: ExpressionId,
        then_value: ExpressionId,
        else_value: ExpressionId,
    },
    /// Anonymous method. The declaration is a `Procedure`.
    AnonymousProcedure(DeclarationId),
    /// A type which is not a plain name, e.g. `TypeInfo(array of Byte)`, `^Integer(p)`.
    Type(TypeId),
    Error,
}

#[derive(Clone, Debug)]
pub struct Argument {
    /// `Word.Open(FileName := 'x')`, OLE automation style named arguments.
    pub name: Option<TokenIndex>,
    pub value: ExpressionId,
    /// `Str(x:10:2)`, `WriteLn(x:10)`.
    pub format: List<ExpressionId>,
}

#[derive(Clone, Debug)]
pub struct FieldValue {
    pub name: Name,
    pub name_token: TokenIndex,
    pub value: ExpressionId,
}
