"""Free Pascal support for LLDB and CodeLLDB: command script import pascal_lldb.py

LLDB has no types for the sets, subranges, interfaces and 80 bit floats of
Pascal, hides Self and loses the lower bound of arrays. What is missing is
recovered from `image lookup` and from the source files. The command
`pas EXPRESSION` evaluates an expression; with "expressions": "python" also the
watches, hovers and conditions of CodeLLDB are Pascal. Functions of the program
cannot be called.
"""

import itertools
import json
import math
import os
import re
import struct
import sys

import lldb

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from pascal_evaluator import Evaluator  # noqa: E402
from pascal_reader import Reader  # noqa: E402
from pascal_sources import SOURCES  # noqa: E402
from pascal_types import (  # noqa: E402
    ANSI_STRING,
    ARRAY,
    BOOLEAN,
    CHAR,
    CLASS,
    CLASS_REFERENCE,
    CURRENCY,
    DATE_NAMES,
    DATETIME,
    DYNAMIC_ARRAY,
    ENUM,
    FLOAT,
    GUID,
    INTEGER,
    INTERFACE,
    KNOWN_NAMES,
    METHOD,
    OPEN_ARRAY,
    POINTER,
    PROCEDURE,
    RECORD,
    SET,
    SHORT_STRING,
    SIMPLE_TYPES,
    STRING_NAMES,
    UNICODE_STRING,
    UNICODE_STRING_NAMES,
    UNKNOWN,
    VARIANT,
    VOID,
    Field,
    LazyType,
    PascalError,
    Type,
    Value,
    builtin_type,
    clean_generic,
    demangle,
    text_value,
)

CHAR_NAMES = {name for name, (kind, _) in SIMPLE_TYPES.items() if kind == CHAR} | {"utf8char"}
BOOLEAN_NAMES = {name for name, (kind, _) in SIMPLE_TYPES.items() if kind == BOOLEAN}
FLOAT_TYPES = (lldb.eBasicTypeFloat, lldb.eBasicTypeDouble, lldb.eBasicTypeLongDouble)
STRUCTURES = (lldb.eTypeClassStruct, lldb.eTypeClassClass, lldb.eTypeClassUnion)

# With DWARF 3 LLDB takes the length of the expression that computes a bound for the bound itself, which makes
# the arrays of these kinds recognizable.
DYNAMIC_ARRAY_LENGTH, ANSI_STRING_LENGTH, SHORT_STRING_LENGTH = 16, 14, 3

LOCATION = re.compile(
    r'Variable: id = \{\w+\}, name = "(?P<name>[^"]+)", type = "[^"]+", .*?location = (?P<location>.*?), decl'
)
LOCATION_IN_FRAME = re.compile(r"DW_OP_fbreg ([-+]?\d+)|DW_OP_breg6 RBP([-+]\d+)|DW_OP_breg29 W29([-+]\d+)")
MAX_ITEMS = 1000  # of an array or a list


