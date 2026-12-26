"""Evaluates Pascal expressions on the values of the debuggee.

The operators, casts and the usual functions of the runtime library are computed
here. The debuggee only runs code for property getters and other functions, when
the Evaluator allows it.
"""

import re
import struct

from pascal_sources import SOURCES
from pascal_types import (
    ANSI_STRING,
    ARRAY,
    BOOLEAN,
    CHAR,
    CLASS,
    CLASS_REFERENCE,
    CURRENCY,
    DATETIME,
    DYNAMIC_ARRAY,
    ENUM,
    FLOAT,
    INT64_TYPE,
    INTEGER,
    INTERFACE,
    NUMBERS,
    ORDINALS,
    POINTER,
    POINTERS,
    PROCEDURE,
    RECORD,
    SET,
    SHORT_STRING,
    STRINGS,
    UNICODE_STRING,
    VARIANT,
    VOID,
    VOID_TYPE,
    WIDE_STRING,
    CallsDisabled,
    PascalError,
    Type,
    Value,
    builtin_type,
    character,
    clean_generic,
    format_datetime,
    format_float,
    literal,
    text_value,
)

MASK_64 = 0xFFFFFFFFFFFFFFFF

# TObject methods whose Self is a class reference. The runtime library usually has no DWARF.
TOBJECT_CLASS_METHODS = frozenset({
    "initinstance",
    "newinstance",
    "freeinstance",
    "classtype",
    "classname",
    "classnameis",
    "classparent",
    "classinfo",
    "instancesize",
    "inheritsfrom",
    "getinterface",
    "getinterfaceentry",
    "getinterfacetable",
    "unitname",
    "qualifiedclassname",
    "methodaddress",
    "methodname",
    "safecallexception",
})

TOKEN = re.compile(
    r"""\s*(?:
    (?P<exception>\$exception\b)
  | (?P<float>\d+\.\d+(?:e[+-]?\d+)?|\d+e[+-]?\d+)
  | (?P<hexadecimal>\$[0-9a-f_]+|0x[0-9a-f]+)
  | (?P<binary>%[01_]+)
  | (?P<octal>&[0-7]+(?![a-z_]))
  | (?P<integer>\d[\d_]*)
  | (?P<string>(?:'(?:[^']|'')*'|\#\$?[0-9a-f]+)+)
  | (?P<identifier>&?[a-z_\u0080-\uffff][\w$]*)
  | (?P<operator>:=|<>|<=|>=|><|<<|>>|\.\.|[-+*/=<>()\[\].,^@:])
)""",
    re.X | re.I,
)
STRING_PART = re.compile(r"'((?:[^']|'')*)'|#(\$?)([0-9a-f]+)", re.I)
KEYWORDS = {"div", "mod", "and", "or", "xor", "not", "shl", "shr", "in", "is", "as", "nil"}


def string_constant(text):
    """'It''s'#13#$0A -> the text"""
    parts = []
    for quoted, hexadecimal, code in STRING_PART.findall(text):
        parts.append(chr(int(code, 16 if hexadecimal else 10)) if code else quoted.replace("''", "'"))
    return "".join(parts)


NUMBER_PARSERS = {
    "float": float,
    "hexadecimal": lambda text: int(text[1:] if text[0] == "$" else text[2:], 16),
    "binary": lambda text: int(text[1:], 2),
    "octal": lambda text: int(text[1:], 8),
    "integer": int,
}


def tokenize(text):
    """[(kind, value)] with the kinds number, string, identifier, keyword, operator and end."""
    text = text.strip().rstrip("; \t\r\n")
    tokens, position = [], 0
    while position < len(text):
        match = TOKEN.match(text, position)
        if not match:
            raise PascalError("unexpected character '%s'" % text[position:].strip()[:1])
        kind, token = match.lastgroup, match.group(match.lastgroup)
        if kind in NUMBER_PARSERS:
            tokens.append(("number", NUMBER_PARSERS[kind](token.replace("_", ""))))
        elif kind == "string":
            tokens.append(("string", string_constant(token)))
        elif kind == "identifier" and token.lower() in KEYWORDS:
            tokens.append(("keyword", token.lower()))
        elif kind in ("identifier", "exception"):
            tokens.append(("identifier", token.lstrip("&")))
        else:
            tokens.append(("operator", token))
        position = match.end()
    tokens.append(("end", "end of expression"))
    return tokens


