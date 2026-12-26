//! Identifiers which only the compiler knows. No source file declares them, so their signatures and
//! descriptions are written here.

use std::sync::LazyLock;

use rustc_hash::FxHashMap;

use super::types::{Primitive, Type};
use crate::syntax::Name;

#[derive(Debug)]
pub struct Builtin {
    /// In its usual spelling.
    pub name: &'static str,
    pub kind: BuiltinKind,
    pub documentation: &'static str,
}

#[derive(Debug)]
pub enum BuiltinKind {
    Type(Primitive),
    PointerType(Primitive),
    Constant {
        ty: Primitive,
        value: &'static str,
    },
    Routine {
        /// One Pascal header per variant.
        signatures: &'static [&'static str],
        result: ResultRule,
    },
}

/// How the type of a call follows from its arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultRule {
    Nothing,
    Fixed(Primitive),
    /// The type of the first argument, which can also be the name of a type.
    FirstArgument,
    /// `High` and `Low`: the index type of arrays, the element type of sets, otherwise the type
    /// itself.
    Bound,
    /// The type of the expression `A + B + ...`.
    Sum,
    /// `Slice`: an open array with the same elements.
    Slice,
    /// `Copy`: strings and arrays stay what they are, pointers to characters become strings.
    Section,
}

impl Builtin {
    /// Compares by address: every name exists once.
    pub fn is(&'static self, other: &'static Builtin) -> bool {
        std::ptr::eq(self, other)
    }

    pub fn is_type(&self) -> bool {
        matches!(
            self.kind,
            BuiltinKind::Type(_) | BuiltinKind::PointerType(_)
        )
    }

    pub fn is_routine(&self) -> bool {
        matches!(self.kind, BuiltinKind::Routine { .. })
    }

    /// The type a type name stands for, and the type of a constant.
    pub fn ty(&self) -> Type {
        match self.kind {
            BuiltinKind::Type(primitive) | BuiltinKind::Constant { ty: primitive, .. } => {
                Type::Primitive(primitive)
            }
            BuiltinKind::PointerType(target) => Type::pointer_to(Type::Primitive(target)),
            BuiltinKind::Routine { .. } => Type::Unknown,
        }
    }

    /// Pascal text for hover and completion.
    pub fn render(&self) -> String {
        match &self.kind {
            BuiltinKind::Type(_) => format!("type {}", self.name),
            BuiltinKind::PointerType(target) => {
                format!("type {} = ^{}", self.name, target.name())
            }
            BuiltinKind::Constant { ty, value } => {
                format!("const {}: {} = {value}", self.name, ty.name())
            }
            BuiltinKind::Routine { signatures, .. } => signatures.join("\n"),
        }
    }
}

static TABLE: LazyLock<FxHashMap<Name, &'static Builtin>> = LazyLock::new(|| {
    all()
        .map(|builtin| (Name::new(builtin.name), builtin))
        .collect()
});

pub fn builtin(name: Name) -> Option<&'static Builtin> {
    TABLE.get(&name).copied()
}

/// All builtins, for completion.
pub fn all() -> impl Iterator<Item = &'static Builtin> {
    [TYPES, POINTERS, CONSTANTS, ROUTINES].into_iter().flatten()
}

macro_rules! types {
    ($($name:literal => $primitive:ident, $documentation:literal;)*) => {
        &[$(Builtin {
            name: $name,
            kind: BuiltinKind::Type(Primitive::$primitive),
            documentation: $documentation,
        },)*]
    };
}

macro_rules! routines {
    ($($name:literal => $result:expr, [$($signature:literal),*], $documentation:literal;)*) => {
        &[$(Builtin {
            name: $name,
            kind: BuiltinKind::Routine { signatures: &[$($signature),*], result: $result },
            documentation: $documentation,
        },)*]
    };
}

use ResultRule::{Bound, FirstArgument, Fixed, Nothing, Section, Slice, Sum};