class LldbBackend:
    has_extended = True

    def __init__(self):
        self.reader = Reader(self)
        self.frame = self.target = self.process = None
        self.raised = {}  # {thread id: instance of the exception raised last}
        self.reset()

    def reset(self):
        self.types = {}
        self.class_types = {}
        self.enumerators = None

    def select(self, frame):
        """All the other methods work on this frame."""
        self.frame = frame
        self.process = frame.GetThread().GetProcess()
        target = self.process.GetTarget()
        if self.target != target:
            self.target = target
            self.reset()

    @property
    def pointer_size(self):
        return self.target.GetAddressByteSize() if self.target else 8

    def read(self, address, size):
        if size == 0:
            return b""
        error = lldb.SBError()
        data = self.process.ReadMemory(address, size, error) if 0 < address < 1 << 64 else None
        if data is None or error.Fail():
            raise PascalError("cannot read memory at $%X" % address)
        return data

    def write(self, address, data):
        error = lldb.SBError()
        self.process.WriteMemory(address, data, error)
        if error.Fail():
            raise PascalError("cannot write memory at $%X" % address)

    def write_extended(self, address, value):
        mantissa, exponent = math.frexp(abs(value))
        sign = 0x8000 if value < 0 else 0
        self.write(address, struct.pack("<QH", int(mantissa * (1 << 64)), exponent + 16382 | sign if value else 0))

    # Types

    def convert(self, native):
        """The Type of an lldb.SBType."""
        type_ = self.convert_base(native)
        type_.native = native
        return type_

    def convert_base(self, native):
        names, base = [], native
        while base.IsTypedefType():
            names.append(base.GetName())
            base = base.GetTypedefedType()
        name = self.source_case(names[0] if names else base.GetName())
        # The C name of a type without a typedef may mean another thing: ShortInt is "char".
        lower_names = {alias.lower() for alias in names or [base.GetName() or ""]}
        size, type_class = base.GetByteSize(), base.GetTypeClass()
        basic = base.GetCanonicalType().GetBasicType()
        if lower_names & BOOLEAN_NAMES or basic == lldb.eBasicTypeBool:
            return Type(BOOLEAN, name, size)
        if type_class == lldb.eTypeClassEnumeration:
            return Type(ENUM, name, size, enumerators=lambda: self.enumerators_of(base))
        if type_class == lldb.eTypeClassArray:
            return self.convert_array(base, name, lower_names, size)
        if type_class in (lldb.eTypeClassPointer, lldb.eTypeClassReference):
            return self.convert_pointer(base, name, lower_names)
        if type_class in STRUCTURES:
            return self.convert_structure(base, name, lower_names, size)
        if type_class == lldb.eTypeClassFunction:
            return Type(PROCEDURE, name, self.pointer_size)
        if size == 0:
            return self.declared_type(name) or Type(UNKNOWN, name, 0)
        if lower_names & CHAR_NAMES:
            return Type(CHAR, name, size)
        if "currency" in lower_names:
            return Type(CURRENCY, name, size)
        if lower_names & DATE_NAMES:
            return Type(DATETIME, name, size)
        if basic in FLOAT_TYPES:
            return Type(FLOAT, name, size)
        known = [builtin_type(alias, self.pointer_size) for alias in lower_names]
        signed = [type_.signed for type_ in known if type_ is not None and type_.kind == INTEGER]
        is_unsigned = (base.GetCanonicalType().GetName() or "").startswith("unsigned")
        return Type(INTEGER, name, size, signed=signed[0] if signed else not is_unsigned)

    def enumerators_of(self, base):
        members = base.GetEnumMembers()
        members = [members.GetTypeEnumMemberAtIndex(index) for index in range(members.GetSize())]
        return [(self.source_case(member.GetName()), member.GetValueAsSigned()) for member in members]

    def convert_structure(self, base, name, lower_names, size):
        fields = lambda: self.fields_of(base)
        if "variant" in lower_names:
            return Type(VARIANT, name, size)
        if "tguid" in lower_names:
            return Type(GUID, name, 16, fields=lambda: self.fields_of(base)[:4])
        if "shortstring" in lower_names:
            return Type(SHORT_STRING, name, size)
        if [(field.GetName() or "").lower() for field in base.get_fields_array()] == ["proc", "self"]:
            return Type(METHOD, name, 2 * self.pointer_size, fields=fields)
        return Type(RECORD, name, size, fields=fields, base=lambda: self.base_of(base))

    def convert_array(self, base, name, lower_names, size):
        element = base.GetArrayElementType()
        item = self.convert(element)
        native_name = name or ""
        name = None if "[" in native_name else name
        count = size // element.GetByteSize() if element.GetByteSize() else 0
        if item.kind == CHAR:
            if lower_names & UNICODE_STRING_NAMES:
                return Type(UNICODE_STRING, name, self.pointer_size)
            if "shortstring" in lower_names or count == SHORT_STRING_LENGTH and name is None:
                return Type(SHORT_STRING, name, 256)
            if count == ANSI_STRING_LENGTH and name is not None:
                return Type(ANSI_STRING, name, self.pointer_size)
        if (base.GetName() or "").endswith("[]"):
            return Type(OPEN_ARRAY, name, 0, element=item)
        if count == DYNAMIC_ARRAY_LENGTH and item.kind != CHAR:
            return Type(DYNAMIC_ARRAY, name, self.pointer_size, element=item)
        if item.kind in (ANSI_STRING, UNICODE_STRING, DYNAMIC_ARRAY):
            size = count * item.size
        type_ = Type(ARRAY, name, size, element=item, low=0, high=count - 1, low_known=False)
        if name:
            self.set_bounds(type_, r"^\s*(?:type\s+)?%s\s*=\s*" % re.escape(name))
        return type_

    def convert_pointer(self, base, name, lower_names):
        target, size = base.GetPointeeType(), self.pointer_size
        target_base = target.GetCanonicalType()
        target_name, target_class = target_base.GetName() or "", target_base.GetTypeClass()
        name = name or ""
        if "__vtbl_ptr_type" in target_name:
            return Type(CLASS_REFERENCE, "TClass" if "*" in name else name, size)
        if target_class in STRUCTURES and is_class(target_base):
            return self.class_of_structure(target_base, name.replace(" *", ""))
        if lower_names & (STRING_NAMES | {"tlatin1string"}):
            return Type(ANSI_STRING, name, size)
        if lower_names & UNICODE_STRING_NAMES:
            return Type(UNICODE_STRING, name, size)
        if target_class == lldb.eTypeClassArray and target_name.endswith("[]"):
            array = target if target.IsArrayType() else target_base
            element = lambda: self.convert(array.GetArrayElementType())
            return Type(DYNAMIC_ARRAY, None if "*" in name else name, size, element=element)
        if target_class == lldb.eTypeClassFunction:
            return Type(PROCEDURE, name, size)
        if target_base.GetBasicType() == lldb.eBasicTypeVoid:
            return Type(POINTER, name, size)
        return Type(POINTER, name, size, element=lambda: self.convert(target))

    def class_of_structure(self, structure, name=None):
        return Type(
            CLASS,
            name or self.source_case(structure.GetName()),
            self.pointer_size,
            fields=lambda: self.fields_of(structure),
            base=lambda: self.base_of(structure),
        )

    def fields_of(self, structure):
        fields, offsets = [], set()
        for field in structure.get_fields_array():
            name = field.GetName()
            if not name or name.lower() == "_vptr$tobject":
                continue
            offset = field.GetOffsetInBytes()
            type_ = LazyType(lambda name=name, native=field.GetType(): self.convert_field(name, native))
            fields.append(Field(self.source_case(name), offset, type_, offset in offsets))
            offsets.add(offset)
        return fields

    def convert_field(self, name, native):
        type_ = self.convert(native)
        if type_.kind == ARRAY and not type_.name:
            self.set_bounds(type_, declaration_pattern(name))
        return type_

    def base_of(self, structure):
        if not structure.GetNumberOfDirectBaseClasses():
            return None
        return self.class_of_structure(structure.GetDirectBaseClassAtIndex(0).GetType().GetCanonicalType())

    # What LLDB does not know, from the declarations in the source

    def set_bounds(self, type_, pattern, place=None):
        """Sets the bounds of an array. Without the (path, line) of the declaration all those that match must
        agree, otherwise the lower bound stays unknown."""
        pattern = re.compile(pattern + r"(?:packed\s+)?(array\s*\[.*)", re.I)
        if place is not None:
            lines = [SOURCES.line(*place)]
        else:
            lines = (line for path in self.source_files() for line in SOURCES.lines(path))
        matches = (pattern.search(line) for line in lines)
        declarations = {re.sub(r"\s+", "", match.group(1).split(";")[0]) for match in matches if match}
        dimensions = {repr(parsed): parsed for parsed in map(self.parse_dimensions, declarations)}
        if len(dimensions) != 1:
            return
        for low, high, names in next(iter(dimensions.values())):
            if type_ is None or type_.kind != ARRAY:
                return
            if high is not None and high - low != type_.high - type_.low:
                return
            type_.low, type_.high, type_.low_known = low, low + type_.high - type_.low, True
            type_.index_names = names
            type_ = type_.element

    def parse_dimensions(self, text):
        """[(low, high or None, names of the indexes or None)] of "array[1..3,TColor]of..." """
        dimensions = []
        match = re.match(r"(?:packed)?array\[([^\]]*)\](?:of)?", text, re.I)
        while match:
            for dimension in match.group(1).split(","):
                bounds = self.parse_range(dimension)
                if bounds is None:
                    return dimensions
                dimensions.append(bounds)
            text = text[match.end() :]
            match = re.match(r"(?:packed)?array\[([^\]]*)\](?:of)?", text, re.I)
        return dimensions

    def parse_range(self, text):
        low, separator, high = text.partition("..")
        if separator:
            low, high = self.parse_bound(low), self.parse_bound(high)
            return None if low is None or high is None else (low, high, None)
        type_ = builtin_type(text, self.pointer_size) or self.find_type(text)
        if type_ is None:
            return None
        if type_.kind == ENUM and type_.enumerators:
            names = {ordinal: name for name, ordinal in type_.enumerators}
            return min(names), None, names
        if type_.kind == INTEGER and type_.high is not None:
            return type_.low, type_.high, None
        if type_.kind in (CHAR, BOOLEAN) or type_.kind == INTEGER and not type_.signed:
            return 0, None, None
        return None

    def parse_bound(self, text):
        try:
            value = Evaluator(self.reader).evaluate(text)
            return Evaluator(self.reader).ordinal(value)
        except PascalError:
            return None

    def declared_type(self, name):
        """A type that LLDB cannot represent, from its declaration."""
        if name.lower() == "extended":
            triple = self.target.GetTriple() or ""
            wide = triple.startswith(("x86", "i")) and "windows" not in triple
            return Type(FLOAT, name, 10 if wide else 8)
        pattern = re.compile(
            r"\s*(?:type\s+)?%s\s*=\s*(?:packed\s+)?([^;/{]+)" % re.escape(re.sub(r"^\W+", "", name)), re.I
        )
        for path in self.source_files():
            for line in SOURCES.lines(path):
                match = pattern.match(line)
                type_ = self.parse_declaration(name, match.group(1).strip()) if match else None
                if type_ is not None:
                    return type_
        return Type(INTERFACE, name, self.pointer_size) if re.match(r"I[A-Z]", name) else None

    def parse_declaration(self, name, text):
        if re.match(r"interface\b", text, re.I):
            return Type(INTERFACE, name, self.pointer_size)
        set_of = re.match(r"set\s+of\s+(.+)$", text, re.I)
        if set_of:
            element = self.find_type(set_of.group(1)) or builtin_type(set_of.group(1), self.pointer_size)
            high = 255
            if element is not None and element.kind == ENUM and element.enumerators:
                high = max(ordinal for _, ordinal in element.enumerators)
            elif ".." in set_of.group(1):
                bounds = self.parse_range(set_of.group(1))
                high = bounds[1] if bounds else high
                element = element or builtin_type("Byte", self.pointer_size)
            return Type(SET, name, 4 if high < 32 else 32, element=element)
        if ".." in text:
            bounds = self.parse_range(re.sub(r"\s+", "", text))
            if bounds is not None:
                low, high, _ = bounds
                return Type(INTEGER, name, range_size(low, high), signed=low < 0, low=low, high=high)
        return None

    def source_files(self):
        """The file of the frame, then those of the program."""
        paths = [self.frame.GetLineEntry().GetFileSpec().fullpath]
        for module in self.target.module_iter():
            if module.GetFileSpec().GetFilename() == self.target.GetExecutable().GetFilename():
                paths += [unit.GetFileSpec().fullpath for unit in module.compile_unit_iter()]
        return [path for path in dict.fromkeys(paths) if path and os.path.exists(path)]

    # Names

    def source_case(self, name):
        """DWARF 2 has the names in upper case: recover the spelling used in the source."""
        if not name or name != name.upper() or len(name) < 2 or not name.isidentifier():
            return name
        if name in KNOWN_NAMES:
            return KNOWN_NAMES[name]
        source = SOURCES.load(self.frame.GetLineEntry().GetFileSpec().fullpath or "")
        return source.names.get(name.lower(), name) if source else name

    def set_element_name(self, _type, ordinal):
        return str(ordinal)

    def fallback_text(self, _value):
        return "?"

    def procedure_name(self, address):
        symbol = self.target.ResolveLoadAddress(address).GetSymbol().GetName()
        parts = demangle(symbol or "")
        if parts is None:
            return symbol or "$%X" % address
        _, class_name, _, procedure = parts
        procedure = self.source_case(procedure)
        return "%s.%s" % (self.source_case(class_name), procedure) if class_name else procedure

    def is_unit(self, name):
        stems = (os.path.splitext(os.path.basename(path))[0].lower() for path in self.source_files())
        return name.lower() in stems

    def unit_source(self, type_):
        name = clean_generic(type_.name or "").replace("<>", "")
        return next((path for path in self.source_files() if SOURCES.find_class(path, name)), None)

    def find_type(self, name):
        key = name.lower()
        if key not in self.types:
            self.types[key] = None  # for a declaration that refers to itself
            native = self.find_native_type(name)
            type_ = self.convert(native) if native is not None else self.declared_type(name)
            if type_ is not None and type_.kind == CLASS:
                type_.name = self.source_case(name)
            self.types[key] = type_
        return self.types[key]

    def find_native_type(self, name):
        for candidate in dict.fromkeys((name, name.upper())):
            types = self.target.FindTypes(candidate)
            types = [types.GetTypeAtIndex(index) for index in range(types.GetSize())]
            if types:
                native = next((type_ for type_ in types if type_.IsTypedefType()), types[0])
                structure = native.GetCanonicalType()
                if structure.GetTypeClass() in STRUCTURES and is_class(structure):
                    return structure.GetPointerType()
                return native
        return None

    def class_type(self, name, vmt):
        key = (name.lower(), vmt)
        if key not in self.class_types:
            if vmt and "<" in name:  # see GdbBackend.class_type
                symbol = self.target.ResolveLoadAddress(vmt).GetSymbol().GetName() or ""
                stem, mangled = name.split("<")[0], symbol.partition("_$$_")[2]
                name = stem + mangled[len(stem) :].replace("CRC", "crc")
            type_ = self.find_type(name)
            self.class_types[key] = type_ if type_ is not None and type_.kind == CLASS else None
        return self.class_types[key]

    # Calls

    def find_methods(self, _class_name, _name):
        return []

    def find_procedures(self, _name, unit=None):
        return []

    def procedure_at(self, _address):
        raise PascalError("function calls are not available with LLDB")

    def choose_overload(self, _candidates, _arguments):
        raise PascalError("function calls are not available with LLDB")

    def call(self, _procedure, _instance, _arguments):
        raise PascalError("function calls are not available with LLDB")

    def assign_string(self, _target, _text):
        raise PascalError("strings cannot be changed with LLDB")

    # Variables

    def native_variables(self):
        """The variables of the frame, those that LLDB hides included."""
        options = lldb.SBVariablesOptions()
        options.SetIncludeArguments(True)
        options.SetIncludeLocals(True)
        options.SetInScopeOnly(True)
        options.SetIncludeRuntimeSupportValues(True)
        options.SetIncludeRecognizedArguments(False)  # they come from VariableProvider
        return [variable for variable in self.frame.GetVariables(options) if variable.GetName()]

    def variables(self):
        """[(name, lldb.SBValue, {name in lower case: lldb.SBValue})] without those of the compiler."""
        natives = self.native_variables()
        by_name = {native.GetName().lower(): native for native in natives}
        function = (self.frame.GetFunctionName() or "").lower() if "result" in by_name else None
        variables = []
        for native in natives:
            lower = native.GetName().lower()
            is_bound = lower.startswith("high") and lower[4:] in by_name
            if lower.startswith("$") or lower == "parentfp" or lower == function or is_bound:
                continue
            special = {"self": "Self", "this": "Self", "result": "Result"}
            variables.append((special.get(lower) or self.source_case(native.GetName()), native, by_name))
        return variables

    def variable_addresses(self):
        """{name in lower case: address} of the variables whose type LLDB does not know."""
        output = lldb.SBCommandReturnObject()
        address = self.frame.GetPCAddress().GetLoadAddress(self.target)
        interpreter = self.target.GetDebugger().GetCommandInterpreter()
        interpreter.HandleCommand("image lookup -v -a 0x%x" % address, output)
        addresses, frame_pointer = {}, self.frame.GetFP()
        for match in LOCATION.finditer(output.GetOutput() or ""):
            in_frame = LOCATION_IN_FRAME.search(match.group("location"))
            if in_frame:
                offset = next(int(group) for group in in_frame.groups() if group)
                address = frame_pointer + offset
                if "deref" in match.group("location"):  # a parameter passed by reference
                    address = self.reader.pointer(address)
                addresses[match.group("name").lower()] = address
        return addresses

    def variable_value(self, native, siblings=None):
        """The Value of an lldb.SBValue."""
        name, type_ = native.GetName() or "", self.convert(native.GetType())
        address = native.GetLoadAddress()
        if address == lldb.LLDB_INVALID_ADDRESS:
            if native.GetError().Fail():
                address = self.variable_addresses().get(name.lower()) if type_.size else None
                if address is None:
                    return Value(type_, text="<%s>" % native.GetError().GetCString())
                return Value(type_, address)
            data = native.GetData().ReadRawData(lldb.SBError(), 0, max(native.GetByteSize(), 1))
            return Value(type_, register=bytes(data or b""))
        if type_.kind == ARRAY and not type_.name:
            declaration = native.GetDeclaration()
            path, line = declaration.GetFileSpec().fullpath, declaration.GetLine()
            place = (path, line) if path and line and os.path.exists(path) else None
            self.set_bounds(type_, declaration_pattern(name), place)
        if type_.kind == OPEN_ARRAY and siblings:
            high = siblings.get("$high" + name.lower()) or siblings.get("high" + name.lower())
            if high is not None:
                return Value(type_, address, length=high.GetValueAsSigned() + 1)
        return Value(type_, address)

    def outer_frame(self):
        """The frame of the procedure that contains a nested one, or None."""
        names = ("$parentfp", "parentfp")
        link = next((native for native in self.native_variables() if native.GetName().lower() in names), None)
        if link is None:
            return None
        pointer, thread, index = link.GetValueAsUnsigned(), self.frame.GetThread(), self.frame.GetFrameID()
        for outer in range(index + 1, min(thread.GetNumFrames(), index + 200)):
            if thread.GetFrameAtIndex(outer).GetFP() == pointer:
                return thread.GetFrameAtIndex(outer)
        return None

    def exception_variable(self):
        """(name, Value) of the E of `on E: EFoo do`, see GdbBackend.exception_variable."""
        instance = self.raised.get(self.frame.GetThread().GetThreadID(), 0)
        if not self.reader.object_vmt(instance):
            return None
        entry = self.frame.GetLineEntry()
        first_line = self.frame.GetFunction().GetStartAddress().GetLineEntry().GetLine()
        for name, class_name in SOURCES.exception_clauses(entry.GetFileSpec().fullpath, entry.GetLine(), first_line):
            if self.reader.is_instance(instance, class_name):
                value = self.reader.object_value(instance)
                return (name, value) if value is not None else None
        return None

    def lookup_local(self, name):
        inner = self.frame
        try:
            while self.frame is not None:
                for variable, native, siblings in self.variables():
                    if variable.lower() == name:
                        return self.variable_value(native, siblings)
                if name == (self.frame.GetFunctionName() or "").lower():
                    for native in self.native_variables():
                        if native.GetName().lower() == name:  # the function name, as its result
                            return self.variable_value(native)
                self.frame = self.outer_frame()
            return None
        finally:
            self.frame = inner

    def lookup(self, name, unit=None):
        lower = name.lower()
        if unit is None:
            if self.raised:
                exception = self.exception_variable()
                if exception and exception[0].lower() == lower:
                    return exception[1]
            value = self.lookup_local(lower)
            if value is not None:
                return value
        for candidate in dict.fromkeys((name, name.upper())):
            native = self.target.FindFirstGlobalVariable(candidate)
            if native.IsValid():
                return self.variable_value(native)
        return self.enumerator(lower)

    def lookup_static(self, type_, name):
        for owner in type_.ancestry():
            for prefix in ("$", ""):
                variable = "%s_static_%s_%s" % (prefix, (owner.name or "").lower(), name.upper())
                native = self.target.FindFirstGlobalVariable(variable)
                if native.IsValid():
                    return self.variable_value(native)
        return None

    def enumerator(self, name):
        """LLDB cannot look enumerators up by name: collect those of the program."""
        if self.enumerators is None:
            self.enumerators = {}
            for module in self.target.module_iter():
                if module.GetFileSpec().GetFilename() == self.target.GetExecutable().GetFilename():
                    types = module.GetTypes(lldb.eTypeClassEnumeration)
                    for index in range(types.GetSize()):
                        native = types.GetTypeAtIndex(index)
                        for text, ordinal in self.enumerators_of(native):
                            self.enumerators.setdefault(text.lower(), (native, ordinal))
        if name not in self.enumerators:
            return None
        native, ordinal = self.enumerators[name]
        return Value(self.convert(native), literal=ordinal)