class Parser:
    """Builds a tree of tuples: (node name, operands...). The evaluator has a method for each name."""

    def __init__(self, text):
        self.tokens = tokenize(text)
        self.position = 0

    def parse(self):
        tree = self.expression()
        if self.accept(":="):
            tree = ("assignment", tree, self.expression())
        kind, value = self.tokens[self.position]
        if kind != "end":
            raise PascalError("unexpected '%s'" % value)
        return tree

    def next(self):
        token = self.tokens[self.position]
        if token[0] != "end":
            self.position += 1
        return token

    def accept(self, *symbols):
        kind, value = self.tokens[self.position]
        if kind in ("operator", "keyword") and value in symbols:
            self.position += 1
            return value
        return None

    def expect(self, symbol):
        if not self.accept(symbol):
            raise PascalError("'%s' expected" % symbol)

    def binary(self, operand, *operators):
        left = operand()
        while True:
            operator = self.accept(*operators)
            if not operator:
                return left
            operator = {"<<": "shl", ">>": "shr"}.get(operator, operator)
            left = ("binary", operator, left, operand())

    def expression(self):
        return self.binary(self.simple_expression, "=", "<>", "<", ">", "<=", ">=", "in", "is")

    def simple_expression(self):
        return self.binary(self.term, "+", "-", "or", "xor", "><")

    def term(self):
        return self.binary(self.factor, "*", "/", "div", "mod", "and", "shl", "shr", "<<", ">>", "as")

    def factor(self):
        operator = self.accept("not", "-", "+", "@")
        if operator:
            return ("unary", operator, self.factor())
        return self.selectors(self.primary())

    def primary(self):
        kind, value = self.next()
        if kind in ("number", "string", "identifier"):
            return (kind, value)
        if value == "nil":
            return ("nil",)
        if value == "(" and kind == "operator":
            tree = self.expression()
            self.expect(")")
            return tree
        if value == "[" and kind == "operator":
            return ("set", self.arguments("]", self.set_item))
        raise PascalError("unexpected '%s'" % value)

    def set_item(self):
        low = self.expression()
        return low, self.expression() if self.accept("..") else None

    def arguments(self, end, item=None):
        items = []
        if self.accept(end):
            return items
        while True:
            items.append((item or self.expression)())
            if self.accept(end):
                return items
            self.expect(",")

    def selectors(self, tree):
        while True:
            if self.accept("."):
                kind, value = self.next()
                if kind not in ("identifier", "keyword"):
                    raise PascalError("identifier expected after '.'")
                tree = ("member", tree, value)
            elif self.accept("^"):
                tree = ("dereference", tree)
            elif self.accept("["):
                tree = ("index", tree, self.arguments("]"))
            elif self.accept("("):
                tree = ("call", tree, self.arguments(")"))
            else:
                return tree


# What a part of an expression can be besides a Value.


class TypeReference:
    def __init__(self, type_):
        self.type = type_


class UnitReference:
    def __init__(self, name):
        self.name = name


class ProcedureReference:
    """One or more overloaded procedures, with the instance when they are methods."""

    def __init__(self, name, candidates, instance=None):
        self.name = name
        self.candidates = candidates
        self.instance = instance


class ContainerMember:
    """An indexed property of a well known class, like Keys of a dictionary."""

    def __init__(self, container, name):
        self.container = container
        self.name = name


CONTAINER_MEMBERS = {
    "count", "items", "strings", "objects", "text", "keys", "data", "values", "names", "commatext"
}  # fmt: skip

# Getters of properties whose units usually have neither debug information nor sources.
KNOWN_GETTERS = {
    ("tstrings", "text"): "GetTextStr",
    ("tstrings", "commatext"): "GetCommaText",
    ("tstrings", "delimitedtext"): "GetDelimitedText",
    ("tstrings", "values"): "GetValue",
    ("tstrings", "names"): "GetName",
    ("tstrings", "objects"): "GetObject",
    ("tstrings", "strings"): "Get",
    ("tstrings", "valuefromindex"): "GetValueFromIndex",
    ("tcollection", "items"): "GetItem",
    ("tstream", "size"): "GetSize",
    ("tstream", "position"): "GetPosition",
}


