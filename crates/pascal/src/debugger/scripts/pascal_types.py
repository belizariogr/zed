"""Types, values and text formatting of Object Pascal, shared by the GDB and LLDB scripts.

The debugger scripts work on "typed memory": a backend (pascal_gdb, pascal_lldb)
translates the types of the debugger to `Type` and reads the memory of the
debuggee, pascal_reader decodes the layouts of the Free Pascal runtime library
and pascal_evaluator evaluates Pascal expressions. Only the backends import gdb
or lldb. Everything here must run on Python 3.8, the oldest one that supported
versions of GDB are linked with.
"""

import datetime
import re
import struct


class PascalError(Exception):
    """An error whose text can be shown to the user."""


class CallsDisabled(PascalError):
    """The expression needs a function call, which its context does not allow."""


INTEGER = "integer"
BOOLEAN = "boolean"
CHAR = "char"
FLOAT = "float"
CURRENCY = "currency"
DATETIME = "datetime"
ENUM = "enumeration"
SET = "set"
POINTER = "pointer"
CLASS = "class"
CLASS_REFERENCE = "class reference"
INTERFACE = "interface"
RECORD = "record"
ARRAY = "array"
DYNAMIC_ARRAY = "dynamic array"
OPEN_ARRAY = "open array"
ANSI_STRING = "ansistring"
UNICODE_STRING = "unicodestring"
WIDE_STRING = "widestring"  # only Windows has a type of its own (BSTR)
SHORT_STRING = "shortstring"
STRING_LITERAL = "string literal"
PROCEDURE = "procedure"
METHOD = "method"
VARIANT = "variant"
GUID = "guid"
NIL = "nil"
VOID = "void"
UNKNOWN = "unknown"

STRINGS = (ANSI_STRING, UNICODE_STRING, WIDE_STRING, SHORT_STRING, STRING_LITERAL)
POINTERS = (POINTER, CLASS, CLASS_REFERENCE, INTERFACE, PROCEDURE, NIL)
ARRAYS = (ARRAY, DYNAMIC_ARRAY, OPEN_ARRAY)
NUMBERS = (INTEGER, FLOAT, CURRENCY, DATETIME)
ORDINALS = (INTEGER, BOOLEAN, CHAR, ENUM)


class Field:
    __slots__ = ("name", "offset", "type", "alias")

    def __init__(self, name, offset, type_, alias=False):
        self.name = name
        self.offset = offset
        self.type = type_
        self.alias = alias  # a property that the debug information describes as a field


class Type:
    """A Pascal type.

    `element`, `fields`, `base` and `enumerators` can be functions that are
    called on first use: the types of a program refer to each other in cycles.
    """

    def __init__(self, kind, name, size, element=None, fields=None, base=None, enumerators=None, **attributes):
        self.kind = kind
        self.name = name
        self.size = size
        self._element = element
        self._fields = fields
        self._base = base
        self._enumerators = enumerators
        self.signed = True
        self.low = 0  # of arrays and subranges
        self.high = None
        self.low_known = True  # LLDB does not have the lower bound of arrays
        self.index_type = None
        self.index_names = None  # {index: text} of arrays indexed by enumerations or characters
        self.runtime_name = None  # name in the VMT, with the case of the source
        self.unit = None
        self.native = None  # type of the debugger
        self.element_names = {}  # {ordinal: name} of a set whose element type is not known
        self.string_kind = None  # a character pointer that may be this kind of string (DWARF 2)
        self.parameters = None  # function that returns the parameter types of a procedural type
        for name, value in attributes.items():
            setattr(self, name, value)

    @property
    def element(self):
        if callable(self._element):
            self._element = self._element()
        return self._element

    @property
    def fields(self):
        if callable(self._fields):
            self._fields = self._fields()
        return self._fields or []

    @property
    def base(self):
        if callable(self._base):
            self._base = self._base()
        return self._base

    @property
    def enumerators(self):
        """[(name, ordinal value)]"""
        if callable(self._enumerators):
            self._enumerators = self._enumerators()
        return self._enumerators or []

    def ancestry(self):
        """This type and its base types. Damaged debug information must not loop forever."""
        type_, count = self, 0
        while type_ is not None and count < 64:
            yield type_
            type_, count = type_.base, count + 1

    def __repr__(self):
        return "Type(%s, %s, %s)" % (self.kind, self.name, self.size)