def is_class(structure):
    """Whether a structure descends from TObject."""
    for _ in range(64):
        if (structure.GetName() or "").lower() == "tobject":
            return True
        if not structure.GetNumberOfDirectBaseClasses():
            return False
        structure = structure.GetDirectBaseClassAtIndex(0).GetType().GetCanonicalType()
    return False


def declaration_pattern(name):
    """Of the variable or field A, also in `A, B: array[1..3] of Byte`."""
    return r"\b%s\b\s*(?:,[\w\s,]*)?:\s*" % re.escape(name)


def range_size(low, high):
    for size in (1, 2, 4):
        bits = size * 8
        if (0 <= low and high < 1 << bits) or (-(1 << (bits - 1)) <= low and high < 1 << (bits - 1)):
            return size
    return 8


BACKEND = LldbBackend()


def evaluate(expression, frame, allow_assignment=False):
    BACKEND.select(frame)
    return Evaluator(BACKEND.reader, allow_assignment=allow_assignment).evaluate(expression)


# LLDB values made from a Value


def text_result(target, name, text):
    """An array of characters, which `summary` shows as it is."""
    data = lldb.SBData.CreateDataFromCString(target.GetByteOrder(), target.GetAddressByteSize(), text or " ")
    characters = target.GetBasicType(lldb.eBasicTypeChar).GetArrayType(data.GetByteSize())
    return target.CreateValueFromData(name, data, characters)