class Evaluator:
    def __init__(self, reader, allow_calls=False, allow_assignment=False):
        self.reader = reader
        self.backend = reader.backend
        self.allow_calls = allow_calls
        self.allow_assignment = allow_assignment

    def evaluate(self, text):
        """The Value of an expression. The only exception it raises is PascalError."""
        try:
            expression, _, number_format = text.rpartition(",")
            if not expression.strip() or number_format.strip() not in ("x", "h", "d", "b"):
                return self.value_of(Parser(text).parse())
            return self.format_number(self.value_of(Parser(expression).parse()), number_format.strip())
        except PascalError:
            raise
        except (ValueError, TypeError, ArithmeticError, LookupError, AttributeError, RuntimeError) as error:
            raise PascalError(str(error) or type(error).__name__)

    def format_number(self, value, number_format):
        number = self.reader.load(value)
        if isinstance(number, str) and len(number) == 1:
            number = ord(number)
        if not isinstance(number, int):
            return value
        if number_format == "d":
            return literal(int(number))
        bits = int(number) & ((1 << (value.type.size or 8) * 8) - 1)
        text = "%%%s" % bin(bits)[2:] if number_format == "b" else "$%X" % bits
        return Value(value.type, value.address, value.literal, text)

    def value_of(self, tree):
        return self.as_value(self.resolve(tree))

    def resolve(self, tree):
        """A Value or one of the references above."""
        return getattr(self, "resolve_" + tree[0])(*tree[1:])

    def as_value(self, resolved):
        if isinstance(resolved, Value):
            return resolved
        if isinstance(resolved, TypeReference):
            if resolved.type.kind == CLASS:
                vmt = self.class_vmt(resolved.type)
                if vmt:
                    return Value(
                        Type(CLASS_REFERENCE, "TClass", self.backend.pointer_size),
                        literal=vmt,
                    )
            return text_value("type %s" % self.reader.type_name(resolved.type))
        if isinstance(resolved, ProcedureReference):
            return self.call(resolved, [])
        if isinstance(resolved, UnitReference):
            raise PascalError("%s is a unit" % resolved.name)
        raise PascalError("%s needs an index" % resolved.name)

    def resolve_number(self, number):
        return literal(number)

    def resolve_string(self, text):
        return character(text) if len(text) == 1 else literal(text)

    def resolve_nil(self):
        return literal(None)

    def resolve_set(self, items):
        ordinals, element = set(), None
        for low_tree, high_tree in items:
            value = self.value_of(low_tree)
            element = element or value.type
            low = self.ordinal(value)
            high = self.ordinal(self.value_of(high_tree)) if high_tree else low
            if high - low > 65535:
                raise PascalError("the set is too large")
            ordinals.update(range(low, high + 1))
        if element is None or element.kind not in (ENUM, CHAR):
            element = INT64_TYPE
        return Value(Type(SET, "set", 32, element=element), literal=frozenset(ordinals))

    def resolve_identifier(self, name):
        lower = name.lower()
        if lower in ("true", "false"):
            return literal(lower == "true")
        value = self.backend.lookup(name)
        if value is not None:
            return value
        instance = self.backend.lookup("Self")
        if instance is not None and instance.kind in (CLASS, RECORD, POINTER):
            try:
                member = self.member(instance, name)
            except PascalError:
                member = None
            if member is not None:
                return member
        if lower == "result":
            raise PascalError("Result is not available here")
        type_ = self.type_named(name)
        if type_ is not None:
            return TypeReference(type_)
        candidates = self.backend.find_procedures(name)
        if candidates:
            return ProcedureReference(name, candidates)
        if self.backend.is_unit(name):
            return UnitReference(name)
        raise PascalError("Identifier not found: %s" % name)

    def type_named(self, name):
        return self.backend.find_type(name) or builtin_type(name, self.backend.pointer_size)

    def class_vmt(self, type_):
        name = (type_.runtime_name or type_.name or "").split("<")[0]
        if not name:
            return 0
        try:
            from pascal_gdb_symbols import SYMBOLS, symbol_address
        except ImportError:
            return 0
        SYMBOLS.update()
        units = list(SYMBOLS.type_units.get(name.upper(), []))
        visible = getattr(self.backend, "visible_units", None)
        if visible is not None:
            units.extend(visible())
        for unit in units:
            for symbol in (
                "VMT_$%s_$$_%s" % (unit.upper(), name.upper()),
                "VMT_$P$%s_$$_%s" % (unit.upper(), name.upper()),
            ):
                address = symbol_address(symbol)
                if address:
                    return address
        return 0

    def method_uses_class_reference(self, procedure):
        try:
            import gdb
        except ImportError:
            return False
        try:
            # Mangled linker names are not GDB symbols; the DWARF of the function is at its address.
            block = gdb.block_for_pc(procedure.address)
            function = block.function if block is not None else None
            if function is not None and function.type is not None:
                fields = function.type.fields()
                if fields:
                    type_name = fields[0].type.name or str(fields[0].type)
                    return "__vtbl_ptr_type" in type_name or "vtbl" in type_name.lower()
            # The runtime library is usually built without debug information.
            name = (procedure.signature or "").partition("$$")[0].split("$", 1)[0].lower()
            return name in TOBJECT_CLASS_METHODS
        except (RuntimeError, AttributeError, TypeError, gdb.error):
            return False

    # Members

    def resolve_member(self, tree, name):
        owner = self.resolve(tree)
        if isinstance(owner, UnitReference):
            return self.unit_member(owner.name, name)
        if isinstance(owner, TypeReference):
            member = None
            if owner.type.kind == ENUM:
                ordinals = [ordinal for text, ordinal in owner.type.enumerators if text.lower() == name.lower()]
                member = Value(owner.type, literal=ordinals[0]) if ordinals else None
            elif owner.type.kind == CLASS:
                member = self.backend.lookup_static(owner.type, name)
                if member is None:
                    vmt = self.class_vmt(owner.type)
                    if vmt:
                        class_reference = Value(
                            Type(CLASS_REFERENCE, "TClass", self.backend.pointer_size),
                            literal=vmt,
                        )
                        methods = self.backend.find_methods(
                            self.reader.type_name(owner.type), name
                        )
                        if methods:
                            member = ProcedureReference(name, methods, class_reference)
                        if member is None:
                            member = self.class_reference_member(class_reference, name.lower())
            owner_name = self.reader.type_name(owner.type)
        else:
            owner = self.as_value(owner)
            member = self.member(owner, name)
            owner_name = self.reader.type_label(owner)
        if member is None:
            raise PascalError("%s has no member '%s'" % (owner_name, name))
        return member

    def unit_member(self, unit, name):
        value = self.backend.lookup(name, unit=unit)
        if value is not None:
            return value
        type_ = self.type_named(name)
        if type_ is not None:
            return TypeReference(type_)
        candidates = self.backend.find_procedures(name, unit=unit)
        if candidates:
            return ProcedureReference(name, candidates)
        full_name = "%s.%s" % (unit, name)
        if self.backend.is_unit(full_name):
            return UnitReference(full_name)
        raise PascalError("Identifier not found: %s" % full_name)

    def member(self, value, name):
        """A field, property, method or class variable, or None."""
        if value.kind == POINTER and value.type.element and value.type.element.kind in (RECORD, CLASS):
            pointer = self.reader.pointer_of(value)
            if pointer == 0:
                raise PascalError("nil pointer")
            value = Value(value.type.element, pointer)
        field = self.reader.field_value(value, name)
        if field is None and value.kind in (CLASS, RECORD):
            field = self.backend.lookup_static(value.type, name)
        if field is not None:
            return field
        if value.kind == INTERFACE:
            instance = self.reader.object_of_interface(value)
            if instance is None:
                raise PascalError("nil interface")
            return self.member(instance, name)
        if value.kind == CLASS_REFERENCE:
            return self.class_reference_member(value, name.lower())
        if value.kind == CLASS:
            if self.reader.pointer_of(value) == 0:
                raise PascalError("nil object")
            return self.object_member(value, name)
        if value.kind == RECORD:
            return self.record_member(value, name)
        return None

    def class_reference_member(self, value, name):
        vmt = self.reader.pointer_of(value)
        if name == "classname":
            return literal(clean_generic(self.reader.class_name(vmt)))
        if name == "classparent":
            return Value(value.type, literal=self.reader.parent_vmt(vmt))
        if name == "instancesize":
            return literal(self.reader.signed(vmt, self.backend.pointer_size))
        return None

    def record_member(self, value, name):
        property_ = self.source_property(value.type, name)
        if property_ is not None:
            field = self.reader.field_value(value, property_.read.split(".")[0])
            if field is not None:
                return field
        candidates = self.backend.find_methods(value.type.name or "", property_.read if property_ else name)
        if not candidates or value.address is None:
            return None
        instance = Value(Type(POINTER, "Self", self.backend.pointer_size), literal=value.address)
        return ProcedureReference(name, candidates, instance)

    def object_member(self, value, name):
        """A member of an instance that is not a field."""
        reader, lower = self.reader, name.lower()
        instance = reader.pointer_of(value)
        vmt = reader.object_vmt(instance)
        classes = [class_name for _, class_name in reader.class_chain(vmt)]
        ancestors = [clean_generic(class_name).lower() for class_name in classes]
        if classes and lower == "classname":
            return literal(clean_generic(classes[0]))
        if classes and lower == "classtype":
            return Value(Type(CLASS_REFERENCE, "TClass", self.backend.pointer_size), literal=vmt)
        if lower == "message" and "exception" in ancestors:
            return literal(reader.exception_message(instance))
        if lower in CONTAINER_MEMBERS:
            container = reader.container(value)
            member = self.container_member(container, lower) if container is not None else None
            if member is not None:
                return member
        property_ = self.source_property(reader.runtime_type(value), name)
        if property_ is not None:
            first, *rest = property_.read.split(".")
            field = reader.field_value(value, first)
            if field is not None:
                for part in rest:
                    field = self.as_value(self.resolve_member_of(field, part))
                return field
        return self.getter(value, instance, classes, ancestors, name, property_)

    def resolve_member_of(self, value, name):
        member = self.member(value, name)
        if member is None:
            raise PascalError("%s has no member '%s'" % (self.reader.type_label(value), name))
        return member

    def getter(self, value, instance, classes, ancestors, name, property_):
        """The method `name`, or the one that reads the property `name`."""
        names = [property_.read] if property_ is not None else []
        names += [
            KNOWN_GETTERS[key]
            for key in ((class_name, name.lower()) for class_name in ancestors)
            if key in KNOWN_GETTERS
        ]
        names.append(name)
        if property_ is None:
            names += ["Get" + name, "Get_" + name, "DoGet" + name]
        for method in names:
            for class_name in classes:
                candidates = self.backend.find_methods(class_name, method)
                if candidates:
                    self_value = instance
                    if self.method_uses_class_reference(candidates[0]):
                        self_value = self.reader.object_vmt(instance) or instance
                    reference = ProcedureReference(
                        method, candidates, Value(value.type, literal=self_value)
                    )
                    if property_ is not None and property_.index:
                        return self.call(reference, [self.value_of(Parser(property_.index).parse())])
                    return reference
        return None

    def source_property(self, type_, name):
        """The declaration of a property that can be read, from the source of the unit."""
        for owner in type_.ancestry():
            declaration = self.source_class(owner)
            property_ = declaration.properties.get(name.lower()) if declaration else None
            if property_ is not None and property_.read:
                return property_
        return None

    def source_class(self, type_):
        path = self.backend.unit_source(type_)
        return SOURCES.find_class(path, clean_generic(type_.name or "").replace("<>", "")) if path else None

    def resolve_dereference(self, tree):
        value = self.value_of(tree)
        if value.kind == CLASS:
            return value
        if value.kind != POINTER:
            raise PascalError("pointer expected")
        pointer = self.reader.pointer_of(value)
        if pointer == 0:
            raise PascalError("nil pointer")
        if value.type.element is None or value.type.element.kind == VOID:
            return Value(VOID_TYPE, pointer, text="untyped memory at $%X" % pointer)
        return Value(value.type.element, pointer)

    # Indexes

    def resolve_index(self, tree, arguments):
        return self.index(self.resolve(tree), [self.value_of(argument) for argument in arguments])

    def index(self, indexed, indexes):
        if isinstance(indexed, ContainerMember):
            return self.container_item(indexed.container, indexed.name, indexes[0])
        if isinstance(indexed, ProcedureReference):
            return self.call(indexed, indexes)
        value = self.as_value(indexed)
        for position, index in enumerate(indexes):
            if value.kind == CLASS:
                container = self.reader.container(value)
                if container is None:
                    name = self.default_property(value)
                    return self.index(self.resolve_member_of(value, name), indexes[position:])
                value = self.container_item(container, "default", index)
            elif value.kind == VARIANT:
                value = self.reader.variant_item(value, self.ordinal(index))
            else:
                value = self.reader.index(value, self.ordinal(index))
        return value

    def default_property(self, value):
        for owner in self.reader.runtime_type(value).ancestry():
            declaration = self.source_class(owner)
            for property_ in declaration.properties.values() if declaration else ():
                if property_.is_default:
                    return property_.name
        raise PascalError("%s has no default property" % self.reader.type_label(value))

    def container_member(self, container, name):
        if name == "count":
            return literal(container.count)
        if container.kind == "strings" and name in ("text", "commatext"):
            if container.count > self.reader.MAX_SEARCHED:
                raise PascalError("too many lines")
            lines = [self.reader.load(container.item(index)) for index in range(container.count)]
            return literal("".join(line + "\n" for line in lines) if name == "text" else ",".join(lines))
        members = (
            ("strings", "objects", "values", "names") if container.kind == "strings" else ("items", "keys", "data")
        )
        return ContainerMember(container, name) if name in members else None

    def container_item(self, container, member, index):
        load, searched = self.reader.load, min(container.count, self.reader.MAX_SEARCHED)
        if container.kind == "map" and (member in ("default", "items") or member == "data" and index.kind in STRINGS):
            key = load(index)
            for position in range(searched):
                if load(container.extra(position)) == key:
                    return container.item(position)
            where = " in the first %d items" % searched if searched < container.count else ""
            raise PascalError("key not found" + where)
        if container.kind == "strings" and member == "values":
            wanted = load(index).lower()
            for position in range(searched):
                name, separator, text = load(container.item(position)).partition("=")
                if separator and name.lower() == wanted:
                    return literal(text)
            return literal("")
        position = self.ordinal(index)
        if not 0 <= position < container.count:
            raise PascalError("index %d out of range 0..%d" % (position, container.count - 1))
        if member in ("objects", "keys"):
            return container.extra(position)
        item = container.item(position)
        return literal(load(item).partition("=")[0]) if member == "names" else item

    # Calls and casts

    def resolve_call(self, tree, arguments):
        if tree[0] == "identifier" and tree[1].lower() in INTRINSICS and self.backend.lookup(tree[1]) is None:
            return literal(INTRINSICS[tree[1].lower()](self, arguments))
        called = self.resolve(tree)
        values = [self.value_of(argument) for argument in arguments]
        if isinstance(called, TypeReference):
            if len(values) != 1:
                raise PascalError("a cast needs one value")
            return self.cast(values[0], called.type)
        if isinstance(called, ProcedureReference):
            return self.call(called, values)
        if isinstance(called, Value) and called.kind == PROCEDURE:
            procedure = self.backend.procedure_at(self.reader.pointer_of(called))
            return self.call(ProcedureReference("the function", [procedure]), values)
        raise PascalError("not a function")

    def call(self, reference, arguments):
        if not self.allow_calls:
            text = "%s needs a function call: evaluate it in the console or add it to the watches"
            raise CallsDisabled(text % reference.name)
        procedure = self.backend.choose_overload(reference.candidates, arguments)
        return self.backend.call(procedure, reference.instance, arguments)

    def cast(self, value, type_):
        reader, kind = self.reader, type_.kind
        if kind in ORDINALS and value.kind in ORDINALS + POINTERS:
            return self.cast_to_ordinal(value, type_)
        if kind in POINTERS and value.kind in POINTERS + (ANSI_STRING, UNICODE_STRING, WIDE_STRING, DYNAMIC_ARRAY):
            return Value(type_, literal=reader.pointer_of(value))
        if kind in POINTERS and value.kind == INTEGER:
            return Value(type_, literal=reader.load(value))
        if kind in STRINGS:
            if value.kind in STRINGS + (CHAR, VARIANT):
                return literal(str(reader.load(value)))
            if value.kind == POINTER:
                pointer, element = reader.pointer_of(value), value.type.element
                if element is not None and element.kind == CHAR:
                    return literal(reader.zero_terminated_text(pointer, element.size, 65536)[0])
                return Value(type_, register=pointer.to_bytes(self.backend.pointer_size, "little"))
        if kind in (FLOAT, DATETIME, CURRENCY) and value.kind in NUMBERS + (VARIANT,):
            return Value(type_, literal=float(reader.load(value)))
        if value.kind == VARIANT:
            return self.cast(reader.variant_value(value), type_)
        if value.address is not None:
            return Value(type_, value.address)
        raise PascalError("cannot cast %s to %s" % (reader.type_label(value), reader.type_name(type_)))

    def cast_to_ordinal(self, value, type_):
        number = self.reader.pointer_of(value) if value.kind in POINTERS else self.ordinal(value)
        bits = 8 * type_.size
        number &= (1 << bits) - 1
        if type_.kind == INTEGER and type_.signed and number >> (bits - 1):
            number -= 1 << bits
        if type_.kind == CHAR:
            return Value(type_, literal=chr(number))
        return Value(type_, literal=bool(number) if type_.kind == BOOLEAN else number)

    # Operators

    def ordinal(self, value):
        loaded = self.reader.load(value)
        if isinstance(loaded, str) and len(loaded) == 1:
            return ord(loaded)
        if isinstance(loaded, int):
            return int(loaded)
        raise PascalError("ordinal expected")

    def resolve_unary(self, operator, tree):
        if operator == "@":
            return self.address_of(self.resolve(tree))
        value = self.reader.load(self.value_of(tree))
        if operator == "not":
            return literal(not value if isinstance(value, bool) else ~int(value))
        if isinstance(value, (str, frozenset)):
            raise PascalError("number expected")
        return literal(-value if operator == "-" else value)

    def address_of(self, resolved):
        size = self.backend.pointer_size
        if isinstance(resolved, ProcedureReference):
            return Value(Type(POINTER, "CodePointer", size), literal=resolved.candidates[0].address)
        value = self.as_value(resolved)
        if value.address is None:
            raise PascalError("the expression has no address")
        return Value(Type(POINTER, None, size, element=value.type), literal=value.address)

    def resolve_binary(self, operator, left_tree, right_tree):
        if operator in ("is", "as"):
            return self.class_operator(operator, self.value_of(left_tree), self.resolve(right_tree))
        left = self.value_of(left_tree)
        left_value = self.reader.load(left)
        if isinstance(left_value, bool) and (operator, left_value) in (("and", False), ("or", True)):
            return literal(left_value)
        right = self.value_of(right_tree)
        right_value = self.reader.load(right)
        if operator == "in":
            return literal(self.ordinal(left) in right_value)
        if isinstance(left_value, frozenset) and isinstance(right_value, frozenset):
            return self.set_operator(operator, left, left_value, right, right_value)
        mixed = isinstance(left_value, (str, frozenset)) != isinstance(right_value, (str, frozenset))
        if mixed or isinstance(left_value, str) != isinstance(right_value, str):
            names = self.reader.type_label(left), operator, self.reader.type_label(right)
            raise PascalError("type mismatch: %s %s %s" % names)
        if operator in COMPARISONS:
            return literal(COMPARISONS[operator](left_value, right_value))
        if isinstance(left_value, str):
            if operator == "+":
                return literal(left_value + right_value)
            raise PascalError("operator %s is not valid for strings" % operator)
        if operator in ("+", "-", "*", "/"):
            return self.arithmetic(operator, left, left_value, right, right_value)
        if isinstance(left_value, float) or isinstance(right_value, float):
            raise PascalError("integer expected")
        both_boolean = isinstance(left_value, bool) and isinstance(right_value, bool)
        if both_boolean and operator not in ("and", "or", "xor"):
            raise PascalError("operator %s is not valid for Boolean" % operator)
        result = integer_operator(operator, int(left_value), int(right_value))
        return literal(bool(result) if both_boolean else result)

    def class_operator(self, operator, value, class_):
        if isinstance(class_, TypeReference):
            type_, class_name = class_.type, class_.type.runtime_name or class_.type.name
        elif isinstance(class_, Value) and class_.kind == CLASS_REFERENCE:
            type_, class_name = value.type, self.reader.class_name(self.reader.pointer_of(class_))
        else:
            raise PascalError("class expected")
        instance = self.reader.pointer_of(value)
        if value.kind == INTERFACE and instance:
            instance = self.reader.interface_object(instance)
        matches = instance != 0 and self.reader.is_instance(instance, class_name)
        if operator == "is":
            return literal(matches)
        if instance and not matches:
            actual = self.reader.class_name(self.reader.object_vmt(instance))
            raise PascalError("Invalid type cast: %s is not %s" % (actual, class_name))
        return Value(type_, literal=instance)

    def set_operator(self, operator, left, left_value, right, right_value):
        if operator in ("=", "<>", "<=", ">="):  # of Python sets too, "<=" is "is contained in"
            return literal(COMPARISONS[operator](left_value, right_value))
        if operator not in SET_OPERATORS:
            raise PascalError("operator %s is not valid for sets" % operator)
        type_ = right.type if left.type.name in (None, "set") else left.type
        type_ = Type(SET, type_.name, type_.size, element=type_.element, native=type_.native)
        return Value(type_, literal=frozenset(SET_OPERATORS[operator](left_value, right_value)))

    def arithmetic(self, operator, left, left_value, right, right_value):
        if operator == "/":
            if right_value == 0:
                raise PascalError("division by zero")
            return literal(left_value / right_value)
        if operator != "*" and left.kind == POINTER and right.kind == INTEGER:
            element = left.type.element
            step = self.reader.element_size(element) if element is not None and element.kind != VOID else 1
            offset = right_value * step
            return Value(left.type, literal=left_value + (offset if operator == "+" else -offset))
        if operator == "*":
            result = left_value * right_value
        else:
            result = left_value + right_value if operator == "+" else left_value - right_value
        date = next((value.type for value in (left, right) if value.kind == DATETIME), None)
        return Value(date, literal=float(result)) if date else literal(result)

    # Assignment

    def resolve_assignment(self, target, source):
        if not self.allow_assignment:
            raise PascalError("assignment is not allowed here")
        return self.assign(self.value_of(target), self.value_of(source))

    def assign(self, target, source):
        if target.address is None:
            raise PascalError("this value cannot be changed")
        if target.kind in (ANSI_STRING, UNICODE_STRING):
            text = self.reader.load(source)
            if not isinstance(text, str):
                raise PascalError("string expected")
            self.backend.assign_string(target, text)
        elif target.kind == FLOAT and target.type.size == 10:
            self.backend.write_extended(target.address, float(self.reader.load(source)))
        else:
            self.backend.write(target.address, self.encode(target, self.reader.load(source)))
        return target

    def encode(self, target, value):
        """The bytes of a Python value in the type of a variable."""
        kind, size = target.kind, target.type.size
        if kind in ORDINALS:
            number = ord(value) if isinstance(value, str) and len(value) == 1 else value
            if isinstance(number, int):
                return (int(number) & ((1 << size * 8) - 1)).to_bytes(size, "little")
        elif kind in (FLOAT, DATETIME) and not isinstance(value, str):
            return struct.pack("<f" if size == 4 else "<d", float(value))
        elif kind == CURRENCY and not isinstance(value, str):
            return int(round(float(value) * 10000)).to_bytes(8, "little", signed=True)
        elif kind == SET and isinstance(value, frozenset):
            return sum(1 << ordinal for ordinal in value).to_bytes(size, "little")
        elif kind == SHORT_STRING and isinstance(value, str):
            text = value.encode("utf-8")[: size - 1]
            if size == 256 and not target.type.name and len(text) > self.reader.string_length(target):
                raise PascalError(
                    "the size of this string[N] is not in the debug information: a longer text could overwrite "
                    "other variables"
                )
            return bytes([len(text)]) + text
        elif kind in (POINTER, CLASS, CLASS_REFERENCE, PROCEDURE) and isinstance(value, int):
            return value.to_bytes(self.backend.pointer_size, "little")
        elif kind not in (FLOAT, DATETIME, CURRENCY, SET, SHORT_STRING) + POINTERS:
            raise PascalError("cannot assign to %s" % self.reader.type_label(target))
        raise PascalError("type mismatch")