class LazyType:
    """A type that is converted when one of its attributes is used."""

    __slots__ = ("_convert", "_type")

    def __init__(self, convert):
        object.__setattr__(self, "_convert", convert)
        object.__setattr__(self, "_type", None)

    def _get(self):
        if self._type is None:
            object.__setattr__(self, "_type", self._convert())
        return self._type

    def __getattr__(self, name):
        return getattr(self._get(), name)

    def __setattr__(self, name, value):
        setattr(self._get(), name, value)


class Value:
    """Typed memory of the debuggee, a register or a value computed by the evaluator."""

    __slots__ = ("type", "address", "literal", "text", "length", "children", "register")

    def __init__(self, type_, address=None, literal=None, text=None, length=None, children=None, register=None):
        self.type = type_
        self.address = address
        self.literal = literal
        self.register = register  # raw bytes
        self.text = text  # replaces the decoded value
        self.length = length  # of open arrays
        self.children = children  # replaces the decoded children: [(name, Value, expression)] or a function

    @property
    def kind(self):
        return self.type.kind


INT64_TYPE = Type(INTEGER, "Int64", 8)
BOOLEAN_TYPE = Type(BOOLEAN, "Boolean", 1)
DOUBLE_TYPE = Type(FLOAT, "Double", 8)
STRING_TYPE = Type(STRING_LITERAL, "String", 8)
CHAR_TYPE = Type(CHAR, "Char", 1)
NIL_TYPE = Type(NIL, "Pointer", 8)
SET_TYPE = Type(SET, "set", 32)
VOID_TYPE = Type(VOID, "", 0)


def literal(value):
    """The Value of a Python value."""
    if isinstance(value, Value):
        return value
    if value is None:
        return Value(NIL_TYPE, literal=0)
    if isinstance(value, bool):
        return Value(BOOLEAN_TYPE, literal=value)
    if isinstance(value, int):
        return Value(INT64_TYPE, literal=value)
    if isinstance(value, float):
        return Value(DOUBLE_TYPE, literal=value)
    if isinstance(value, str):
        return Value(STRING_TYPE, literal=value)
    if isinstance(value, (set, frozenset)):
        return Value(SET_TYPE, literal=frozenset(value))
    raise PascalError("unsupported value")


def character(value):
    return Value(CHAR_TYPE, literal=value)


def text_value(text, children=None):
    """A read-only text shown in the place of a value."""
    return Value(VOID_TYPE, text=text, children=children)