def is_text_result(native):
    return native.IsArrayType() and native.GetArrayElementType().GetName() == "char"


def native_result(target, name, value):
    """The Value with its own type, or as a text when LLDB cannot have it."""
    if value.kind == INTERFACE:
        value = BACKEND.reader.object_of_interface(value) or value
    native = value.type.native
    if native is None and value.type.name:
        native = BACKEND.find_native_type(value.type.name)
    # The length of an open array is in another variable of its procedure.
    if native is not None and native.GetByteSize() and value.kind != OPEN_ARRAY:
        if value.address:
            return target.CreateValueFromAddress(name, lldb.SBAddress(value.address, target), native)
        if value.kind == CLASS:
            data = lldb.SBData.CreateDataFromUInt64Array(
                target.GetByteOrder(), target.GetAddressByteSize(), [BACKEND.reader.pointer_of(value)]
            )
            return target.CreateValueFromData(name, data, native)
    return text_result(target, name, BACKEND.reader.show(value, 1000))


# Formatters for the variables view of any client


def selected_frame(debugger=None):
    return (debugger or lldb.debugger).GetSelectedTarget().GetProcess().GetSelectedThread().GetSelectedFrame()


def kind_of(native):
    try:
        if BACKEND.target is None:
            BACKEND.select(selected_frame())
        return BACKEND.convert(native).kind
    except Exception:  # not a type of the program, or there is no process yet
        return None