COMPARISONS = {
    "=": lambda left, right: left == right,
    "<>": lambda left, right: left != right,
    "<": lambda left, right: left < right,
    ">": lambda left, right: left > right,
    "<=": lambda left, right: left <= right,
    ">=": lambda left, right: left >= right,
}
SET_OPERATORS = {
    "+": lambda left, right: left | right,
    "-": lambda left, right: left - right,
    "*": lambda left, right: left & right,
    "><": lambda left, right: left ^ right,
}


def integer_operator(operator, left, right):
    if operator in ("div", "mod"):
        if right == 0:
            raise PascalError("division by zero")
        # Rounded towards zero, unlike Python.
        quotient = abs(left) // abs(right) * (1 if (left < 0) == (right < 0) else -1)
        return quotient if operator == "div" else left - quotient * right
    if operator == "and":
        return left & right
    if operator == "or":
        return left | right
    if operator == "xor":
        return left ^ right
    if operator == "shl":
        return (left << (right & 63)) & MASK_64
    if operator == "shr":
        return (left & MASK_64) >> (right & 63)
    raise PascalError("operator %s is not supported" % operator)


# Functions of the runtime library and of the compiler. They take the evaluator and the trees of the
# arguments, and return a Value or a Python value.


def with_value(function):
    """For functions of one Value."""
    return lambda evaluator, arguments: function(evaluator, evaluator.value_of(arguments[0]))


