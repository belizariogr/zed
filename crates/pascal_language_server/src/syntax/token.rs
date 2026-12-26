use super::name::Name;

/// Index into [`super::ast::ParsedUnit::files`]. File 0 is the unit's own file, the others are the
/// include files it pulled in, in inclusion order (a file included twice appears twice).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileIndex(pub u16);

impl FileIndex {
    pub const ROOT: FileIndex = FileIndex(0);
}

/// Index into [`super::ast::ParsedUnit::tokens`]: the token stream after preprocessing, that is with
/// inactive `{$IFDEF}` branches removed, include files expanded and macros replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TokenIndex(pub u32);

/// Half-open range of tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TokenSpan {
    pub start: TokenIndex,
    pub end: TokenIndex,
}

impl TokenSpan {
    pub fn new(start: TokenIndex, end: TokenIndex) -> Self {
        Self { start, end }
    }

    pub fn contains(&self, token: TokenIndex) -> bool {
        self.start <= token && token < self.end
    }

    pub fn is_empty(&self) -> bool {
        self.start >= self.end
    }
}

/// A half-open byte range inside one file of a unit. Offsets index the *decoded* UTF-8 text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileRange {
    pub file: FileIndex,
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub file: FileIndex,
    pub start: u32,
    pub end: u32,
    /// The identifier (without the `&` escape), or the keyword's spelling. Empty for other tokens.
    pub name: Name,
    /// The token came out of a `{$DEFINE X := ...}` macro. Its range is the macro's use site, so
    /// several tokens may share one range.
    pub from_macro: bool,
}

impl Token {
    pub fn range(&self) -> FileRange {
        FileRange {
            file: self.file,
            start: self.start,
            end: self.end,
        }
    }
}

/// Only words that are reserved in every dialect get a [`Keyword`]. Words that are special in some
/// positions only (`read`, `virtual`, `private`, `out`, `generic`, `operator`, `message`, ...) are
/// identifiers which the parser recognizes by name, because Pascal allows using them as identifiers
/// everywhere else.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Identifier,
    Keyword(Keyword),
    /// Decimal, `$hex`, `&octal` or `%binary`.
    Integer,
    Float,
    /// A whole character/string constant such as `'a'`, `#13#10`, `'a'#9'b'`, `^M` or a Delphi 12
    /// `'''` multi-line string.
    String,

    Plus,
    Minus,
    Star,
    Slash,
    /// `**`
    Power,
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    /// `><`, symmetric set difference.
    SymmetricDifference,
    /// `<<`, only as a single token where it can not be generics.
    ShiftLeft,
    ShiftRight,
    Assign,
    PlusAssign,
    MinusAssign,
    StarAssign,
    SlashAssign,

    LeftParen,
    RightParen,
    /// `[` or `(.`
    LeftBracket,
    /// `]` or `.)`
    RightBracket,
    Caret,
    At,
    Comma,
    Colon,
    Semicolon,
    Dot,
    DotDot,
    /// `...`, varargs in C style declarations.
    Ellipsis,
    /// Raw text of an `asm` block line, not interpreted.
    AsmText,
    /// A character that is not part of the language.
    Unknown,
    EndOfFile,
}

macro_rules! keywords {
    ($($variant:ident => $text:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum Keyword {
            $($variant,)*
        }

        impl Keyword {
            pub const ALL: &'static [Keyword] = &[$(Keyword::$variant,)*];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Keyword::$variant => $text,)*
                }
            }

            /// `text` must be lowercase.
            pub fn from_lowercase(text: &str) -> Option<Self> {
                match text {
                    $($text => Some(Keyword::$variant),)*
                    _ => None,
                }
            }
        }
    };
}

keywords! {
    And => "and",
    Array => "array",
    As => "as",
    Asm => "asm",
    Begin => "begin",
    Case => "case",
    Class => "class",
    Const => "const",
    Constructor => "constructor",
    Destructor => "destructor",
    DispInterface => "dispinterface",
    Div => "div",
    Do => "do",
    DownTo => "downto",
    Else => "else",
    End => "end",
    Except => "except",
    Exports => "exports",
    File => "file",
    Finalization => "finalization",
    Finally => "finally",
    For => "for",
    Function => "function",
    Goto => "goto",
    If => "if",
    Implementation => "implementation",
    In => "in",
    Inherited => "inherited",
    Initialization => "initialization",
    Inline => "inline",
    Interface => "interface",
    Is => "is",
    Label => "label",
    Library => "library",
    Mod => "mod",
    Nil => "nil",
    Not => "not",
    Object => "object",
    Of => "of",
    Or => "or",
    Packed => "packed",
    Procedure => "procedure",
    Program => "program",
    Property => "property",
    Raise => "raise",
    Record => "record",
    Repeat => "repeat",
    ResourceString => "resourcestring",
    Set => "set",
    Shl => "shl",
    Shr => "shr",
    String => "string",
    Then => "then",
    ThreadVar => "threadvar",
    To => "to",
    Try => "try",
    Type => "type",
    Unit => "unit",
    Until => "until",
    Uses => "uses",
    Var => "var",
    While => "while",
    With => "with",
    Xor => "xor",
}