SUMMARY_KINDS = {
    ANSI_STRING,
    ARRAY,
    BOOLEAN,
    CHAR,
    CLASS,
    CLASS_REFERENCE,
    CURRENCY,
    DATETIME,
    DYNAMIC_ARRAY,
    GUID,
    INTEGER,
    INTERFACE,
    OPEN_ARRAY,
    RECORD,
    SHORT_STRING,
    UNICODE_STRING,
    VARIANT,
}
CHILDREN_KINDS = {
    ANSI_STRING,
    ARRAY,
    CLASS,
    DYNAMIC_ARRAY,
    GUID,
    INTERFACE,
    OPEN_ARRAY,
    SHORT_STRING,
    UNICODE_STRING,
    VARIANT,
}
KINDS_WITH_PARTS = CHILDREN_KINDS - {ANSI_STRING, GUID, SHORT_STRING, UNICODE_STRING}


def recognize_summary(native, _internal):
    return is_text_result(native) or kind_of(native) in SUMMARY_KINDS


def recognize_children(native, _internal):
    return kind_of(native) in CHILDREN_KINDS


def value_of(native):
    frame = native.GetFrame()
    siblings = None
    if frame.IsValid():
        BACKEND.select(frame)
    native = native.GetNonSyntheticValue()
    if frame.IsValid() and (native.GetType().GetName() or "").endswith("[]"):
        siblings = {variable.GetName().lower(): variable for variable in BACKEND.native_variables()}
    return BACKEND.variable_value(native, siblings)