def with_loaded(function):
    """For functions of Python values."""

    def run(evaluator, arguments):
        return function(*[evaluator.reader.load(evaluator.value_of(argument)) for argument in arguments])

    return run


def length_of(evaluator, value):
    if value.kind in STRINGS:
        return evaluator.reader.string_length(value)
    if value.kind == POINTER and value.type.element and value.type.element.kind == CHAR:
        pointer = evaluator.reader.pointer_of(value)
        return len(evaluator.reader.zero_terminated_text(pointer, value.type.element.size, 1 << 20)[0])
    return evaluator.reader.array_length(value)


def bound(highest):
    """High and Low of a type or a value."""

    def run(evaluator, arguments):
        resolved = evaluator.resolve(arguments[0])
        is_type = isinstance(resolved, TypeReference)
        type_ = resolved.type if is_type else evaluator.as_value(resolved).type
        if type_.kind == ENUM:
            ordinals = [ordinal for _, ordinal in type_.enumerators]
            return Value(type_, literal=max(ordinals) if highest else min(ordinals))
        if type_.kind == ARRAY:
            index = type_.high if highest else type_.low
            return Value(type_.index_type, literal=index) if type_.index_type is not None else index
        if type_.kind == INTEGER and type_.high is None:
            bits = type_.size * 8
            if highest:
                return (1 << (bits - 1 if type_.signed else bits)) - 1
            return -(1 << (bits - 1)) if type_.signed else 0
        if type_.kind in ORDINALS + (SHORT_STRING,):
            return (type_.high if type_.high is not None else 255) if highest else type_.low
        value = evaluator.as_value(resolved)
        if value.kind in STRINGS:
            return evaluator.reader.string_length(value) if highest else 1
        return evaluator.reader.array_length(value) - 1 if highest else 0

    return run