INTEGER_TYPES = {
    "byte": (1, False),
    "uint8": (1, False),
    "shortint": (1, True),
    "int8": (1, True),
    "word": (2, False),
    "uint16": (2, False),
    "smallint": (2, True),
    "int16": (2, True),
    "longint": (4, True),
    "integer": (4, True),
    "int32": (4, True),
    "hresult": (4, True),
    "longword": (4, False),
    "cardinal": (4, False),
    "dword": (4, False),
    "uint32": (4, False),
    "int64": (8, True),
    "comp": (8, True),
    "qword": (8, False),
    "uint64": (8, False),
}
POINTER_SIZED_TYPES = {
    "nativeint": True,
    "ptrint": True,
    "sizeint": True,
    "intptr": True,
    "nativeuint": False,
    "ptruint": False,
    "sizeuint": False,
    "uintptr": False,
    "thandle": False,
}
SIMPLE_TYPES = {
    "boolean": (BOOLEAN, 1),
    "boolean8": (BOOLEAN, 1),
    "bytebool": (BOOLEAN, 1),
    "boolean16": (BOOLEAN, 2),
    "wordbool": (BOOLEAN, 2),
    "boolean32": (BOOLEAN, 4),
    "longbool": (BOOLEAN, 4),
    "bool": (BOOLEAN, 4),
    "boolean64": (BOOLEAN, 8),
    "qwordbool": (BOOLEAN, 8),
    "char": (CHAR, 1),
    "ansichar": (CHAR, 1),
    "widechar": (CHAR, 2),
    "unicodechar": (CHAR, 2),
    "single": (FLOAT, 4),
    "double": (FLOAT, 8),
    "real": (FLOAT, 8),
    "extended": (FLOAT, 10),
    "currency": (CURRENCY, 8),
    "tdatetime": (DATETIME, 8),
    "tdate": (DATETIME, 8),
    "ttime": (DATETIME, 8),
    "shortstring": (SHORT_STRING, 256),
    "tguid": (GUID, 16),
}
STRING_NAMES = {"ansistring", "utf8string", "rawbytestring", "string"}
UNICODE_STRING_NAMES = {"unicodestring", "widestring"}
DATE_NAMES = {"tdatetime", "tdate", "ttime"}


def builtin_type(name, pointer_size):
    """A type of the compiler or of the unit System, for programs whose runtime library has no debug
    information (which is the normal case)."""
    lower = name.lower()
    if lower in INTEGER_TYPES:
        size, signed = INTEGER_TYPES[lower]
        return Type(INTEGER, name, size, signed=signed)
    if lower in POINTER_SIZED_TYPES:
        return Type(INTEGER, name, pointer_size, signed=POINTER_SIZED_TYPES[lower])
    if lower in SIMPLE_TYPES:
        kind, size = SIMPLE_TYPES[lower]
        return Type(kind, name, size)
    if lower in STRING_NAMES:
        return Type(ANSI_STRING, name, pointer_size)
    if lower in UNICODE_STRING_NAMES:
        return Type(UNICODE_STRING, name, pointer_size)
    if lower in ("variant", "olevariant"):
        return Type(VARIANT, name, 24 if pointer_size == 8 else 16)
    if lower == "pointer":
        return Type(POINTER, name, pointer_size)
    if lower.startswith("p") and len(lower) > 2:
        target = builtin_type(name[1:], pointer_size)
        if target is not None:
            return Type(POINTER, name, pointer_size, element=target)
    return None


# DWARF 2 and the symbol table have names in upper case.
KNOWN_NAMES = {
    name.upper(): name
    for name in (
        "AnsiString UnicodeString WideString ShortString UTF8String RawByteString String LongInt SmallInt ShortInt "
        "LongWord Cardinal Integer Int64 QWord Byte Word NativeInt NativeUInt PtrInt PtrUInt SizeInt SizeUInt Boolean "
        "ByteBool WordBool LongBool Single Double Extended Currency TDateTime TDate TTime AnsiChar WideChar Char PChar "
        "PAnsiChar PWideChar Pointer Variant OleVariant TObject TClass TComponent TPersistent TStringList TStrings "
        "TList TStream TMemoryStream TGUID TBytes TVarRec Exception"
    ).split()
}


def demangle(symbol):
    """Linker symbol of a procedure -> (unit, class or None, [outer procedures], procedure), or None.

    UNIT_$$_PROCEDURE$PARAMETERS$$RESULT
    UNIT$_$OUTER$PARAMETERS_$$_INNER
    UNIT$_$CLASS_$__$$_METHOD$PARAMETERS$$RESULT
    """
    if symbol.startswith("P$"):  # a symbol of the program itself
        symbol = symbol[2:]
    class_name, outer = None, []
    if "_$__$$_" in symbol:
        head, _, procedure = symbol.partition("_$__$$_")
        unit, _, class_name = head.partition("$_$")
        class_name = class_name.split("_$_")[-1]
    elif "_$$_" in symbol:
        head, _, procedure = symbol.rpartition("_$$_")
        unit, *outer = head.split("$_$")
        outer = [name.split("$")[0] for name in outer]
    else:
        return None
    if not procedure.startswith("$"):
        procedure = procedure.split("$")[0]
    if not procedure or not re.match(r"^[A-Z_0-9.&]+$", unit, re.I):
        return None
    return unit, clean_generic(class_name) if class_name else None, outer, procedure


