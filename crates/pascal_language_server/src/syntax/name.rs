use std::{fmt, sync::LazyLock};

use parking_lot::RwLock;
use rustc_hash::FxHashMap;

use super::token::Keyword;

/// A case-insensitive Pascal identifier.
///
/// Pascal identifiers compare without regard to case, so the interner stores the lowercase
/// spelling and two `Name`s are equal exactly when Pascal considers the identifiers equal. The
/// spelling used in the source is recovered from the token's range.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Name(u32);

struct Interner {
    indices: FxHashMap<&'static str, u32>,
    names: Vec<&'static str>,
}

static INTERNER: LazyLock<RwLock<Interner>> = LazyLock::new(|| {
    // `Name::keyword` and the constants of `names` rely on this order.
    let names: Vec<&'static str> = std::iter::once("")
        .chain(Keyword::ALL.iter().map(|keyword| keyword.as_str()))
        .chain(names::ALL.iter().copied())
        .collect();
    let indices = names
        .iter()
        .enumerate()
        .map(|(index, text)| (*text, index as u32))
        .collect();
    RwLock::new(Interner { indices, names })
});

impl Name {
    pub const EMPTY: Name = Name(0);

    pub fn new(text: &str) -> Self {
        if text.chars().any(char::is_uppercase) {
            Self::intern(&text.to_lowercase())
        } else {
            Self::intern(text)
        }
    }

    fn intern(lowercase: &str) -> Self {
        if let Some(index) = INTERNER.read().indices.get(lowercase) {
            return Name(*index);
        }
        let mut interner = INTERNER.write();
        if let Some(index) = interner.indices.get(lowercase) {
            return Name(*index);
        }
        let index = interner.names.len() as u32;
        // Identifiers are leaked on purpose: the set of distinct identifiers in a code base is
        // small, and `'static` strings keep `Name` a plain `Copy` integer.
        let text: &'static str = Box::leak(lowercase.to_owned().into_boxed_str());
        interner.names.push(text);
        interner.indices.insert(text, index);
        Name(index)
    }

    /// The lowercase spelling.
    pub fn as_str(self) -> &'static str {
        INTERNER
            .read()
            .names
            .get(self.0 as usize)
            .copied()
            .unwrap_or_default()
    }

    pub fn is_empty(self) -> bool {
        self == Self::EMPTY
    }

    /// The reserved word with this spelling.
    pub fn keyword(self) -> Option<Keyword> {
        let index = (self.0 as usize).checked_sub(1)?;
        Keyword::ALL.get(index).copied()
    }

    pub const fn of_keyword(keyword: Keyword) -> Self {
        Name(keyword as u32 + 1)
    }
}

impl fmt::Debug for Name {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "`{}`", self.as_str())
    }
}