def size_of(evaluator, arguments):
    resolved = evaluator.resolve(arguments[0])
    type_ = resolved.type if isinstance(resolved, TypeReference) else evaluator.as_value(resolved).type
    return evaluator.reader.element_size(type_)


def neighbour(delta):
    """Succ and Pred"""

    def run(evaluator, value):
        ordinal = evaluator.ordinal(value) + delta
        return Value(value.type, literal=chr(ordinal) if value.kind == CHAR else ordinal)

    return run


def variant_function(function):
    """For functions of the type code of a Variant and its contents."""

    def run(evaluator, value):
        if value.kind != VARIANT:
            raise PascalError("Variant expected")
        return function(evaluator, evaluator.reader.variant_type(value), value)

    return with_value(run)


def variant_to_string(evaluator, type_code, value):
    if type_code in (0, 1):
        return ""
    content = evaluator.reader.variant_value(value)
    return evaluator.reader.load(content) if content.kind in STRINGS else evaluator.reader.show(content)


def copy_text(text, start=1, count=1 << 60):
    start = max(int(start), 1) - 1
    return text[start : start + max(int(count), 0)]


def parse_integer(text):
    """StrToInt, which accepts "$FF", "%101" and "&17" too."""
    digits = text.strip().lstrip("+-")
    base = {"$": 16, "x": 16, "%": 2, "&": 8}.get(digits[:1].lower(), 10)
    if digits.lower().startswith("0x"):
        base, digits = 16, digits[1:]
    try:
        number = int(digits if base == 10 else digits[1:], base)
    except ValueError:
        raise PascalError('StrToInt: "%s" is an invalid integer' % text)
    return -number if text.strip().startswith("-") else number