static TYPES: &[Builtin] = types! {
    "ShortInt" => Int8, "Signed 8 bit integer.";
    "Byte" => UInt8, "Unsigned 8 bit integer.";
    "SmallInt" => Int16, "Signed 16 bit integer.";
    "Word" => UInt16, "Unsigned 16 bit integer.";
    "LongInt" => Int32, "Signed 32 bit integer.";
    "LongWord" => UInt32, "Unsigned 32 bit integer.";
    "Int64" => Int64, "Signed 64 bit integer.";
    "QWord" => UInt64, "Unsigned 64 bit integer.";
    "UInt64" => UInt64, "Unsigned 64 bit integer.";
    "Integer" => Int32, "Signed 32 bit integer.";
    "Cardinal" => UInt32, "Unsigned 32 bit integer.";
    "DWord" => UInt32, "Unsigned 32 bit integer.";
    "FixedInt" => Int32, "Signed 32 bit integer on all platforms.";
    "FixedUInt" => UInt32, "Unsigned 32 bit integer on all platforms.";
    "NativeInt" => Int64, "Signed integer with the size of a pointer.";
    "NativeUInt" => UInt64, "Unsigned integer with the size of a pointer.";
    "SizeInt" => Int64, "Signed integer for sizes and lengths.";
    "SizeUInt" => UInt64, "Unsigned integer for sizes and lengths.";
    "PtrInt" => Int64, "Signed integer with the size of a pointer.";
    "PtrUInt" => UInt64, "Unsigned integer with the size of a pointer.";
    "Single" => Single, "Floating point number with 4 bytes.";
    "Double" => Double, "Floating point number with 8 bytes.";
    "Real" => Double, "Floating point number with 8 bytes.";
    "Real48" => Real48, "Floating point number of Turbo Pascal with 6 bytes.";
    "Extended" => Extended, "Floating point number with the highest precision of the platform.";
    "CExtended" => Extended, "The type `long double` of C.";
    "Comp" => Comp, "64 bit integer computed by the floating point unit.";
    "Currency" => Currency, "Fixed point number with four decimals.";
    "Boolean" => Boolean, "Truth value with one byte.";
    "Boolean8" => Boolean, "Truth value with one byte.";
    "Boolean16" => Boolean16, "Truth value with two bytes.";
    "Boolean32" => Boolean32, "Truth value with four bytes.";
    "Boolean64" => Boolean64, "Truth value with eight bytes.";
    "ByteBool" => ByteBool, "Truth value with one byte for which every value but 0 is true.";
    "WordBool" => WordBool, "Truth value with two bytes for which every value but 0 is true.";
    "LongBool" => LongBool, "Truth value with four bytes for which every value but 0 is true.";
    "QWordBool" => QWordBool, "Truth value with eight bytes for which every value but 0 is true.";
    "AnsiChar" => AnsiChar, "Character with one byte.";
    "WideChar" => WideChar, "UTF-16 code unit.";
    "Char" => CharAsAnsi, "Character: AnsiChar, or WideChar when strings are Unicode strings.";
    "ShortString" => ShortString, "String of at most 255 characters, stored in place.";
    "OpenString" => ShortString, "Parameter type which accepts short strings of any length.";
    "AnsiString" => AnsiString, "Reference counted string of single byte characters.";
    "LongString" => AnsiString, "Reference counted string of single byte characters.";
    "UTF8String" => AnsiString, "Reference counted string encoded in UTF-8.";
    "RawByteString" => AnsiString, "Reference counted string without a defined encoding.";
    "WideString" => WideString, "UTF-16 string, a BSTR on Windows.";
    "UnicodeString" => UnicodeString, "Reference counted UTF-16 string.";
    "Pointer" => Pointer, "Untyped pointer.";
    "FarPointer" => Pointer, "Untyped pointer with a segment.";
    "NearPointer" => Pointer, "Untyped pointer without a segment.";
    "Variant" => Variant, "Value of a type chosen at run time.";
    "OleVariant" => OleVariant, "Variant which can only hold types known to COM.";
    "Text" => Text, "Text file.";
    "TextFile" => Text, "Text file.";
    "TypedFile" => Text, "File with elements of one type.";
};

static POINTERS: &[Builtin] = &[
    Builtin {
        name: "PChar",
        kind: BuiltinKind::PointerType(Primitive::CharAsAnsi),
        documentation: "Pointer to a character, or to a string which ends with #0.",
    },
    Builtin {
        name: "PAnsiChar",
        kind: BuiltinKind::PointerType(Primitive::AnsiChar),
        documentation: "Pointer to a character, or to a string which ends with #0.",
    },
    Builtin {
        name: "PWideChar",
        kind: BuiltinKind::PointerType(Primitive::WideChar),
        documentation: "Pointer to a character, or to a string which ends with #0.",
    },
];