def clean_generic(name):
    """TFPGLIST$1$CRC713F463B_CRC4B04FC19 -> TFPGLIST<>"""
    pattern = r"\$\d+\$crc[0-9A-F]{8}(_crc[0-9A-F]{8})?(\$_\$\w+)?"
    return re.sub(pattern, "<>", name, flags=re.I) if name else name


def quote(text):
    """The Pascal literal of a string: 'It''s'#13#10"""
    if not text:
        return "''"
    parts = []
    for match in re.finditer(r"[\x00-\x1f\x7f]|[^\x00-\x1f\x7f]+", text):
        part = match.group()
        control = len(part) == 1 and (ord(part) < 32 or ord(part) == 127)
        parts.append("#%d" % ord(part) if control else "'%s'" % part.replace("'", "''"))
    return "".join(parts)


def format_float(value, size=8):
    if value != value:
        return "Nan"
    if value in (float("inf"), float("-inf")):
        return "+Inf" if value > 0 else "-Inf"
    if size == 4:
        text = "%.7g" % value
        try:
            if struct.unpack("<f", struct.pack("<f", float(text)))[0] != value:
                text = "%.9g" % value
        except OverflowError:
            text = repr(value)
    else:
        text = repr(value)
    return text[:-2] if text.endswith(".0") else text


def format_datetime(value, type_name="tdatetime"):
    number = format_float(value)
    if not -693594 <= value < 2958466:  # years 1 to 9999; also false for Nan
        return number
    days = int(value)
    # The fraction counts forward also in dates before 1899-12-30, the day zero.
    milliseconds = int(round(abs(value - days) * 86400000))
    try:
        moment = datetime.datetime(1899, 12, 30) + datetime.timedelta(days=days, milliseconds=milliseconds)
    except OverflowError:
        return number
    date = "%04d-%02d-%02d" % (moment.year, moment.month, moment.day)
    time = moment.strftime("%H:%M:%S")
    if milliseconds % 1000:
        time += ".%03d" % (milliseconds % 1000)
    if type_name == "tdate":
        text = date
    elif type_name == "ttime" or (days == 0 and milliseconds):
        text = time
    elif milliseconds == 0:
        text = date
    else:
        text = date + " " + time
    return "%s (%s)" % (text, number)


def decode_extended(data):
    """The value of an x87 80 bit float."""
    mantissa = int.from_bytes(data[:8], "little")
    sign_and_exponent = int.from_bytes(data[8:10], "little")
    sign = -1.0 if sign_and_exponent & 0x8000 else 1.0
    exponent = sign_and_exponent & 0x7FFF
    if exponent == 0 and mantissa == 0:
        return 0.0 * sign
    if exponent == 0x7FFF:
        return float("nan") if mantissa & 0x3FFFFFFFFFFFFFFF else sign * float("inf")
    try:
        return sign * mantissa * 2.0 ** (exponent - 16383 - 63)
    except OverflowError:
        return sign * float("inf")


CODE_PAGES = {
    0: "utf-8",  # CP_ACP: the encoding of the system
    1200: "utf-16-le",
    1201: "utf-16-be",
    20127: "ascii",
    28591: "latin-1",
    28592: "iso8859-2",
    28605: "iso8859-15",
    65001: "utf-8",
    65535: "utf-8",  # CP_NONE
}


def decode_text(data, code_page):
    for encoding in (CODE_PAGES.get(code_page, "cp%d" % code_page), "cp1252"):
        try:
            return data.decode(encoding)
        except (UnicodeDecodeError, LookupError):
            pass
    return data.decode("latin-1")
