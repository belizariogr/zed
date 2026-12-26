"""Decodes the values of a Free Pascal program and shows them with Pascal syntax.

No code of the debuggee is run here. The layouts are those of the runtime
library of Free Pascal 3.0 to 3.3.1.

A backend has these members:

    pointer_size, has_extended
    read(address, size), write(address, data), write_extended(address, value)
    find_type(name), class_type(name, vmt)      -> Type or None
    lookup(name, unit=None)                     -> Value or None
    lookup_static(type, name)                   -> Value or None (class variables)
    is_unit(name), unit_source(type)
    find_procedures(name, unit=None), find_methods(class_name, name), procedure_at(address)
    procedure_name(address)
    choose_overload(candidates, arguments), call(procedure, instance, arguments)
    assign_string(target, text)
    set_element_name(type, ordinal), fallback_text(value)
"""

import re
import struct

from pascal_types import (
    ANSI_STRING,
    ARRAY,
    ARRAYS,
    BOOLEAN,
    CHAR,
    CLASS,
    CLASS_REFERENCE,
    CURRENCY,
    DATETIME,
    DYNAMIC_ARRAY,
    ENUM,
    FLOAT,
    GUID,
    INTEGER,
    INTERFACE,
    METHOD,
    NIL,
    OPEN_ARRAY,
    POINTER,
    POINTERS,
    PROCEDURE,
    RECORD,
    SET,
    SHORT_STRING,
    STRING_LITERAL,
    STRINGS,
    UNICODE_STRING,
    UNKNOWN,
    VARIANT,
    VOID,
    WIDE_STRING,
    PascalError,
    Type,
    Value,
    character,
    clean_generic,
    decode_extended,
    decode_text,
    format_datetime,
    format_float,
    quote,
    text_value,
)

LOWEST_ADDRESS = 4096  # nothing is mapped below it

# Classes whose fields are seldom interesting: they are grouped in one node of the variables view.
FOUNDATION_CLASSES = {"tobject", "tinterfacedobject", "tpersistent", "tcomponent", "exception"}

VARIANT_ARRAY, VARIANT_BY_REFERENCE = 0x2000, 0x4000
VARIANT_VARIANT = 12
VARIANT_TYPES = {
    2: (INTEGER, "SmallInt", 2, True),
    3: (INTEGER, "Integer", 4, True),
    4: (FLOAT, "Single", 4, True),
    5: (FLOAT, "Double", 8, True),
    6: (CURRENCY, "Currency", 8, True),
    7: (DATETIME, "TDateTime", 8, True),
    11: (BOOLEAN, "Boolean", 2, True),
    16: (INTEGER, "ShortInt", 1, True),
    17: (INTEGER, "Byte", 1, False),
    18: (INTEGER, "Word", 2, False),
    19: (INTEGER, "LongWord", 4, False),
    20: (INTEGER, "Int64", 8, True),
    21: (INTEGER, "QWord", 8, False),
}


class Container:
    """The items of a well known list or dictionary class.

    kind: "strings", "list" or "map"
    item(index) -> Value
    extra(index) -> Value: the object of a string list, the key of a map
    """

    def __init__(self, kind, count, item, extra=None):
        self.kind = kind
        self.count = count
        self.item = item
        self.extra = extra