def compare(left, right):
    return (left > right) - (left < right)


def without_number(text):
    """The date of "date (number)"."""
    return text.rsplit(" (", 1)[0]


INTRINSICS = {
    "length": with_value(length_of),
    "high": bound(True),
    "low": bound(False),
    "ord": with_value(lambda evaluator, value: evaluator.ordinal(value)),
    "assigned": with_value(lambda evaluator, value: evaluator.reader.load(value) != 0),
    "sizeof": size_of,
    "addr": lambda evaluator, arguments: evaluator.resolve_unary("@", arguments[0]),
    "succ": with_value(neighbour(1)),
    "pred": with_value(neighbour(-1)),
    "chr": with_loaded(lambda code: character(chr(int(code)))),
    "abs": with_loaded(abs),
    "sqr": with_loaded(lambda number: number * number),
    "sqrt": with_loaded(lambda number: float(number) ** 0.5),
    "trunc": with_loaded(int),
    "round": with_loaded(lambda number: int(round(number))),
    "int": with_loaded(lambda number: float(int(number))),
    "frac": with_loaded(lambda number: float(number) - int(number)),
    "odd": with_loaded(lambda number: bool(int(number) & 1)),
    "min": with_loaded(min),
    "max": with_loaded(max),
    "copy": with_loaded(copy_text),
    "midstr": with_loaded(copy_text),
    "pos": with_loaded(lambda part, text: text.find(part) + 1),
    "concat": with_loaded(lambda *texts: "".join(texts)),
    "upcase": with_loaded(str.upper),
    "uppercase": with_loaded(str.upper),
    "ansiuppercase": with_loaded(str.upper),
    "lowercase": with_loaded(str.lower),
    "ansilowercase": with_loaded(str.lower),
    "trim": with_loaded(str.strip),
    "trimleft": with_loaded(str.lstrip),
    "trimright": with_loaded(str.rstrip),
    "inttostr": with_loaded(lambda number: str(int(number))),
    "strtoint": with_loaded(parse_integer),
    "strtoint64": with_loaded(parse_integer),
    "inttohex": with_loaded(lambda number, digits=1: "%0*X" % (int(digits), int(number) & MASK_64)),
    "hexstr": with_loaded(lambda number, digits=1: "%0*X" % (int(digits), int(number) & MASK_64)),
    "floattostr": with_loaded(lambda number: format_float(float(number))),
    "currtostr": with_loaded(lambda number: format_float(float(number))),
    "booltostr": with_loaded(lambda value, *_: "True" if value else "False"),
    "quotedstr": with_loaded(lambda text: "'%s'" % text.replace("'", "''")),
    "sametext": with_loaded(lambda left, right: left.lower() == right.lower()),
    "comparestr": with_loaded(compare),
    "comparetext": with_loaded(lambda left, right: compare(left.lower(), right.lower())),
    "strlen": with_value(length_of),
    "datetimetostr": with_loaded(lambda date: without_number(format_datetime(date))),
    "datetostr": with_loaded(lambda date: without_number(format_datetime(float(int(date)), "tdate"))),
    "timetostr": with_loaded(lambda date: without_number(format_datetime(date - int(date), "ttime"))),
    "vartype": variant_function(lambda evaluator, type_code, value: type_code),
    "varisempty": variant_function(lambda evaluator, type_code, value: type_code == 0),
    "varisnull": variant_function(lambda evaluator, type_code, value: type_code == 1),
    "varisarray": variant_function(lambda evaluator, type_code, value: type_code & 0x2000 != 0),
    "vartostr": variant_function(variant_to_string),
}