def summary(native, _internal):
    try:
        raw = native.GetNonSyntheticValue()
        if is_text_result(raw.GetType()) and raw.GetLoadAddress() == lldb.LLDB_INVALID_ADDRESS:
            data = raw.GetData().ReadRawData(lldb.SBError(), 0, raw.GetByteSize()) if raw.GetByteSize() else b""
            return bytes(data or b"").rstrip(b"\0").decode("utf-8", "replace")
        return BACKEND.reader.show(value_of(native), 1000)
    except Exception as error:  # LLDB prints a traceback for each variable otherwise
        return "<%s>" % error


def ungrouped(children):
    """LLDB has no children for the groups of children, which have no type: their contents go in their place."""

    def contents(children):
        for child in children:
            if child[1].kind == VOID and child[1].children is not None:
                yield from contents(BACKEND.reader.children(child[1]))
            else:
                yield child

    items = [child for child in children if child[0].startswith("[")]
    shown = list(itertools.islice(contents(items), MAX_ITEMS + 1))
    if len(shown) > MAX_ITEMS:
        shown[MAX_ITEMS] = ("...", text_value("there are more items"), None)
    return shown + list(contents(child for child in children if not child[0].startswith("[")))


class ChildrenProvider:
    """The synthetic children of a value, with the method names that LLDB expects."""

    def __init__(self, native, _internal):
        self.native = native
        self.children = []

    def update(self):
        self.children = []
        if is_text_result(self.native.GetType()):
            return False
        try:
            value = value_of(self.native)
            if value.kind in KINDS_WITH_PARTS:
                self.children = ungrouped(BACKEND.reader.children(value))
        except Exception as error:
            self.children = [("error", Value(Type(UNKNOWN, None, 0), text="<%s>" % error), None)]
        return False

    def num_children(self, *_):
        return len(self.children)

    def has_children(self):
        return bool(self.children)

    def get_child_index(self, name):
        return next((index for index, child in enumerate(self.children) if str(child[0]) == name), -1)

    def get_child_at_index(self, index):
        if not 0 <= index < len(self.children):
            return None
        name, value, _ = self.children[index]
        try:
            return native_result(self.native.GetTarget(), str(name), value)
        except PascalError as error:
            return text_result(self.native.GetTarget(), str(name), "<%s>" % error)


