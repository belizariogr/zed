"""The types, variables and memory of a program that runs in GDB, for pascal_reader."""

import os
import re

import gdb

from pascal_gdb_calls import FunctionCaller
from pascal_gdb_symbols import SYMBOLS, Procedure, execute_quietly, log, parameters, symbol_at
from pascal_reader import Reader
from pascal_sources import SOURCES
from pascal_types import (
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
    demangle,
    quote,
)

SOURCE_EXTENSIONS = (".pas", ".pp", ".lpr", ".dpr", ".p")
UNSIGNED_NAMES = ("byte", "word", "longword", "cardinal", "qword")
FRAME_REGISTERS = ("rbp", "x29", "ebp", "r11", "fp")

DWARF_OPERATION = re.compile(r"DW_OP_(\w+)(?: (-?(?:0x)?[0-9a-fA-F]+))?(?: \[\$?(\w+)\])?")
# Parameters added by the compiler: the bound of open arrays, the frame of the outer procedure...
HIDDEN_PARAMETER = re.compile(r"\$?(high|parentfp|vmt|fin)", re.I)


class GdbBackend(FunctionCaller):
    has_extended = True

    def __init__(self):
        self.reader = Reader(self)
        self.raised = {}  # {thread number: instance of the exception raised last}
        self.reset()

    def reset(self):
        """Forgets what depends on the loaded program."""
        self.cached_pointer_size = None
        self.types = {}
        self.class_types = {}
        self.locations = {}
        self.unit_tables = {}
        self.visible = {}
        self.source_files = None
        self.unit_paths = None
        self.class_files = {}

    @property
    def pointer_size(self):
        if self.cached_pointer_size is None:
            try:
                with parameters(language="c"):
                    self.cached_pointer_size = int(gdb.parse_and_eval("sizeof(void*)"))
            except gdb.error:
                return 8
        return self.cached_pointer_size

    def read(self, address, size):
        if size == 0:
            return b""
        try:
            return bytes(gdb.selected_inferior().read_memory(address, size))
        except (gdb.error, OverflowError, ValueError):
            raise PascalError("cannot read memory at $%X" % address)

    def write(self, address, data):
        try:
            gdb.selected_inferior().write_memory(address, data)
        except (gdb.error, OverflowError):
            raise PascalError("cannot write memory at $%X" % address)

    def write_extended(self, address, value):
        try:
            with parameters(language="c"):
                gdb.execute("set var *(long double*)%d = %r" % (address, value), to_string=True)
        except gdb.error as error:
            raise PascalError(str(error))

    # Types

    def convert(self, native):
        """The Type of a gdb.Type."""
        names, base = [], native
        while base.code == gdb.TYPE_CODE_TYPEDEF:
            if base.name:
                names.append(base.name)
            base = base.target()
        name = names[0] if names else base.name
        name = self.source_case(name)
        lower_names = {alias.lower() for alias in names + [base.name or ""]}
        try:
            size = base.sizeof
        except (gdb.error, RuntimeError):
            size = 0
        code = base.code
        if code == gdb.TYPE_CODE_BOOL:
            return Type(BOOLEAN, name, size)
        if code == gdb.TYPE_CODE_CHAR:
            return Type(CHAR, name, size)
        if code == gdb.TYPE_CODE_INT:
            if "currency" in lower_names:
                return Type(CURRENCY, name, size)
            signed = getattr(base, "is_signed", (name or "").lower() not in UNSIGNED_NAMES)
            return Type(INTEGER, name, size, signed=signed)
        if code == gdb.TYPE_CODE_FLT:
            dates = [date for date in ("tdate", "ttime", "tdatetime") if date in lower_names]
            if not dates:
                return Type(FLOAT, name, size)
            return Type(DATETIME, name if (name or "").lower() in DATE_NAMES else dates[0], size)
        if code == gdb.TYPE_CODE_ENUM:
            return Type(ENUM, name, size, enumerators=lambda: self.enumerators_of(base))
        if code == gdb.TYPE_CODE_RANGE:
            return self.convert_range(base, name, size)
        if code == gdb.TYPE_CODE_SET:
            return Type(SET, name, size, native=native)
        if code in (gdb.TYPE_CODE_FUNC, gdb.TYPE_CODE_METHOD):
            parameter_types = lambda: [self.convert(field.type) for field in base.fields()]
            return Type(PROCEDURE, name, self.pointer_size, parameters=parameter_types)
        if code == gdb.TYPE_CODE_VOID:
            return Type(VOID, name, 0)
        if code == gdb.TYPE_CODE_ARRAY:
            return self.convert_array(base, name, lower_names, size)
        if code in (gdb.TYPE_CODE_PTR, gdb.TYPE_CODE_REF):
            return self.convert_pointer(base, name, lower_names)
        if code in (gdb.TYPE_CODE_STRUCT, gdb.TYPE_CODE_UNION):
            return self.convert_structure(base, name, lower_names, size)
        return Type(UNKNOWN, name, size, native=native)

    def enumerators_of(self, native):
        return [(self.source_case(field.name.split("::")[-1]), field.enumval) for field in native.fields()]

    def convert_range(self, base, name, size):
        inner = self.convert(base.target())
        type_ = Type(inner.kind, name or inner.name, size, enumerators=lambda: inner.enumerators, signed=inner.signed)
        try:
            type_.low, type_.high = base.range()
        except (gdb.error, RuntimeError):
            pass
        return type_

    def convert_array(self, base, name, lower_names, size):
        element = base.target()
        # "dynamic" is also set when only the elements are dynamic, as in array[0..2] of String. Real dynamic
        # arrays have the placeholder range 0..0 and strings have 1..0.
        dynamic = getattr(base, "dynamic", False)
        try:
            low, high = base.range()
            is_dynamic_array = dynamic and high <= low
        except (gdb.error, RuntimeError):
            low, high, is_dynamic_array = 0, None, True
        character = element.strip_typedefs()
        is_string = low == 1 or lower_names & (STRING_NAMES | UNICODE_STRING_NAMES | {"shortstring"})
        if is_dynamic_array and character.code == gdb.TYPE_CODE_CHAR and is_string:
            if character.sizeof == 2:
                return Type(UNICODE_STRING, name or "UnicodeString", self.pointer_size)
            if lower_names & STRING_NAMES:
                return Type(ANSI_STRING, name or "AnsiString", self.pointer_size)
            return Type(SHORT_STRING, name, 256)
        if is_dynamic_array:
            return Type(DYNAMIC_ARRAY, name, self.pointer_size, element=lambda: self.convert(element))
        count = high - low + 1
        if dynamic:
            item = self.convert(element)
            if item.kind == SHORT_STRING and not item.name and size and count > 0 and size % count == 0:
                item.size = size // count  # of string[N] only an array has the size
            type_ = Type(ARRAY, name, count * item.size, element=item, low=low, high=high)
        else:
            type_ = Type(ARRAY, name, size, element=lambda: self.convert(element), low=low, high=high)
        self.set_index_type(type_, base)
        return type_

    def set_index_type(self, type_, base):
        try:
            index = base.fields()[0].type
            if index.code == gdb.TYPE_CODE_RANGE:
                index = index.target()
            code = index.strip_typedefs().code if index is not None else None
        except (gdb.error, RuntimeError, IndexError):
            return
        if code == gdb.TYPE_CODE_ENUM:
            type_.index_type = self.convert(index)
            type_.index_names = {ordinal: name for name, ordinal in type_.index_type.enumerators}
        elif code == gdb.TYPE_CODE_CHAR:
            type_.index_type = self.convert(index)
            type_.index_names = {ordinal: quote(chr(ordinal)) for ordinal in range(type_.low, type_.high + 1)}

    def convert_pointer(self, base, name, lower_names):
        target = base.target()
        target_base = target.strip_typedefs()
        size = self.pointer_size
        if "__vtbl_ptr_type" in (target.name or ""):
            return Type(CLASS_REFERENCE, name, size)
        if target.code in (gdb.TYPE_CODE_STRUCT, gdb.TYPE_CODE_UNION):
            if is_class(target_base):
                return self.class_of_structure(target_base, name)
            if is_interface(target_base):
                return Type(INTERFACE, name or target_base.name, size)
        if target_base.code == gdb.TYPE_CODE_CHAR and name:
            if lower_names & STRING_NAMES:
                return Type(ANSI_STRING, name, size)
            if lower_names & UNICODE_STRING_NAMES:
                return Type(UNICODE_STRING, name, size)
            type_ = Type(POINTER, name, size, element=lambda: self.convert(target))
            if not name.lower().startswith("p"):  # DWARF 2: a string type declared by the program
                type_.string_kind = ANSI_STRING if target_base.sizeof == 1 else UNICODE_STRING
            return type_
        if target.code == gdb.TYPE_CODE_ARRAY and getattr(target, "dynamic", False):
            return Type(DYNAMIC_ARRAY, name, size, element=lambda: self.convert(target.target()))
        if target_base.code == gdb.TYPE_CODE_FUNC:
            type_ = self.convert(target_base)
            type_.name = name
            return type_
        if target_base.code == gdb.TYPE_CODE_VOID:
            return Type(POINTER, name, size)
        return Type(POINTER, name, size, element=lambda: self.convert(target))

    def class_of_structure(self, structure, name=None):
        return Type(
            CLASS,
            name or structure.name,
            self.pointer_size,
            fields=lambda: self.fields_of(structure),
            base=lambda: self.base_of(structure),
        )

    def convert_structure(self, base, name, lower_names, size):
        fields = lambda: self.fields_of(base)
        if "variant" in lower_names:
            return Type(VARIANT, name, 24 if self.pointer_size == 8 else 16)
        if "tguid" in lower_names:
            return Type(GUID, name, 16, fields=lambda: self.fields_of(base)[:4])
        if "shortstring" in lower_names:
            return Type(SHORT_STRING, name, size or 256)
        if not base.name and [field.name.lower() for field in base.fields() if field.name] == ["proc", "self"]:
            return Type(METHOD, name, 2 * self.pointer_size, fields=fields)
        if size in (0, self.pointer_size) and is_interface(base):
            return Type(INTERFACE, name, self.pointer_size)
        return Type(RECORD, name, size, fields=fields, base=lambda: self.base_of(base))

    def fields_of(self, structure):
        fields, names = [], {}
        in_class = is_class(structure)
        for field in structure.fields():
            if field.is_base_class or not field.name or not hasattr(field, "bitpos"):
                continue
            offset, lower = field.bitpos // 8, field.name.lower()
            # `property X read FX` is described as a second member at the offset of FX. In records it could also
            # be another case of a variant part.
            previous = names.setdefault(offset, field.name).lower()
            alias = previous != lower and (in_class or previous in ("f" + lower, "f_" + lower, "_" + lower))
            type_ = LazyType(lambda native=field.type: self.convert(native))
            fields.append(Field(self.source_case(field.name), offset, type_, alias))
        return fields

    def base_of(self, structure):
        base = base_class(structure)
        return self.class_of_structure(base) if base is not None else None

    def set_element_name(self, type_, ordinal):
        """The element type of a set is not accessible from Python: let GDB print a set with one element."""
        names = type_.element_names
        if ordinal not in names:
            data = bytearray(type_.size)
            data[ordinal // 8] |= 1 << ordinal % 8
            try:
                text = str(gdb.Value(bytes(data), type_.native.strip_typedefs())).strip("[]")
                names[ordinal] = quote(chr(ordinal)) if text[:1] in ("'", "#") else self.source_case(text)
            except (gdb.error, RuntimeError, ValueError):
                names[ordinal] = str(ordinal)
        return names[ordinal]

    def fallback_text(self, value):
        if value.type.native is None or not value.address:
            return "?"
        try:
            return str(gdb.Value(self.read(value.address, value.type.size), value.type.native))
        except (gdb.error, RuntimeError, ValueError) as error:
            raise PascalError(str(error))

    # Names

    def source_case(self, name):
        """DWARF 2 has the names in upper case: recover the spelling used in the source."""
        if not name or name != name.upper() or len(name) < 2 or not name.isidentifier():
            return name
        if name in KNOWN_NAMES:
            return KNOWN_NAMES[name]
        try:
            symtab = gdb.selected_frame().find_sal().symtab
        except (gdb.error, RuntimeError):
            return name
        source = SOURCES.load(symtab.fullname()) if symtab else None
        return source.names.get(name.lower(), name) if source else name

    def procedure_name(self, address):
        try:
            block = gdb.block_for_pc(address)
            while block and not block.function:
                block = block.superblock
            name = block.function.name if block else None
        except (gdb.error, RuntimeError):
            name = None
        return self.readable_name(name, symbol_at(address)) or "$%X" % address

    def readable_name(self, name, symbol):
        """TShape.Scale, Outer.Inner or Proc, from the name in the debug information and the linker symbol."""
        parts = demangle(symbol) if symbol else None
        if parts is None:
            return name
        unit, class_name, outer, procedure = parts
        # The debug information has the case of the source, except for DWARF 2, and the names of the anonymous
        # functions have a suffix there.
        if name and "." not in name and name.lower().startswith(procedure.lower()):
            procedure = name
        names = [self.source_case(part) for part in outer + [procedure]]
        if class_name:
            type_ = self.type_in_unit(class_name, unit) if "<" not in class_name else None
            names.insert(0, self.source_case(type_.name if type_ is not None and type_.name else class_name))
        return ".".join(names)

    def type_in_unit(self, name, unit):
        symbol = self.unit_symbols(unit.lower()).get(("type", name.lower()))
        return self.convert(symbol.type) if symbol is not None else self.find_type(name)

    def procedure_at(self, address):
        return Procedure(symbol_at(address) or "?", address)

    def find_methods(self, class_name, name):
        return SYMBOLS.find_methods(class_name, name)

    def find_procedures(self, name, unit=None):
        return SYMBOLS.find_procedures(name, unit)

    # Units. GDB looks symbols up by their exact case and returns any unit that has the name, so the scopes of
    # Pascal are searched here: the unit of the frame and then the units of its `uses`, from last to first.

    def unit_symbols(self, unit):
        """{("variable" or "type", name in lower case): gdb.Symbol} of a unit with debug information"""
        if unit in self.unit_tables:
            return self.unit_tables[unit]
        SYMBOLS.update()
        table, address = {}, SYMBOLS.unit_address(unit)
        try:
            block = gdb.block_for_pc(address) if address else None
            for scope in (block.global_block, block.static_block) if block else ():
                for symbol in scope:
                    name = symbol.name.lower()
                    if symbol.addr_class == gdb.SYMBOL_LOC_TYPEDEF:
                        if symbol.type.code == gdb.TYPE_CODE_STRUCT:
                            # A class also has a typedef of a pointer, which is what a variable contains.
                            table.setdefault(("type", name), symbol)
                        else:
                            table["type", name] = symbol
                    elif symbol.is_variable or symbol.is_constant:
                        table["variable", name] = symbol
        except (gdb.error, RuntimeError) as error:
            log("symbols of the unit %s: %s" % (unit, error))
        self.unit_tables[unit] = table
        return table

    def visible_units(self, frame=None):
        try:
            frame = frame or gdb.selected_frame()
            symtab = frame.find_sal().symtab
            path = symtab.fullname() if symtab else None
        except (gdb.error, RuntimeError):
            path = None
        if path is None:
            return []
        if path not in self.visible:
            SYMBOLS.update()
            unit, source_path = file_stem(path), path
            if unit not in SYMBOLS.unit_addresses:  # an include file
                parts = demangle(symbol_at(frame.pc()) or "")
                unit = parts[0].lower() if parts else unit
                source_path = self.unit_files().get(unit, path)
            source = SOURCES.load(source_path)
            uses = [name for name in reversed(source.uses if source else []) if name != unit]
            self.visible[path] = [unit] + uses + ["system"]
        return self.visible[path]

    def is_unit(self, name):
        SYMBOLS.update()
        lower = name.lower()
        dotted = any(unit.startswith(lower + ".") for unit in SYMBOLS.units)
        return dotted or lower in SYMBOLS.units or lower in self.unit_files()

    def all_files(self):
        """Paths of the source files in the debug information."""
        if self.source_files is None:
            self.source_files = []
            try:
                if hasattr(gdb, "execute_mi"):  # GDB 14
                    files = gdb.execute_mi("-file-list-exec-source-files")["files"]
                    names = [file.get("fullname") or file.get("file") for file in files]
                else:
                    names = re.findall(r"/[^,\n]+", execute_quietly("info sources"))
                self.source_files = [name for name in names if name]
            except (gdb.error, KeyError) as error:
                log("source files: %s" % error)
        return self.source_files

    def unit_files(self):
        """{unit in lower case: path}"""
        if self.unit_paths is None:
            self.unit_paths = {}
            for path in self.all_files():
                if path.lower().endswith(SOURCE_EXTENSIONS):
                    self.unit_paths.setdefault(file_stem(path), path)
        return self.unit_paths

    def similar_file(self, path):
        """The compiled name of a source file that was opened with another case or from another folder."""
        wanted = [part.lower() for part in re.split(r"[/\\]", path)]
        best, best_score = None, 0
        for candidate in self.all_files():
            parts = [part.lower() for part in re.split(r"[/\\]", candidate)]
            score = 0
            while score < min(len(wanted), len(parts)) and wanted[-1 - score] == parts[-1 - score]:
                score += 1
            if score > best_score:
                best, best_score = candidate, score
        return best

    def unit_source(self, type_):
        """The file that declares a class."""
        key = (type_.name, type_.unit)
        if key not in self.class_files:
            self.class_files[key] = self.find_unit_source(type_.name or "", type_.unit)
        return self.class_files[key]

    def find_unit_source(self, name, unit):
        SYMBOLS.update()
        candidates = [unit] if unit else SYMBOLS.type_units.get(name.upper(), [])
        visible = [unit for unit in self.visible_units() if unit in candidates] if len(candidates) > 1 else []
        path = next((self.unit_files()[unit] for unit in visible + candidates if unit in self.unit_files()), None)
        if path is not None or candidates and not SYMBOLS.programs.intersection(candidates):
            return path
        # A program whose file has another name. This is slow: GDB reads the debug information of many units.
        for spelling in (name, name.upper()):
            symbol = global_symbol(spelling) if name else None
            if symbol is not None and symbol.symtab:
                return symbol.symtab.fullname()
        return None

    # Lookup of types

    def find_type(self, name):
        units = self.visible_units()
        key = (name.lower(), units[0] if units else None)
        if key not in self.types:
            SYMBOLS.update()
            native = None
            for unit in units + SYMBOLS.type_units.get(name.upper(), []):
                symbol = self.unit_symbols(unit).get(("type", name.lower()))
                if symbol is not None:
                    native = symbol.type
                    break
            native = native or lookup_native_type(name)
            self.types[key] = self.convert(native) if native is not None else None
        return self.types[key]

    def class_type(self, name, vmt):
        """The class of a VMT."""
        key = (name.lower(), vmt)
        if key not in self.class_types:
            match = re.match(r"VMT_\$(?:P\$)?(.+?)_\$\$_(\S+)", symbol_at(vmt) or "") if vmt else None
            if match and "<" in name:
                # The debug information has TBox$1$crc8D68C026 for the class TBox<System.AnsiString> whose
                # symbol is TBOX$1$CRC8D68C026.
                stem = name.split("<")[0]
                name = stem + match.group(2)[len(stem) :].replace("CRC", "crc")
            type_ = self.find_type(name)
            if type_ is not None and type_.kind != CLASS:
                type_ = None
            if type_ is not None and vmt:
                declared = type_
                type_ = Type(
                    CLASS, declared.name, declared.size, fields=lambda: declared.fields, base=lambda: declared.base
                )
                type_.unit = match.group(1).lower() if match else None
            self.class_types[key] = type_
        return self.class_types[key]

    # Variables

    def scope_locations(self, frame):
        """{name: location in words} of the variables of a frame.

        For strings, dynamic arrays and interfaces GDB follows DW_AT_data_location and hides the address of the
        variable itself, which is needed to change it and to tell nil from empty.
        """
        try:
            address, function = frame.pc(), frame.function()
        except (gdb.error, RuntimeError):
            return {}
        key = (address, function.name if function else None)
        if key not in self.locations:
            text = execute_quietly("info scope *%d" % address)
            locations = {}
            for match in re.finditer(r"^Symbol (\S+) is (.*?)(?=^Symbol |\Z)", text, re.S | re.M):
                locations.setdefault(match.group(1), match.group(2))
            self.locations[key] = locations
        return self.locations[key]

    def location_address(self, text, frame):
        """Evaluates the simple locations that the compiler writes, or returns None."""
        match = re.search(r"static storage at address (0x[0-9a-f]+)", text)
        if match:
            return int(match.group(1), 16)
        if "complex DWARF" not in text and "DW_OP" not in text:
            match = re.search(r"variable at frame base reg \$(\w+) offset (-?\d+)(?:\+(-?\d+))?", text)
            if not match:
                return None
            return int(frame.read_register(match.group(1))) + int(match.group(2)) + int(match.group(3) or 0)
        stack = []
        for operation, argument, register in DWARF_OPERATION.findall(text):
            if operation.startswith("breg") and register:
                stack.append(int(frame.read_register(register)) + int(argument, 0))
            elif operation == "addr":
                stack.append(int(argument, 16))
            elif operation == "deref" and stack:
                stack.append(self.reader.pointer(stack.pop()))
            elif operation == "plus_uconst" and stack:
                stack.append(stack.pop() + int(argument, 0))
            else:
                return None
        return stack[-1] & ((1 << self.pointer_size * 8) - 1) if stack else None

    def symbol_value(self, symbol, frame, siblings=None):
        """The Value of a variable or constant. `siblings` are the other variables of the procedure."""
        if symbol.addr_class in (gdb.SYMBOL_LOC_CONST, gdb.SYMBOL_LOC_CONST_BYTES):
            return self.constant_value(symbol)
        native = symbol.type.strip_typedefs()
        type_ = self.convert(symbol.type)
        if type_.kind == SHORT_STRING and not type_.name:
            self.set_string_size(type_, symbol)
        indirect = getattr(native, "dynamic", False) or type_.kind == PROCEDURE
        address = None
        if indirect or type_.kind == DYNAMIC_ARRAY:
            if symbol.needs_frame:
                location = self.scope_locations(frame).get(symbol.name)
            else:
                location = execute_quietly("info address %s" % symbol.name)
            try:
                address = self.location_address(location, frame) if location else None
            except (gdb.error, ValueError) as error:
                log("location of %s: %s" % (symbol.name, error))
        length = None
        if type_.kind == DYNAMIC_ARRAY and siblings:
            high = siblings.get("$high" + symbol.name.lower()) or siblings.get("high" + symbol.name.lower())
            if high is not None:
                type_ = Type(OPEN_ARRAY, None, 0, element=type_.element)
                length = int(high.value(frame)) + 1
        if address is not None:
            return self.string_or_pointer(Value(type_, address, length=length))
        native_value = symbol.value(frame) if symbol.needs_frame else symbol.value()
        if native_value.is_optimized_out:
            return Value(type_, text="<optimized out>")
        if native_value.address is None:
            return self.register_value(type_, native_value)
        address = int(native_value.address)
        if indirect and type_.kind in (ANSI_STRING, UNICODE_STRING, DYNAMIC_ARRAY, INTERFACE):
            return Value(type_, register=address.to_bytes(self.pointer_size, "little"))
        if indirect and type_.kind == SHORT_STRING:
            address -= 1  # GDB skips the length
        return self.string_or_pointer(Value(type_, address, length=length))

    def constant_value(self, symbol):
        type_ = self.convert(symbol.type)
        if (
            symbol.addr_class == gdb.SYMBOL_LOC_CONST_BYTES
            or type_.kind == INTEGER
            and symbol.type.name in (None, "", "int")
        ):
            # FPC writes true, false, 0 or nothing for constants without a type.
            raise PascalError("the value of the constant %s is not in the debug information" % symbol.name)
        number = int(symbol.value())
        if type_.kind == CHAR:
            return Value(type_, literal=chr(number))
        return Value(type_, literal=bool(number) if type_.kind == BOOLEAN else number)

    @staticmethod
    def set_string_size(type_, symbol):
        """The N of string[N] is not in the debug information."""
        line = SOURCES.line(symbol.symtab.fullname(), symbol.line) if symbol.symtab else ""
        match = re.search(r"\bstring\s*\[\s*(\d+)\s*\]", line, re.I)
        if match:
            type_.size = int(match.group(1)) + 1

    def register_value(self, type_, native_value):
        """A variable that an optimized program keeps in a register."""
        data = getattr(native_value, "bytes", None)  # GDB 15
        if data is None:
            data = (int(native_value) & ((1 << 128) - 1)).to_bytes(16, "little")[: type_.size or 8]
        value = self.string_or_pointer(Value(type_, register=bytes(data)))
        if type_.kind == CLASS and type_.name and "$" not in type_.name:
            # The debug information does not tell where the variable is dead and the register was reused.
            instance = self.reader.pointer_of(value)
            if self.reader.object_vmt(instance) and not self.reader.is_instance(instance, type_.name):
                return Value(type_, text="<not available here: the program is optimized>")
        return value

    def string_or_pointer(self, value):
        """DWARF 2 describes the strings as character pointers."""
        kind = value.type.string_kind
        if kind is not None:
            try:
                pointer = self.reader.pointer_of(value)
                if pointer == 0 or self.reader.is_string(pointer, 1 if kind == ANSI_STRING else 2):
                    type_ = Type(kind, value.type.name, self.pointer_size)
                    return Value(type_, value.address, register=value.register)
            except PascalError:
                pass
        return value

    def frame_symbols(self, frame):
        """([(name, gdb.Symbol, is a parameter)], {name in lower case: gdb.Symbol}) of a frame. The first list
        does not have the variables added by the compiler."""
        try:
            block, function = frame.block(), frame.function()
        except (gdb.error, RuntimeError):
            return [], {}
        symbols, by_name = [], {}
        while block is not None and not block.is_global and not block.is_static:
            for symbol in block:
                if symbol.is_variable or symbol.is_argument:
                    by_name.setdefault(symbol.name.lower(), symbol)
                    symbols.append(symbol)
            if block.function:
                break
            block = block.superblock
        function_name = function.name.lower() if function else ""
        variables, seen, result = [], set(), None
        for symbol in symbols:
            lower = symbol.name.lower()
            # The result is there up to three times: Result, $result and the name of the function.
            is_function = lower == function_name and ("result" in by_name or "$result" in by_name)
            if lower in ("result", "$result") or is_function:
                if result is None or result.name.lower() == "$result":
                    result = symbol
            elif lower not in seen and not self.is_hidden(lower, by_name):
                seen.add(lower)
                name = "Self" if lower in ("self", "this") else self.source_case(symbol.name)
                variables.append((name, symbol, symbol.is_argument))
        if result is not None:
            variables.append(("Result", result, False))
        return variables, by_name

    @staticmethod
    def is_hidden(name, by_name):
        if not HIDDEN_PARAMETER.match(name):
            return False
        return "$" in name or name in ("parentfp", "vmt") or name[4:] in by_name

    def outer_frame(self, frame, by_name):
        """The frame of the procedure that contains a nested one, or None."""
        link = by_name.get("$parentfp") or by_name.get("parentfp")
        if link is None:
            return None
        try:
            pointer, outer = int(link.value(frame)), frame.older()
            for _ in range(200):
                if outer is None or frame_pointer(outer) == pointer:
                    return outer
                outer = outer.older()
        except (gdb.error, RuntimeError, ValueError) as error:
            log("outer frame: %s" % error)
        return None

    def exception_variable(self, frame):
        """(name, Value) of the E of `on E: EFoo do`, or None.

        It is the exception raised last in this thread when its class fits the clause of the source.
        """
        try:
            instance = self.raised.get(gdb.selected_thread().num)
            function, position = frame.function(), frame.find_sal()
        except (gdb.error, RuntimeError, AttributeError):
            return None
        if not instance or not function or not position.symtab or not self.reader.object_vmt(instance):
            return None
        path = position.symtab.fullname()
        for name, class_name in SOURCES.exception_clauses(path, position.line, function.line):
            if self.reader.is_instance(instance, class_name):
                value = self.reader.object_value(instance)
                return (name, value) if value is not None else None
        return None

    def lookup(self, name, unit=None):
        """The Value of a variable or constant, or None."""
        lower = name.lower()
        try:
            frame = gdb.selected_frame()
        except gdb.error:
            frame = None
        if lower == "$exception":
            instance = self.raised.get(gdb.selected_thread().num, 0) if frame is not None else 0
            return self.reader.object_value(instance) if self.reader.object_vmt(instance) else None
        if unit is None and frame is not None:
            if self.raised:
                variable = self.exception_variable(frame)
                if variable and variable[0].lower() == lower:
                    return variable[1]
            scope = frame
            while scope is not None:
                variables, by_name = self.frame_symbols(scope)
                for display_name, symbol, _ in variables:
                    if lower in (display_name.lower(), symbol.name.lower()):
                        return self.symbol_value(symbol, scope, by_name)
                if lower in by_name and not self.is_hidden(lower, by_name):  # the function name, as its result
                    return self.symbol_value(by_name[lower], scope, by_name)
                scope = self.outer_frame(scope, by_name)
        SYMBOLS.update()
        if unit is not None:
            stem = unit.lower()
            units = [name for name in SYMBOLS.units if name == stem or name.startswith(stem + ".")]
        else:
            # The symbols of class variables start with "_static_", their names with "$_static_" since DWARF 3.
            units = self.visible_units(frame) + SYMBOLS.variable_units.get(name.lstrip("$").upper(), [])
        for candidate in units:
            symbol = self.unit_symbols(candidate).get(("variable", lower))
            if symbol is not None:
                return self.symbol_value(symbol, frame)
        symbol = None if unit is not None else global_symbol(name) or global_symbol(name.upper())
        if symbol is None or symbol.type is None or not (symbol.is_variable or symbol.is_constant):
            return None
        return self.symbol_value(symbol, frame)

    def lookup_static(self, type_, name):
        """A class variable: a global variable with the name of the class."""
        for owner in type_.ancestry():
            for prefix in ("$", ""):
                variable = "%s_static_%s_%s" % (prefix, (owner.name or "").lower(), name.upper())
                value = self.lookup(variable)
                if value is not None:
                    return value
        return None


def base_class(structure):
    fields = structure.fields()
    return fields[0].type.strip_typedefs() if fields and fields[0].is_base_class else None


def is_class(structure):
    """Whether a structure descends from TObject."""
    for _ in range(64):
        base = base_class(structure)
        if base is None:
            return (structure.name or "").lower() == "tobject"
        structure = base
    return False


def is_interface(structure):
    """An interface is a structure without fields, or with only the base interface."""
    for level in range(32):
        fields = structure.fields()
        if not fields:
            name = structure.name or ""
            return name.lower() in ("iunknown", "iinterface") or level == 0 and bool(re.match(r"I[A-Z]", name))
        if len(fields) > 1 or not fields[0].is_base_class:
            return False
        structure = fields[0].type.strip_typedefs()
    return False


def lookup_native_type(name):
    try:
        block = gdb.selected_frame().block()
    except (gdb.error, RuntimeError):
        block = None
    for candidate in (name, name.upper()):
        for arguments in ((candidate, block), (candidate,)):
            try:
                if arguments[-1] is not None:
                    return gdb.lookup_type(*arguments)
            except (gdb.error, RuntimeError):
                pass
    return None


def global_symbol(name):
    try:
        return gdb.lookup_global_symbol(name) or gdb.lookup_static_symbol(name)
    except (gdb.error, RuntimeError):
        return None


def frame_pointer(frame):
    for register in FRAME_REGISTERS:
        try:
            return int(frame.read_register(register))
        except (ValueError, gdb.error):
            pass
    return None


def file_stem(path):
    return os.path.splitext(re.split(r"[/\\]", path)[-1])[0].lower()


BACKEND = GdbBackend()


def reset_backend(event):
    program_space = gdb.current_progspace()
    if program_space is not None and event.new_objfile.filename == program_space.filename:
        BACKEND.reset()


gdb.events.new_objfile.connect(reset_backend)