impl fmt::Display for Name {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl PartialEq<str> for Name {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for Name {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

macro_rules! known_names {
    ($($constant:ident => $text:literal,)*) => {
        /// Words with a meaning in some positions only, for cheap comparison with a [`Name`].
        pub mod names {
            use super::{super::token::Keyword, Name};

            #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
            enum Position {
                $($constant,)*
            }

            $(
                pub const $constant: Name =
                    Name(1 + Keyword::ALL.len() as u32 + Position::$constant as u32);
            )*

            pub(super) const ALL: &[&str] = &[$($text,)*];
        }
    };
}

known_names! {
    ABS => "abs",
    ABSOLUTE => "absolute",
    ABSTRACT => "abstract",
    ADD => "add",
    ADDREF => "addref",
    ALIAS => "alias",
    ALIGN => "align",
    ANSICHAR => "ansichar",
    ANSISTRING => "ansistring",
    ASMNAME => "asmname",
    ASSEMBLER => "assembler",
    ASSIGN => "assign",
    AT => "at",
    AUTOMATED => "automated",
    BITPACKED => "bitpacked",
    BITWISEAND => "bitwiseand",
    BITWISEOR => "bitwiseor",
    BITWISEXOR => "bitwisexor",
    BOOLEAN => "boolean",
    BYTE => "byte",
    CARDINAL => "cardinal",
    CBLOCK => "cblock",
    CDECL => "cdecl",
    CHAR => "char",
    COMPILERPROC => "compilerproc",
    COMPILERVERSION => "compilerversion",
    CONSTREF => "constref",
    CONTAINS => "contains",
    COPY => "copy",
    CPPCLASS => "cppclass",
    CPPDECL => "cppdecl",
    CVAR => "cvar",
    DEC => "dec",
    DECLARED => "declared",
    DEFAULT => "default",
    DEFINED => "defined",
    DELAYED => "delayed",
    DEPENDENCY => "dependency",
    DEPRECATED => "deprecated",
    DISPID => "dispid",
    DIVIDE => "divide",
    DOUBLE => "double",
    DYNAMIC => "dynamic",
    ENUMERATOR => "enumerator",
    EQUAL => "equal",
    EXIT => "exit",
    EXPERIMENTAL => "experimental",
    EXPLICIT => "explicit",
    EXPORT => "export",
    EXTENDED => "extended",
    EXTERNAL => "external",
    FALSE => "false",
    FAR => "far",
    FAR16 => "far16",
    FILEEXISTS => "fileexists",
    FINAL => "final",
    FINALIZE => "finalize",
    FIRST => "first",
    FORWARD => "forward",
    GENERIC => "generic",
    GREATERTHAN => "greaterthan",
    GREATERTHANOREQUAL => "greaterthanorequal",
    HARDFLOAT => "hardfloat",
    HELPER => "helper",
    HIGH => "high",
    HUGE => "huge",
    IMPLEMENTS => "implements",
    IMPLICIT => "implicit",
    INC => "inc",
    INDEX => "index",
    INITIALIZE => "initialize",
    INT64 => "int64",
    INTEGER => "integer",
    INTERNCONST => "internconst",
    INTERNPROC => "internproc",
    INTERRUPT => "interrupt",
    IOCHECK => "iocheck",
    LAST => "last",
    LEFTSHIFT => "leftshift",
    LEGACY => "legacy",
    LESSTHAN => "lessthan",
    LESSTHANOREQUAL => "lessthanorequal",
    LOCAL => "local",
    LOCATION => "location",
    LOGICALAND => "logicaland",
    LOGICALNOT => "logicalnot",
    LOGICALOR => "logicalor",
    LOGICALXOR => "logicalxor",
    LONGINT => "longint",
    LONGWORD => "longword",
    LOW => "low",
    MESSAGE => "message",
    MODULUS => "modulus",
    MS_ABI_CDECL => "ms_abi_cdecl",
    MS_ABI_DEFAULT => "ms_abi_default",
    MULTIPLY => "multiply",
    MWPASCAL => "mwpascal",
    NAME => "name",
    NATIVE => "native",
    NATIVEINT => "nativeint",
    NATIVEUINT => "nativeuint",
    NEAR => "near",
    NEGATIVE => "negative",
    NESTED => "nested",
    NODEFAULT => "nodefault",
    NOINLINE => "noinline",
    NORETURN => "noreturn",
    NOSTACKFRAME => "nostackframe",
    NOTEQUAL => "notequal",
    OBJCCATEGORY => "objccategory",
    OBJCCLASS => "objcclass",
    OBJCPROTOCOL => "objcprotocol",
    OLDFPCCALL => "oldfpccall",
    ON => "on",
    OPENSTRING => "openstring",
    OPERATOR => "operator",
    OPTION => "option",
    OPTIONAL => "optional",
    ORD => "ord",
    OTHERWISE => "otherwise",
    OUT => "out",
    OVERLOAD => "overload",
    OVERRIDE => "override",
    PACKAGE => "package",
    PASCAL => "pascal",
    PBYTE => "pbyte",
    PCHAR => "pchar",
    PLATFORM => "platform",
    POINTER => "pointer",
    POSITIVE => "positive",
    PRIVATE => "private",
    PROMISING => "promising",
    PROTECTED => "protected",
    PTRINT => "ptrint",
    PTRUINT => "ptruint",
    PUBLIC => "public",
    PUBLISHED => "published",
    QWORD => "qword",
    READ => "read",
    READONLY => "readonly",
    REAL => "real",
    REFERENCE => "reference",
    REGISTER => "register",
    REINTRODUCE => "reintroduce",
    REQUIRED => "required",
    REQUIRES => "requires",
    RESIDENT => "resident",
    RETURN => "return",
    RESULT => "result",
    RIGHTSHIFT => "rightshift",
    RTLPROC => "rtlproc",
    RTLVERSION => "rtlversion",
    SAFECALL => "safecall",
    SAVEREGISTERS => "saveregisters",
    SEALED => "sealed",
    SECTION => "section",
    SELF => "self",
    SHORTINT => "shortint",
    SHORTSTRING => "shortstring",
    SINGLE => "single",
    SIZEOF => "sizeof",
    SMALLINT => "smallint",
    SOFTFLOAT => "softfloat",
    SPECIALIZE => "specialize",
    STATIC => "static",
    STDCALL => "stdcall",
    STORED => "stored",
    STRICT => "strict",
    SUBTRACT => "subtract",
    SUSPENDING => "suspending",
    SYSCALL => "syscall",
    SYSV => "sysv",
    SYSV_ABI_CDECL => "sysv_abi_cdecl",
    SYSV_ABI_DEFAULT => "sysv_abi_default",
    TRUE => "true",
    TRUNC => "trunc",
    UINT64 => "uint64",
    UNDEFINED => "undefined",
    UNICODESTRING => "unicodestring",
    UNIMPLEMENTED => "unimplemented",
    UNIV => "univ",
    UNMANAGED => "unmanaged",
    UNSAFE => "unsafe",
    VARARGS => "varargs",
    VARIANT => "variant",
    VECTORCALL => "vectorcall",
    VIRTUAL => "virtual",
    WASMFUNCREF => "wasmfuncref",
    WEAKEXTERNAL => "weakexternal",
    WIDECHAR => "widechar",
    WIDESTRING => "widestring",
    WINAPI => "winapi",
    WORD => "word",
    WRITE => "write",
    WRITEONLY => "writeonly",
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_ignore_case() {
        assert_eq!(Name::new("FooBar"), Name::new("foobar"));
        assert_eq!(Name::new("FooBar").as_str(), "foobar");
        assert_eq!(Name::new("Ação"), Name::new("AÇÃO"));
        assert_eq!(Name::new(""), Name::EMPTY);
    }

    #[test]
    fn known_names_match_their_spelling() {
        assert_eq!(names::VIRTUAL.as_str(), "virtual");
        assert_eq!(Name::new("Virtual"), names::VIRTUAL);
        assert_eq!(Name::new("WriteOnly"), names::WRITEONLY);
        for keyword in Keyword::ALL {
            let name = Name::new(keyword.as_str());
            assert_eq!(name.keyword(), Some(*keyword));
            assert_eq!(name, Name::of_keyword(*keyword));
        }
        assert_eq!(names::VIRTUAL.keyword(), None);
        assert_eq!(Name::EMPTY.keyword(), None);
        for text in names::ALL {
            assert_eq!(Name::new(text).as_str(), *text);
            assert_eq!(Keyword::from_lowercase(text), None);
        }
    }
}