static CONSTANTS: &[Builtin] = &[
    Builtin {
        name: "True",
        kind: BuiltinKind::Constant {
            ty: Primitive::Boolean,
            value: "1",
        },
        documentation: "",
    },
    Builtin {
        name: "False",
        kind: BuiltinKind::Constant {
            ty: Primitive::Boolean,
            value: "0",
        },
        documentation: "",
    },
];

static ROUTINES: &[Builtin] = routines! {
    "Concat" => Sum, ["function Concat(S1, S2, ...: string): string",
        "function Concat(A1, A2, ...: array of T): array of T"],
        "Joins strings or dynamic arrays.";
    "Write" => Nothing, ["procedure Write([var F: Text;] Args: arguments)"],
        "Writes values to a file, or to the standard output.";
    "WriteLn" => Nothing, ["procedure WriteLn([var F: Text;] Args: arguments)"],
        "Writes values and the end of the line to a text file, or to the standard output.";
    "WriteStr" => Nothing, ["procedure WriteStr(out S: string; Args: arguments)"],
        "Writes values into a string.";
    "Read" => Nothing, ["procedure Read([var F: Text;] var Args: arguments)"],
        "Reads values from a file, or from the standard input.";
    "ReadLn" => Nothing, ["procedure ReadLn([var F: Text;] var Args: arguments)"],
        "Reads values from a text file and goes to the next line.";
    "ReadStr" => Nothing, ["procedure ReadStr(const S: string; var Args: arguments)"],
        "Reads values from a string.";
    "Assigned" => Fixed(Primitive::Boolean), ["function Assigned(P: Pointer): Boolean"],
        "Returns whether a pointer, class instance, interface or procedural variable is not nil.";
    "Ofs" => Fixed(Primitive::UInt64), ["function Ofs(var X): LongInt"],
        "Returns the offset of a variable in its segment.";
    "Seg" => Fixed(Primitive::UInt64), ["function Seg(var X): LongInt"],
        "Returns the segment of a variable.";
    "SizeOf" => Fixed(Primitive::Int64), ["function SizeOf(X: AnyType): NativeInt"],
        "Returns the size of a variable or type in bytes.";
    "BitSizeOf" => Fixed(Primitive::Int64), ["function BitSizeOf(X: AnyType): NativeInt"],
        "Returns the size of a variable or type in bits.";
    "TypeOf" => Fixed(Primitive::Pointer), ["function TypeOf(T: ObjectType): Pointer"],
        "Returns the address of the virtual method table of an object type.";
    "Low" => Bound, ["function Low(X: OrdinalTypeOrArray): Ordinal"],
        "Returns the smallest value of an ordinal type, or the first index of an array or string.";
    "High" => Bound, ["function High(X: OrdinalTypeOrArray): Ordinal"],
        "Returns the largest value of an ordinal type, or the last index of an array or string.";
    "Slice" => Slice, ["function Slice(var A: array; Count: Integer): array"],
        "Passes the first elements of an array as an open array.";
    "Ord" => Fixed(Primitive::Integer), ["function Ord(X: Ordinal): LongInt"],
        "Returns the number of an ordinal value.";
    "Chr" => Fixed(Primitive::CharAsAnsi), ["function Chr(X: LongInt): Char"],
        "Returns the character with a code.";
    "Pred" => FirstArgument, ["function Pred(X: Ordinal): Ordinal"],
        "Returns the previous value of an ordinal type.";
    "Succ" => FirstArgument, ["function Succ(X: Ordinal): Ordinal"],
        "Returns the next value of an ordinal type.";
    "Include" => Nothing, ["procedure Include(var S: set of T; I: T)"],
        "Adds an element to a set.";
    "Exclude" => Nothing, ["procedure Exclude(var S: set of T; I: T)"],
        "Removes an element from a set.";
    "Pack" => Nothing, ["procedure Pack(const A: array; I: Index; var Z: packed array)"],
        "Copies elements of an array into a packed array.";
    "Unpack" => Nothing, ["procedure Unpack(const Z: packed array; var A: array; I: Index)"],
        "Copies a packed array into an array.";
    "Break" => Nothing, ["procedure Break"], "Leaves the innermost loop.";
    "Continue" => Nothing, ["procedure Continue"],
        "Goes on with the next iteration of the innermost loop.";
    "Exit" => Nothing, ["procedure Exit", "procedure Exit(Value: ResultType)"],
        "Leaves the routine, optionally setting its result.";
    "Leave" => Nothing, ["procedure Leave"], "Leaves the innermost loop (Mac Pascal).";
    "Cycle" => Nothing, ["procedure Cycle"],
        "Goes on with the next iteration of the innermost loop (Mac Pascal).";
    "Inc" => Nothing, ["procedure Inc(var X: Ordinal)",
        "procedure Inc(var X: Ordinal; Increment: LongInt)"],
        "Increases an ordinal variable or pointer.";
    "Dec" => Nothing, ["procedure Dec(var X: Ordinal)",
        "procedure Dec(var X: Ordinal; Decrement: LongInt)"],
        "Decreases an ordinal variable or pointer.";
    "Str" => Nothing, ["procedure Str(X[: Width[: Decimals]]; var S: string)"],
        "Converts a number into a string.";
    "Val" => Nothing, ["procedure Val(const S: string; var V; var Code: Integer)"],
        "Converts a string into a number. Code is the position of the first invalid character, or 0.";
    "Assert" => Nothing, ["procedure Assert(Expression: Boolean)",
        "procedure Assert(Expression: Boolean; const Message: string)"],
        "Raises EAssertionFailed when the expression is false and assertions are enabled.";
    "Addr" => Fixed(Primitive::Pointer), ["function Addr(X: AnyVariable): Pointer"],
        "Returns the address of a variable or routine.";
    "FarAddr" => Fixed(Primitive::Pointer), ["function FarAddr(X: AnyVariable): FarPointer"],
        "Returns the address of a variable or routine with its segment.";
    "TypeInfo" => Fixed(Primitive::Pointer), ["function TypeInfo(T: AnyType): Pointer"],
        "Returns the run time type information of a type.";
    "GetTypeKind" => Fixed(Primitive::Integer), ["function GetTypeKind(T: AnyType): TTypeKind"],
        "Returns the kind of a type as a constant.";
    "IsManagedType" => Fixed(Primitive::Boolean), ["function IsManagedType(T: AnyType): Boolean"],
        "Returns whether variables of the type need initialization and finalization.";
    "IsConstValue" => Fixed(Primitive::Boolean), ["function IsConstValue(X: AnyValue): Boolean"],
        "Returns whether the compiler knows the value.";
    "HasWeakRef" => Fixed(Primitive::Boolean), ["function HasWeakRef(T: AnyType): Boolean"],
        "Returns whether the type contains weak references.";
    "SetLength" => Nothing, ["procedure SetLength(var S: string; Length: SizeInt)",
        "procedure SetLength(var A: array of T; Length: SizeInt[; ...])"],
        "Changes the length of a string or dynamic array.";
    "SetString" => Nothing, ["procedure SetString(out S: string; Buffer: PChar; Length: SizeInt)"],
        "Fills a string from a buffer.";
    "Length" => Fixed(Primitive::Int64), ["function Length(S: string): SizeInt",
        "function Length(A: array): SizeInt"],
        "Returns the number of characters of a string or elements of an array.";
    "Copy" => Section, ["function Copy(S: string; Index, Count: SizeInt): string",
        "function Copy(A: array of T; Index, Count: SizeInt): array of T"],
        "Returns a part of a string or dynamic array. Characters of strings are counted from 1.";
    "Insert" => Nothing, ["procedure Insert(Source: string; var S: string; Index: SizeInt)",
        "procedure Insert(Source: T; var A: array of T; Index: SizeInt)"],
        "Inserts into a string or dynamic array.";
    "Delete" => Nothing, ["procedure Delete(var S: string; Index, Count: SizeInt)",
        "procedure Delete(var A: array of T; Index, Count: SizeInt)"],
        "Removes a part of a string or dynamic array.";
    "Initialize" => Nothing, ["procedure Initialize(var X[; Count: SizeInt])"],
        "Prepares the managed fields of a variable in memory of its own.";
    "Finalize" => Nothing, ["procedure Finalize(var X[; Count: SizeInt])"],
        "Releases the managed fields of a variable.";
    "New" => FirstArgument, ["procedure New(var P: ^T)", "procedure New(var P: ^T; Constructor)",
        "function New(PT: type [; Constructor]): PT"],
        "Allocates memory for the variable a pointer refers to.";
    "Dispose" => Nothing, ["procedure Dispose(P: ^T)", "procedure Dispose(P: ^T; Destructor)"],
        "Releases memory allocated with New.";
    "Get_Frame" => Fixed(Primitive::Pointer), ["function Get_Frame: Pointer"],
        "Returns the frame pointer of the routine.";
    "Unaligned" => FirstArgument, ["function Unaligned(X: T): T"],
        "Accesses a variable whose address may not be a multiple of its alignment.";
    "Aligned" => FirstArgument, ["function Aligned(X: T): T"],
        "Accesses a variable whose address is a multiple of its alignment.";
    "Volatile" => FirstArgument, ["function Volatile(X: T): T"],
        "Accesses a variable without optimizations.";
    "Default" => FirstArgument, ["function Default(T: AnyType): T"],
        "Returns the value of a type with all bytes zero.";
    "AtomicIncrement" => FirstArgument, ["function AtomicIncrement(var X: T[; Increment: T]): T"],
        "Increases a variable shared by threads and returns the new value.";
    "AtomicDecrement" => FirstArgument, ["function AtomicDecrement(var X: T[; Decrement: T]): T"],
        "Decreases a variable shared by threads and returns the new value.";
    "AtomicExchange" => FirstArgument, ["function AtomicExchange(var X: T; Value: T): T"],
        "Replaces the value of a variable shared by threads and returns the old one.";
    "AtomicCmpExchange" => FirstArgument, [
        "function AtomicCmpExchange(var X: T; NewValue, Comparand: T[; out Succeeded: Boolean]): T"],
        "Replaces the value of a variable if it equals Comparand and returns the old one.";
    "ObjCSelector" => Fixed(Primitive::Pointer), ["function ObjCSelector(const Name: string): SEL"],
        "Returns the selector for a message of Objective-C.";
    "ObjCEncode" => Fixed(Primitive::AnsiString), ["function ObjCEncode(T: AnyType): string"],
        "Returns the Objective-C encoding of a type.";
    "fpc_eh_return_data_regno" => Fixed(Primitive::Integer),
        ["function fpc_eh_return_data_regno(N: Integer): Integer"], "";
    "Fail" => Nothing, ["procedure Fail"],
        "Ends the constructor of an object and releases its memory.";
    "ReturnAddress" => Fixed(Primitive::Pointer), ["function ReturnAddress: Pointer"],
        "Returns the address to which the routine returns.";
    "Swap" => FirstArgument, ["function Swap(X: Integer): Integer"],
        "Exchanges the high and low half of an integer.";
    "Trunc" => Fixed(Primitive::Int64), ["function Trunc(X: Real): Int64"],
        "Removes the decimals of a number.";
    "Round" => Fixed(Primitive::Int64), ["function Round(X: Real): Int64"],
        "Rounds to the nearest integer, halves to the even one.";
    "Abs" => FirstArgument, ["function Abs(X: Number): Number"], "Returns the absolute value.";
    "Sqr" => FirstArgument, ["function Sqr(X: Number): Number"], "Returns the square.";
    "Odd" => Fixed(Primitive::Boolean), ["function Odd(X: Integer): Boolean"],
        "Returns whether a number is odd.";
    "Pi" => Fixed(Primitive::Extended), ["function Pi: Extended"], "Returns 3.14159...";
    "Hi" => Fixed(Primitive::UInt8), ["function Hi(X: Word): Byte"],
        "Returns the high byte of a word.";
    "Lo" => Fixed(Primitive::UInt8), ["function Lo(X: Word): Byte"],
        "Returns the low byte of a word.";
    "RunError" => Nothing, ["procedure RunError[(Code: Word)]"],
        "Ends the program with a run time error.";
};