class VariableProvider:
    """Adds the variables that LLDB hides or does not understand to the variables of a frame.

    It is a "frame recognizer", whose purpose is to add the arguments of functions without debug information.
    """

    def should_hide(self, _frame):
        return False

    def get_recognized_arguments(self, frame):
        try:
            if frame.GetLineEntry().IsValid():
                BACKEND.select(frame)
                return self.missing_variables(BACKEND.target)
        except Exception as error:
            print("Pascal variables: %s" % error)
        return []

    @staticmethod
    def missing_variables(target):
        found = []
        exception = BACKEND.exception_variable() if BACKEND.raised else None
        if exception is not None:
            found.append(native_result(target, exception[0], exception[1]))
        variables = BACKEND.variables()
        for name, native, siblings in variables:
            if name == "Self" or native.GetError().Fail():
                found.append(native_result(target, name, BACKEND.variable_value(native, siblings)))
        BACKEND.frame = BACKEND.outer_frame()
        names = {name.lower() for name, _, _ in variables}
        while BACKEND.frame is not None:
            for name, native, siblings in BACKEND.variables():
                if name.lower() not in names and name != "Result":
                    names.add(name.lower())
                    found.append(native_result(target, name, BACKEND.variable_value(native, siblings)))
            BACKEND.frame = BACKEND.outer_frame()
        return found


# Expressions of CodeLLDB


class PascalCode:
    def __init__(self, text):
        self.text = text


def install_expressions():
    """With "expressions": "python" CodeLLDB compiles the text of the user as Python in its module `interface`."""
    try:
        from codelldb import interface
    except ImportError:  # the console of LLDB
        return
    stock_evaluate = interface.evaluate_in_context

    def compile_expression(text, _filename, _mode, **_options):
        text = text.decode("utf-8") if isinstance(text, bytes) else text
        # CodeLLDB replaces "$name" by __eval("name"), but in Pascal it starts a hexadecimal number.
        return PascalCode(re.sub(r"""__eval\((["'])(.*?)\1\)""", r"$\2", text).strip())

    def evaluate_in_context(code, execution_context, evaluation_context):
        if not isinstance(code, PascalCode):
            return stock_evaluate(code, execution_context, evaluation_context)
        value = evaluate(code.text, execution_context.GetFrame())
        if isinstance(value.literal, bool):  # a condition
            return value.literal
        return native_result(execution_context.GetTarget(), code.text, value)

    interface.compile = compile_expression  # hides the function of Python inside that module
    interface.evaluate_in_context = evaluate_in_context