class Reader:
    MAX_STRING = 1000
    PAGE_SIZE = 100
    MAX_SEARCHED = 100000  # items of a container

    def __init__(self, backend):
        self.backend = backend
        self.show_functions = {
            CHAR: self.show_char,
            INTEGER: lambda value, *_: str(self.load(value)),
            BOOLEAN: lambda value, *_: "True" if self.load(value) else "False",
            FLOAT: lambda value, *_: format_float(self.load(value), value.type.size),
            DATETIME: lambda value, *_: format_datetime(self.load(value), (value.type.name or "").lower()),
            CURRENCY: self.show_currency,
            ENUM: self.show_enumeration,
            SET: lambda value, *_: self.set_text(value.type, self.load(value)),
            NIL: lambda *_: "nil",
            VOID: lambda *_: "",
            POINTER: self.show_pointer,
            CLASS: self.show_object,
            CLASS_REFERENCE: self.show_class_reference,
            INTERFACE: self.show_interface,
            PROCEDURE: self.show_procedure,
            METHOD: self.show_method,
            GUID: self.show_guid,
            VARIANT: lambda value, limit, depth: self.show(self.variant_value(value), limit, depth),
            RECORD: self.show_record,
        }
        self.show_functions.update({kind: self.show_string for kind in STRINGS})
        self.show_functions.update({kind: self.show_array for kind in ARRAYS})

    def unsigned(self, address, size):
        return int.from_bytes(self.backend.read(address, size), "little")

    def signed(self, address, size):
        return int.from_bytes(self.backend.read(address, size), "little", signed=True)

    def pointer(self, address):
        return self.unsigned(address, self.backend.pointer_size)

    def raw(self, value, size=None):
        size = value.type.size if size is None else size
        if value.register is not None:
            return value.register[:size]
        if value.address is None:
            raise PascalError("the value has no address")
        return self.backend.read(value.address, size)

    def pointer_of(self, value):
        """The pointer stored in a variable: of an object, a string, a dynamic array..."""
        if value.literal is not None:
            return int(value.literal)
        return int.from_bytes(self.raw(value, self.backend.pointer_size), "little")

    # Strings

    def string_header(self, data, unit_size):
        """(code page, length) of the string whose text is at `data`."""
        pointer_size = self.backend.pointer_size
        length = self.signed(data - pointer_size, pointer_size)
        # The header starts with a code page and an element size of 16 bits. In 64 bits it was followed
        # by padding and a reference count of 64 bits until 3.3.1 made the count 32 bits wide.
        header_sizes = (16, 24) if pointer_size == 8 else (12,)
        for header_size in header_sizes:
            if self.unsigned(data - header_size + 2, 2) == unit_size:
                return self.unsigned(data - header_size, 2), length
        return None, length

    def is_string(self, data, unit_size=1):
        """Whether a character pointer points to the text of an AnsiString or UnicodeString."""
        if data < LOWEST_ADDRESS:
            return False
        try:
            code_page, length = self.string_header(data, unit_size)
            if code_page is None or not 0 <= length < 1 << 31:
                return False
            return self.backend.read(data + length * unit_size, unit_size) == b"\0" * unit_size
        except PascalError:
            return False

    def string_length(self, value):
        """In code units."""
        if value.kind == STRING_LITERAL:
            return len(value.literal)
        if value.kind == SHORT_STRING:
            return self.raw(value, 1)[0]
        data = self.pointer_of(value)
        if data == 0:
            return 0
        if value.kind == WIDE_STRING:
            return self.unsigned(data - 4, 4) // 2
        unit_size = 1 if value.kind == ANSI_STRING else 2
        length = self.string_header(data, unit_size)[1]
        if not 0 <= length < 1 << 31:
            raise PascalError("invalid string (uninitialized?)")
        # A wrong length must not make the debugger read gigabytes.
        if length > 65536 and self.unsigned(data + length * unit_size, unit_size) != 0:
            raise PascalError("invalid string (uninitialized?)")
        return length

    def string_text(self, value, limit=None):
        """(text, whether it was cut at `limit` code units)"""
        if value.kind == STRING_LITERAL:
            text = value.literal
            return (text, False) if limit is None else (text[:limit], len(text) > limit)
        length = self.string_length(value)
        if length == 0:
            return "", False
        count = length if limit is None else min(length, limit)
        if value.kind == SHORT_STRING:
            data = self.backend.read(value.address + 1, count)
            return decode_text(data, 0), count < length
        address = self.pointer_of(value)
        if value.kind != ANSI_STRING:
            return decode_text(self.backend.read(address, count * 2), 1200), count < length
        data = self.backend.read(address, count)
        code_page = self.string_header(address, 1)[0] or 0
        if count < length:
            data = without_partial_character(data)
        return decode_text(data, code_page), count < length

    def zero_terminated_text(self, address, unit_size, limit=1000):
        """(text, whether it was cut)"""
        code_page = 0 if unit_size == 1 else 1200
        data = b""
        while len(data) < limit * unit_size:
            # In small aligned blocks: the next page may not be mapped.
            size = 64 - (address + len(data)) % 64
            try:
                block = self.backend.read(address + len(data), size)
            except PascalError:
                if not data:
                    raise
                break
            if unit_size == 1:
                end = block.find(b"\0")
            else:
                end = next((i for i in range(0, len(block) - 1, 2) if block[i : i + 2] == b"\0\0"), -1)
            if end >= 0:
                return decode_text(data + block[:end], code_page), False
            data += block
        return decode_text(data[: limit * unit_size], code_page), True

    # Values as Python objects

    def load(self, value):
        kind = value.kind
        if value.literal is not None:
            return value.literal
        if kind in STRINGS:
            return self.string_text(value)[0]
        if kind == INTEGER:
            return int.from_bytes(self.raw(value), "little", signed=value.type.signed)
        if kind == ENUM:
            return int.from_bytes(self.raw(value), "little")
        if kind == BOOLEAN:
            return any(self.raw(value))
        if kind == CHAR:
            data = self.raw(value)
            return chr(data[0]) if len(data) == 1 else data.decode("utf-16-le", "replace")
        if kind in (FLOAT, DATETIME):
            data = self.raw(value)
            if len(data) in (4, 8):
                return struct.unpack("<f" if len(data) == 4 else "<d", data)[0]
            return decode_extended(data)
        if kind == CURRENCY:
            return int.from_bytes(self.raw(value, 8), "little", signed=True) / 10000.0
        if kind == SET:
            bits = int.from_bytes(self.raw(value), "little")
            return frozenset(i for i in range(value.type.size * 8) if bits >> i & 1)
        if kind in POINTERS:
            return self.pointer_of(value)
        if kind == VARIANT:
            return self.load(self.variant_value(value))
        if kind == METHOD:
            return self.pointer(value.address)
        if self.is_char_array(value):
            return self.char_array_text(value)
        raise PascalError("%s is not a simple value" % (value.type.name or kind))

    # Arrays

    @staticmethod
    def is_char_array(value):
        return value.kind == ARRAY and value.type.element is not None and value.type.element.kind == CHAR

    def char_array_text(self, value):
        size = value.type.element.size
        data = self.backend.read(value.address, min(self.array_length(value), 65536) * size)
        return decode_text(data, 0 if size == 1 else 1200).split("\0", 1)[0]

    def array_length(self, value):
        if value.kind == ARRAY:
            if value.type.high is None:
                raise PascalError("the size of this array is not known")
            return max(0, value.type.high - value.type.low + 1)
        if value.kind == OPEN_ARRAY:
            return value.length or 0
        data = self.pointer_of(value)
        if data == 0:
            return 0
        pointer_size = self.backend.pointer_size
        length = self.signed(data - pointer_size, pointer_size) + 1
        if not 0 <= length < 1 << 40:
            raise PascalError("invalid dynamic array (uninitialized?)")
        return length

    def element_size(self, type_):
        if type_.kind in POINTERS + (ANSI_STRING, UNICODE_STRING, WIDE_STRING, DYNAMIC_ARRAY):
            return self.backend.pointer_size
        if type_.kind == ARRAY and type_.high is not None:
            return self.element_size(type_.element) * max(0, type_.high - type_.low + 1)
        return type_.size

    def index(self, value, index, check=True):
        kind, type_ = value.kind, value.type
        if kind in STRINGS:
            return self.string_index(value, index, check)
        if kind == POINTER:
            if type_.element is None or type_.element.kind == VOID:
                raise PascalError("cannot index an untyped pointer")
            return Value(type_.element, self.pointer_of(value) + index * self.element_size(type_.element))
        if kind not in ARRAYS:
            raise PascalError("%s is not an array" % (type_.name or kind))
        low = type_.low if kind == ARRAY else 0
        if check:
            if kind == ARRAY and not type_.low_known:
                raise PascalError("the lower bound of this array is not in the debug information")
            high = low + self.array_length(value) - 1
            if not low <= index <= high:
                raise PascalError("index %d out of range %d..%d" % (index, low, high))
        start = self.pointer_of(value) if kind == DYNAMIC_ARRAY else value.address
        return Value(type_.element, start + (index - low) * self.element_size(type_.element))

    def string_index(self, value, index, check):
        length = self.string_length(value)
        if check and not (0 if value.kind == SHORT_STRING else 1) <= index <= length:
            raise PascalError("index %d out of range 1..%d" % (index, length))
        if value.kind == STRING_LITERAL:
            return character(value.literal[index - 1])
        if value.kind == SHORT_STRING:
            return Value(Type(CHAR, "AnsiChar", 1), value.address + index)
        size = 1 if value.kind == ANSI_STRING else 2
        type_ = Type(CHAR, "AnsiChar" if size == 1 else "WideChar", size)
        return Value(type_, self.pointer_of(value) + (index - 1) * size)

    # Classes. A VMT starts with the instance size, its negative, a reference to the parent class and
    # the address of the class name.

    def is_vmt(self, address):
        size = self.backend.pointer_size
        if address < LOWEST_ADDRESS or address % size:
            return False
        try:
            instance_size = self.signed(address, size)
            return 0 < instance_size < 1 << 28 and self.signed(address + size, size) == -instance_size
        except PascalError:
            return False

    def class_name(self, vmt):
        name = self.pointer(vmt + 3 * self.backend.pointer_size)
        length = self.unsigned(name, 1)
        return self.backend.read(name + 1, length).decode("latin-1") if length else ""

    def parent_vmt(self, vmt):
        reference = self.pointer(vmt + 2 * self.backend.pointer_size)
        if not reference or self.is_vmt(reference):  # FPC 3.0 points to the VMT, later ones to a pointer
            return reference
        parent = self.pointer(reference)
        return parent if self.is_vmt(parent) else 0

    def class_chain(self, vmt):
        """[(vmt, class name)] of a class and its ancestors."""
        chain = []
        while vmt and len(chain) < 64:
            chain.append((vmt, self.class_name(vmt)))
            vmt = self.parent_vmt(vmt)
        return chain

    def object_vmt(self, instance):
        """The VMT of an instance, or 0 when it does not look like an object."""
        try:
            vmt = self.pointer(instance) if instance >= LOWEST_ADDRESS else 0
        except PascalError:
            return 0
        return vmt if self.is_vmt(vmt) else 0

    def is_instance(self, instance, class_name):
        vmt = self.object_vmt(instance)
        class_name = class_name.lower()
        return any(name.lower() == class_name for _, name in self.class_chain(vmt))

    def runtime_type(self, value):
        """The class of the instance, or the nearest ancestor that has debug information."""
        vmt = self.object_vmt(self.pointer_of(value))
        declared = (value.type.name or "").lower()
        for ancestor_vmt, name in self.class_chain(vmt):
            if name.lower() == declared:
                if ancestor_vmt == vmt:
                    value.type.runtime_name = name
                return value.type
            type_ = self.backend.class_type(name, ancestor_vmt)
            if type_ is not None:
                if ancestor_vmt == vmt:
                    type_.runtime_name = name
                return type_
        return value.type

    def interface_object(self, pointer):
        """The instance that implements an interface.

        The pointer of an interface is the address of a hidden field of the instance: go back to the
        nearest VMT whose instances are big enough to contain it.
        """
        size = self.backend.pointer_size
        end = pointer + size
        for block_size in (512, 65536 - 512):
            try:
                block = self.backend.read(end - block_size, block_size)
            except PascalError:  # the start of the mapped memory
                block_size = end & 4095 or 4096
                try:
                    block = self.backend.read(end - block_size, block_size)
                except PascalError:
                    return 0
            end -= block_size
            for offset in range(block_size - size, -1, -size):
                vmt = int.from_bytes(block[offset : offset + size], "little")
                if vmt < LOWEST_ADDRESS or vmt % size or not self.is_vmt(vmt):
                    continue
                instance = end + offset
                if pointer - instance < self.signed(vmt, size) and self.has_class_name(vmt):
                    return instance
        return 0

    def has_class_name(self, vmt):
        try:
            return re.match(r"[A-Za-z_]", self.class_name(vmt)) is not None
        except PascalError:
            return False

    def object_of_interface(self, value):
        """The implementing instance as a Value, or None."""
        pointer = self.pointer_of(value)
        instance = self.interface_object(pointer) if pointer else 0
        return self.object_value(instance) if instance else None

    def object_value(self, instance):
        """An instance of any class as a Value, or None without debug information for it."""
        for vmt, name in self.class_chain(self.object_vmt(instance)):
            type_ = self.backend.class_type(name, vmt)
            if type_ is not None:
                return Value(type_, literal=instance)
        type_ = self.backend.class_type("TObject", 0)
        return Value(type_, literal=instance) if type_ else None

    def members(self, type_):
        """[(owner type, Field)], those of the base classes last."""
        return [(owner, field) for owner in type_.ancestry() for field in owner.fields]

    def find_field(self, type_, name):
        name = name.lower()
        return next((field for _, field in self.members(type_) if field.name.lower() == name), None)

    def field_value(self, value, name):
        """The value of a field, or None."""
        if value.kind == CLASS:
            instance = self.pointer_of(value)
            types = [self.runtime_type(value), value.type] if instance else [value.type]
            for type_ in types:
                field = self.find_field(type_, name)
                if field is not None:
                    if not instance:
                        raise PascalError("nil object")
                    return Value(field.type, instance + field.offset)
        elif value.kind in (RECORD, GUID, METHOD, VARIANT) and value.address is not None:
            field = self.find_field(value.type, name)
            if field is not None:
                return Value(field.type, value.address + field.offset)
        return None

    def exception_message(self, instance):
        """The first field after those of TObject. Works without debug information."""
        chain = self.class_chain(self.object_vmt(instance))
        for index, (_, name) in enumerate(chain):
            if name.lower() == "exception":
                parent_size = self.backend.pointer_size
                if index + 1 < len(chain):
                    parent_size = self.signed(chain[index + 1][0], self.backend.pointer_size)
                data = self.pointer(instance + parent_size)
                # AnsiString, or UnicodeString in runtime libraries compiled for Delphi compatibility.
                kind = ANSI_STRING if data == 0 or self.is_string(data, 1) else UNICODE_STRING
                return self.string_text(Value(Type(kind, "String", 8), instance + parent_size), 2000)[0]
        return ""

    # Variants

    def variant_type(self, value):
        return self.unsigned(value.address, 2)

    def variant_value(self, value):
        """What the variant contains."""
        type_code, data = self.variant_type(value), value.address + 8
        if type_code & VARIANT_BY_REFERENCE:
            type_code, data = type_code & ~VARIANT_BY_REFERENCE, self.pointer(data)
            if type_code == VARIANT_VARIANT:
                return self.variant_value(Value(value.type, data))
        pointer_size = self.backend.pointer_size
        if type_code in (0, 1):
            return Value(Type(NIL, "Variant", 8), literal=0, text="Null" if type_code else "Unassigned")
        if type_code in VARIANT_TYPES:
            kind, name, size, signed = VARIANT_TYPES[type_code]
            return Value(Type(kind, name, size, signed=signed), data)
        if type_code == 0x100:
            return Value(Type(ANSI_STRING, "String", pointer_size), data)
        if type_code in (8, 0x102):
            return Value(Type(UNICODE_STRING, "UnicodeString", pointer_size), data)
        if type_code in (9, 13):
            return Value(Type(INTERFACE, "IUnknown", pointer_size), data)
        if type_code & VARIANT_ARRAY:
            return self.variant_array(value.type, type_code & 0xFFF, self.pointer(data))
        return text_value("Variant type $%x" % type_code)

    def variant_array(self, variant, type_code, descriptor):
        """TVarArray: dimensions, flags, element size, locks, data and the bounds (count, low)."""
        wide = self.backend.pointer_size == 8
        dimensions = min(self.unsigned(descriptor, 2), 8)
        size = self.unsigned(descriptor + 4, 4)
        data = self.pointer(descriptor + (16 if wide else 12))
        bounds = descriptor + (24 if wide else 16)
        ranges, total = [], 1
        for dimension in range(dimensions):
            count = self.unsigned(bounds + dimension * 8, 4)
            low = self.signed(bounds + dimension * 8 + 4, 4)
            ranges.append("%d..%d" % (low, low + count - 1))
            total *= count
        first = self.signed(bounds + 4, 4) if dimensions == 1 else 0
        element = variant if type_code == VARIANT_VARIANT else None
        if type_code in VARIANT_TYPES:
            kind, name, element_size, signed = VARIANT_TYPES[type_code]
            element = Type(kind, name, element_size, signed=signed)
        type_ = Type(VOID, "Variant array", 0, element=element, low=first, high=first + total - 1)

        def item_at(index):
            return Value(element, data + (index - first) * size)

        def children():
            return self.pages(first, total, str, lambda index: ("[%d]" % index, item_at(index), None))

        text = "Variant array [%s]" % ", ".join(ranges)
        return Value(type_, data, text=text, length=size, children=children if element else [])

    def variant_item(self, value, index):
        array = self.variant_value(value)
        type_ = array.type
        if array.kind != VOID or type_.element is None or not type_.low <= index <= type_.high:
            raise PascalError("index out of range")
        return Value(type_.element, array.address + (index - type_.low) * array.length)

    # Lists and dictionaries of the runtime library, decoded from their fields

    def container(self, value):
        """The Container of an object, or None when its class is not a known one."""
        instance = self.pointer_of(value)
        vmt = self.object_vmt(instance)
        if not vmt:
            return None
        classes = {clean_generic(name).lower() for _, name in self.class_chain(vmt)}
        type_ = self.runtime_type(value)

        def field(name):
            found = self.find_field(type_, name)
            return Value(found.type, instance + found.offset) if found else None

        if "tstringlist" in classes:
            return self.string_list(field)
        if "tlist" in classes and field("FList"):
            return self.pointer_list(field("FList"))
        if "tcollection" in classes and field("FItems"):
            return self.pointer_list(field("FItems"))
        if "tfplist" in classes:
            return self.pointer_list(value)
        if "tfpslist" in classes:
            return self.fgl_container(field, self.type_arguments(vmt), is_map="tfpsmap" in classes)
        items = field("FItems")
        if items is not None and items.kind == DYNAMIC_ARRAY:
            if field("FLength"):
                return self.generic_list(field, items)
            if field("FItemsLength"):
                return self.generic_dictionary(field, items)
        return None

    def string_list(self, field):
        """TStringList: an array of records with a string and an object."""
        count, items = field("FCount"), field("FList")
        if count is None or items is None:
            return None
        pointer_size = self.backend.pointer_size
        data = self.pointer_of(items)
        string = self.string_list_type(items) or Type(ANSI_STRING, "String", pointer_size)
        object_type = self.backend.class_type("TObject", 0) or Type(POINTER, "TObject", pointer_size)
        return Container(
            "strings",
            self.load(count),
            lambda index: Value(string, data + index * 2 * pointer_size),
            lambda index: Value(object_type, data + index * 2 * pointer_size + pointer_size),
        )

    def string_list_type(self, items):
        element = items.type.element
        if element is not None and element.kind in ARRAYS:
            element = element.element
        field = self.find_field(element, "FString") if element is not None else None
        return field.type if field else None

    def pointer_list(self, value):
        """TFPList, which is also what TList and TCollection contain."""
        if value.kind != CLASS or not self.pointer_of(value):
            return None
        count, items = self.field_value(value, "FCount"), self.field_value(value, "FList")
        if count is None or items is None:
            return None
        data, pointer_size = self.pointer_of(items), self.backend.pointer_size
        return Container(
            "list", self.load(count), lambda index: self.object_or_pointer(data + index * pointer_size)
        )

    def object_or_pointer(self, address):
        """An item of an untyped list."""
        value = self.object_value(self.pointer(address)) if self.object_vmt(self.pointer(address)) else None
        return Value(value.type if value else Type(POINTER, "Pointer", self.backend.pointer_size), address)

    def type_arguments(self, vmt):
        """The types that specialize the generic class of an instance, in the name of the class."""
        name = next((name for _, name in self.class_chain(vmt) if "<" in name), "")
        parts, depth = [""], 0
        for letter in name.partition("<")[2]:
            depth += (letter == "<") - (letter == ">")
            if depth < 0:
                break
            if letter == "," and depth == 0:
                parts.append("")
            else:
                parts[-1] += letter
        return [self.backend.find_type(re.sub(r"^[\w.]*\.", "", part.strip())) if part else None for part in parts]

    def fgl_container(self, field, arguments, is_map):
        """The unit FGL: the items are untyped memory, their type is a parameter of the event handlers."""
        count, items, item_size = field("FCount"), field("FList"), field("FItemSize")
        if count is None or items is None or item_size is None:
            return None
        count, data, size = self.load(count), self.pointer_of(items), self.load(item_size)
        if is_map:
            key_type = self.first_parameter_type(field("FOnKeyCompare")) or arguments[0]
            value_type = self.first_parameter_type(field("FOnDataCompare")) or arguments[-1]
            if key_type is None or value_type is None or field("FKeySize") is None:
                return None
            key_size = self.load(field("FKeySize"))

            def key(index):
                return Value(key_type, data + index * size)

            return Container(
                "map",
                count,
                lambda index: Value(value_type, data + index * size + key_size),
                key,
            )
        type_ = self.first_parameter_type(field("FOnCompare")) or arguments[0]
        type_ = type_ or Type(INTEGER, "item", min(size, 8))
        return Container("list", count, lambda index: Value(type_, data + index * size))

    @staticmethod
    def first_parameter_type(handler):
        if handler is None or handler.type.parameters is None:
            return None
        parameters = handler.type.parameters()
        return parameters[0] if parameters else None

    def generic_list(self, field, items):
        """TList<T>, TQueue<T> and TStack<T> of Generics.Collections."""
        low = self.load(field("FLow")) if field("FLow") else 0
        return Container(
            "list",
            self.load(field("FLength")) - low,
            lambda index: self.index(items, index + low, False),
        )

    def generic_dictionary(self, field, items):
        """The dictionaries with open addressing of Generics.Collections: the highest bit of the hash
        marks the slots in use."""
        slot_type = items.type.element
        pair = self.find_field(slot_type, "Pair") if slot_type is not None else None
        if pair is None or self.find_field(pair.type, "Key") is None or self.find_field(pair.type, "Value") is None:
            return None
        positions = []

        def part(index, name):
            if not positions:
                positions.extend(self.slots_in_use(items))
            if index >= len(positions):
                raise PascalError("invalid dictionary")
            slot = self.index(items, positions[index], False)
            return self.field_value(self.field_value(slot, "Pair"), name)

        count = self.load(field("FItemsLength"))
        return Container("map", count, lambda index: part(index, "Value"), lambda index: part(index, "Key"))

    def slots_in_use(self, items):
        start, length, size = self.pointer_of(items), self.array_length(items), self.element_size(items.type.element)
        block_length = max((1 << 20) // size, 1)
        for first in range(0, length, block_length):
            block = self.backend.read(start + first * size, min(block_length, length - first) * size)
            for index, highest_byte in enumerate(block[3::size]):
                if highest_byte & 0x80:
                    yield first + index

    # Text

    def show(self, value, limit=None, depth=0):
        """The value with Pascal syntax."""
        if value.text is not None:
            return value.text
        function = self.show_functions.get(value.kind)
        if function is None:
            return self.backend.fallback_text(value)
        return function(value, limit or self.MAX_STRING, depth)

    def short(self, value, limit=80):
        """Text for a label or a list. Never fails."""
        try:
            text = self.show(value, limit, 1)
        except PascalError as error:
            return "<%s>" % error
        return text if len(text) <= limit + 20 else text[:limit] + "..."

    def show_string(self, value, limit, _depth):
        text, cut = self.string_text(value, limit)
        return quote(text) + ("... (Length=%d)" % self.string_length(value) if cut else "")

    def show_char(self, value, *_):
        text = self.load(value)
        printable = value.type.size == 2 or 32 <= ord(text[0]) < 127
        return quote(text) if printable else "#%d" % ord(text[0])

    def show_currency(self, value, *_):
        if value.literal is not None:
            return format_float(value.literal)
        amount = int.from_bytes(self.raw(value, 8), "little", signed=True)
        text = "%s%d.%04d" % ("-" if amount < 0 else "", abs(amount) // 10000, abs(amount) % 10000)
        return text.rstrip("0").rstrip(".")

    def show_enumeration(self, value, *_):
        ordinal = self.load(value)
        return self.enumerator_name(value.type, ordinal) or "%s(%d)" % (value.type.name or "", ordinal)

    @staticmethod
    def enumerator_name(type_, ordinal):
        return next((name for name, value in type_.enumerators if value == ordinal), None)

    def set_text(self, type_, value):
        def name(ordinal):
            element = type_.element
            if element is None:
                return self.backend.set_element_name(type_, ordinal)
            if element.kind == ENUM:
                return self.enumerator_name(element, ordinal) or str(ordinal)
            return quote(chr(ordinal)) if element.kind == CHAR else str(ordinal)

        ranges = []
        for ordinal in sorted(value):
            if ranges and ordinal == ranges[-1][1] + 1:
                ranges[-1][1] = ordinal
            else:
                ranges.append([ordinal, ordinal])
        parts = []
        for low, high in ranges:
            if high - low >= 2:
                parts.append("%s..%s" % (name(low), name(high)))
            else:
                parts.extend(name(ordinal) for ordinal in range(low, high + 1))
        return "[%s]" % ", ".join(parts)

    def show_pointer(self, value, limit, _depth):
        pointer, element = self.pointer_of(value), value.type.element
        if pointer == 0:
            return "nil"
        if element is not None and element.kind == CHAR:
            try:
                text, cut = self.zero_terminated_text(pointer, element.size, limit)
            except PascalError:
                return "$%X <invalid>" % pointer
            return quote(text) + ("..." if cut else "")
        return "$%X" % pointer

    def show_class_reference(self, value, *_):
        vmt = self.pointer_of(value)
        if vmt == 0:
            return "nil"
        return "class of %s" % clean_generic(self.class_name(vmt)) if self.is_vmt(vmt) else "$%X" % vmt

    def show_interface(self, value, *_):
        pointer = self.pointer_of(value)
        if pointer == 0:
            return "nil"
        instance = self.interface_object(pointer)
        if not instance:
            return "$%X" % pointer
        class_name = clean_generic(self.class_name(self.pointer(instance)))
        return "%s in %s($%X)" % (value.type.name or "interface", class_name, instance)

    def show_procedure(self, value, *_):
        address = self.pointer_of(value)
        return "@%s" % self.backend.procedure_name(address) if address else "nil"

    def show_method(self, value, *_):
        code, instance = self.pointer(value.address), self.pointer(value.address + self.backend.pointer_size)
        if code == 0:
            return "nil"
        vmt = self.object_vmt(instance)
        owner = " of %s($%X)" % (clean_generic(self.class_name(vmt)), instance) if vmt else ""
        return self.backend.procedure_name(code) + owner

    def show_guid(self, value, *_):
        data = self.raw(value, 16)
        rest = data[8:10].hex().upper(), data[10:].hex().upper()
        return "{%08X-%04X-%04X-%s-%s}" % (struct.unpack("<IHH", data[:8]) + rest)

    def show_record(self, value, limit, depth):
        if is_open_array_item(value.type):
            return self.show(self.open_array_item(value), limit)
        if depth > 1:
            return "(...)"
        parts, offsets, size = [], set(), 0
        for _, field in self.members(value.type):
            if field.alias or field.offset in offsets:  # a property, or another case of a variant record
                continue
            offsets.add(field.offset)
            try:
                text = self.show(Value(field.type, value.address + field.offset), 60, depth + 1)
            except PascalError as error:
                text = "<%s>" % error
            parts.append("%s: %s" % (field.name, text))
            size += len(parts[-1])
            if size > 160:
                parts.append("...")
                break
        return "(%s)" % "; ".join(parts)

    def show_array(self, value, limit, depth):
        if self.is_char_array(value):
            return quote(self.char_array_text(value)[:limit])
        length = self.array_length(value)
        if value.kind == DYNAMIC_ARRAY and length == 0:
            return "[]"
        if depth > 1:
            return "[...]"
        low = value.type.low if value.kind == ARRAY else 0
        parts, size = [], 0
        for index in range(low, low + length):
            if size > 120 or len(parts) >= 24:
                parts.append("...")
                break
            try:
                parts.append(self.show(self.index(value, index, False), 40, depth + 1))
            except PascalError as error:
                parts.append("<%s>" % error)
            size += len(parts[-1])
        return ("" if value.kind == ARRAY else "Length=%d " % length) + "[%s]" % ", ".join(parts)

    def show_object(self, value, _limit, depth):
        instance = self.pointer_of(value)
        if instance == 0:
            return "nil"
        vmt = self.object_vmt(instance)
        if not vmt:
            return "%s($%X) <invalid object>" % (value.type.name or "", instance)
        text = "%s($%X)" % (clean_generic(self.class_name(vmt)), instance)
        if depth > 2:
            return text
        try:
            return text + self.object_details(value, instance, vmt, depth)
        except PascalError:
            return text

    def object_details(self, value, instance, vmt, depth):
        """What identifies the object at a glance: its message, number of items or name."""
        classes = {name.lower() for _, name in self.class_chain(vmt)}
        if "exception" in classes:
            return ": " + quote(self.exception_message(instance))
        container = self.container(value)
        if container is not None:
            return " Count=%d" % container.count
        if "tcomponent" in classes or depth == 0:
            for name in ("FName", "FCaption"):
                field = self.field_value(value, name)
                if field is not None and field.kind in STRINGS:
                    text, cut = self.string_text(field, 60)
                    if text:
                        return " %s=%s%s" % (name[1:], quote(text), "..." if cut else "")
        return ""

    def open_array_item(self, value):
        """The value of a TVarRec, an item of `array of const`."""
        type_code, data = self.unsigned(value.address, 4), value.address + self.backend.pointer_size
        size = self.backend.pointer_size
        in_place = {
            0: Type(INTEGER, "Integer", 4),
            1: Type(BOOLEAN, "Boolean", 1),
            2: Type(CHAR, "Char", 1),
            5: Type(POINTER, "Pointer", size),
            6: Type(POINTER, "PChar", size, element=Type(CHAR, "AnsiChar", 1)),
            7: Type(CLASS, "TObject", size),
            8: Type(CLASS_REFERENCE, "TClass", size),
            9: Type(CHAR, "WideChar", 2),
            10: Type(POINTER, "PWideChar", size, element=Type(CHAR, "WideChar", 2)),
            11: Type(ANSI_STRING, "AnsiString", size),
            14: Type(INTERFACE, "IInterface", size),
            15: Type(UNICODE_STRING, "WideString", size),
            18: Type(UNICODE_STRING, "UnicodeString", size),
        }
        by_reference = {
            3: Type(FLOAT, "Extended", 10 if self.backend.has_extended else 8),
            4: Type(SHORT_STRING, "ShortString", 256),
            12: Type(CURRENCY, "Currency", 8),
            13: Type(VARIANT, "Variant", 24 if size == 8 else 16),
            16: Type(INTEGER, "Int64", 8),
            17: Type(INTEGER, "QWord", 8, signed=False),
        }
        if type_code in in_place:
            return Value(in_place[type_code], data)
        if type_code in by_reference:
            return Value(by_reference[type_code], self.pointer(data))
        return text_value("TVarRec(%d)" % type_code)

    # Children

    def children(self, value, path=None):
        """[(name, Value, expression or None)]"""
        kind, type_ = value.kind, value.type
        if value.children is not None:
            return value.children() if callable(value.children) else value.children
        if value.text is not None:
            return []
        if kind == VARIANT:
            return self.children(self.variant_value(value))
        if kind in ARRAYS:
            return self.array_children(value, path)
        if kind in (RECORD, GUID, METHOD):
            if is_open_array_item(type_):
                return []
            return [
                (
                    field.name,
                    Value(field.type, value.address + field.offset),
                    "%s.%s" % (path, field.name) if path else None,
                )
                for _, field in self.members(type_)
                if not field.alias
            ]
        if kind == POINTER:
            pointer = self.pointer_of(value)
            if pointer == 0 or type_.element is None or type_.element.kind in (VOID, CHAR, UNKNOWN):
                return []
            target, path = Value(type_.element, pointer), "%s^" % path if path else None
            return self.children(target, path) if target.kind == RECORD else [("^", target, path)]
        if kind == INTERFACE:
            instance = self.object_of_interface(value)
            return self.children(instance) if instance else []
        if kind == CLASS:
            return self.object_children(value, path)
        return []

    def pages(self, first, count, label_of, child_at):
        """The children for the positions from `first`. More than a page of them are divided into groups, and only
        those of the groups that the user opens are read."""
        if count <= self.PAGE_SIZE:
            return [child_at(position) for position in range(first, first + count)]
        size = self.PAGE_SIZE
        while size * self.PAGE_SIZE < count:
            size *= self.PAGE_SIZE
        groups = []
        for start in range(first, first + count, size):
            length = min(size, first + count - start)
            children = lambda start=start, length=length: self.pages(start, length, label_of, child_at)
            label = "[%s..%s]" % (label_of(start), label_of(start + length - 1))
            groups.append((label, text_value("", children), None))
        return groups

    def array_children(self, value, path):
        names = value.type.index_names or {}

        def label_of(index):
            return str(names.get(index, index)) if value.type.low_known else "low + %d" % index

        def child_at(index):
            label = "[%s]" % label_of(index)
            return label, self.index(value, index, False), path + label if path else None

        low = value.type.low if value.kind == ARRAY else 0
        return self.pages(low, self.array_length(value), label_of, child_at)

    def container_children(self, container, path):
        def child_at(position):
            label = "[%d]" % position
            if container.kind == "map":
                label = self.short(container.extra(position))
            key = label if container.kind == "map" else position
            return label, container.item(position), "%s[%s]" % (path, key) if path else None

        return self.pages(0, container.count, str, child_at)


    def object_children(self, value, path):
        instance = self.pointer_of(value)
        if not self.object_vmt(instance):
            return []
        type_ = self.runtime_type(value)
        cast = path
        declared, runtime = value.type.name or "", type_.runtime_name or type_.name or ""
        if path and runtime.lower() != declared.lower() and re.match(r"\w+$", runtime):
            cast = "%s(%s)" % (runtime, path)
        children = []
        try:
            container = self.container(value)
        except PascalError:
            container = None
        if container is not None:
            children += self.container_children(container, path)
        foundation, foundation_name = [], None
        for level, owner in enumerate(type_.ancestry()):
            fields = [
                (field.name, Value(field.type, instance + field.offset), "%s.%s" % (cast, field.name) if cast else None)
                for field in owner.fields
                if not field.alias and not field.name.lstrip("$").lower().startswith(("_vptr", "_monitordata"))
            ]
            name = (owner.name or "").lower()
            if container is not None or (name in FOUNDATION_CLASSES and (level > 0 or name != "tobject")):
                foundation += fields
                foundation_name = foundation_name or clean_generic(owner.name)
            else:
                children += fields
        if foundation:
            label = "(%s)" % ("fields" if container is not None else foundation_name)
            children.append((label, text_value("", foundation), None))
        return children

    def has_children(self, value):
        """Whether `children` returns something, without decoding them."""
        kind, element = value.kind, value.type.element
        if value.children is not None:
            return callable(value.children) or bool(value.children)
        if value.text is not None:
            return False
        try:
            if kind in ARRAYS:
                return not self.is_char_array(value) and self.array_length(value) > 0
            if kind == RECORD:
                return not is_open_array_item(value.type)
            if kind == POINTER:
                return element is not None and element.kind not in (VOID, CHAR, UNKNOWN) and self.pointer_of(value) != 0
            if kind == CLASS:
                return self.object_vmt(self.pointer_of(value)) != 0
            if kind == INTERFACE:
                pointer = self.pointer_of(value)
                return pointer != 0 and self.interface_object(pointer) != 0
            if kind == VARIANT:
                return self.variant_type(value) & VARIANT_ARRAY != 0
        except PascalError:
            pass
        return False

    # Names of types

    def type_label(self, value):
        type_ = value.type
        name = type_.runtime_name or type_.name
        if type_.kind == CLASS and name and "$" in name:  # a specialization: the VMT has its real name
            try:
                name = self.class_name(self.object_vmt(self.pointer_of(value))) or name
            except PascalError:
                pass
        return clean_generic(name) if name else self.type_name(type_)

    def type_name(self, type_):
        if type_ is None:
            return "?"
        kind = type_.kind
        if type_.runtime_name or type_.name:
            return clean_generic(type_.runtime_name or type_.name)
        if kind == VOID:
            return ""
        if kind == ARRAY:
            return "array[%s..%s] of %s" % (type_.low, type_.high, self.type_name(type_.element))
        if kind in (DYNAMIC_ARRAY, OPEN_ARRAY):
            return "array of %s" % self.type_name(type_.element)
        if kind == POINTER:
            return "^%s" % self.type_name(type_.element) if type_.element else "Pointer"
        if kind == SHORT_STRING:
            return "String[%d]" % (type_.size - 1) if type_.size < 256 else "ShortString"
        return kind


def is_open_array_item(type_):
    return (type_.name or "").lower() == "tvarrec"


def without_partial_character(data):
    """UTF-8 text cut at any byte, without the incomplete character at the end."""
    while data and data[-1] & 0xC0 == 0x80:
        data = data[:-1]
    return data[:-1] if data and data[-1] & 0xC0 == 0xC0 else data