# Exceptions


class ExceptionOptions:
    break_on_exceptions = "always"
    ignore_exceptions = ["EAbort"]  # and their descendants
    ignore_exact_exceptions = []

    @classmethod
    def read(cls):
        text = os.environ.pop("PASCAL_DEBUG_OPTIONS", None)  # the program must not inherit it
        try:
            options = json.loads(text) if text else {}
        except ValueError:
            return
        for name in ("break_on_exceptions", "ignore_exceptions", "ignore_exact_exceptions"):
            if options.get(name) is not None:
                setattr(cls, name, options[name])


def first_argument(frame):
    triple = BACKEND.target.GetTriple() or ""
    names = ("rcx",) if "windows" in triple else ("x0", "rdi", "eax")
    register = next((frame.FindRegister(name) for name in names if frame.FindRegister(name).IsValid()), None)
    if register is None:
        raise PascalError("no register with the exception")
    return register.GetValueAsUnsigned()


def on_exception(frame, _location, _arguments, _internal):
    """Called at each `raise`. Returns False to continue."""
    try:
        BACKEND.select(frame)
        reader = BACKEND.reader
        instance = first_argument(frame)
        BACKEND.raised[frame.GetThread().GetThreadID()] = instance
        classes = [name.lower() for _, name in reader.class_chain(reader.object_vmt(instance))]
        ignored = {name.lower() for name in ExceptionOptions.ignore_exceptions}
        exact = {name.lower() for name in ExceptionOptions.ignore_exact_exceptions}
        is_unhandled = "FPC_RAISEEXCEPTION" not in (frame.GetSymbol().GetName() or "").upper()
        if not is_unhandled:
            if ExceptionOptions.break_on_exceptions != "always":
                return False
            if ignored.intersection(classes) or exact.intersection(classes[:1]):
                return False
        name = clean_generic(reader.class_name(reader.object_vmt(instance)))
        title = "Unhandled exception" if is_unhandled else "Exception"
        print("%s %s%s: %s" % (title, name, exception_place(frame), reader.exception_message(instance)))
    except Exception as error:
        print("Pascal exception: %s" % error)
    return True


def exception_place(frame):
    thread = frame.GetThread()
    for index in range(min(thread.GetNumFrames(), 20)):
        entry = thread.GetFrameAtIndex(index).GetLineEntry()
        if entry.IsValid():
            return " at %s:%d" % (entry.GetFileSpec().GetFilename(), entry.GetLine())
    return ""


def prepare_command(debugger, _command, _result, _internal):
    """Create the breakpoints for exceptions, when the program is loaded"""
    ExceptionOptions.read()
    target = debugger.GetSelectedTarget()
    program = target.GetModuleAtIndex(0)
    if program.IsValid() and program.GetNumCompileUnits() == 0:
        print(
            "%s has no debug information: breakpoints will not stop and variables will not be shown. Compile it "
            "with -gw3 and without -Xs (Lazarus: Project Options > Debugging)." % program.GetFileSpec().GetFilename()
        )
    if ExceptionOptions.break_on_exceptions == "never":
        return
    # The first one is needed in every case: it finds the variable of `on E: Exception do`.
    unhandled = "^(FPC_BREAK_UNHANDLED_EXCEPTION|SYSTEM_\\$\\$_DOUNHANDLEDEXCEPTION.*)$"
    for pattern in ("^FPC_RAISEEXCEPTION$", unhandled):
        breakpoint_ = target.BreakpointCreateByRegex(pattern)
        breakpoint_.SetScriptCallbackFunction("%s.on_exception" % __name__)


def print_command(debugger, command, result, _internal):
    """Evaluate a Pascal expression: pas EXPRESSION"""
    try:
        reader = BACKEND.reader
        value = evaluate(command, selected_frame(debugger), allow_assignment=True)
        result.PutCString("%s = %s" % (reader.type_label(value), reader.show(value)))
        for name, child, _ in reader.children(value)[:50]:
            result.PutCString("  %s: %s = %s" % (name, reader.type_label(child), reader.short(child, 200)))
    except PascalError as error:
        result.SetError(str(error))


def __lldb_init_module(debugger, _internal):
    for command in (
        "type category define pascal",
        "type summary add -w pascal -e -F {0}.summary --recognizer-function {0}.recognize_summary",
        "type synthetic add -w pascal -l {0}.ChildrenProvider --recognizer-function {0}.recognize_children",
        "type category enable pascal",
        "settings set target.display-recognized-arguments true",
        "frame recognizer add -l {0}.VariableProvider -f false -x -s . -n .",
        "command script add -o -f {0}.print_command pas",
        "command script add -o -f {0}.prepare_command pascal_prepare",
        "settings set target.process.thread.step-out-avoid-nodebug true",
        "settings set target.process.thread.step-avoid-regexp ^(SYSTEM|SYSUTILS|CLASSES|FPC_|fpc_)",
    ):
        debugger.HandleCommand(command.format(__name__))
    install_expressions()
