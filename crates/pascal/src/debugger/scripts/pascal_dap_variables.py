"""Scopes, variables, expressions and completions for the debug adapter protocol."""

import os
import re

import gdb

import pascal_dap_exceptions as exceptions
from pascal_dap_server import (
    GDB_ERRORS,
    DAPException,
    Options,
    add_capabilities,
    dap_module,
    find_frame,
    installation_step,
    is_pascal_frame,
    replace_request,
    select_frame,
    server_module,
)
from pascal_dap_stack import frame_name
from pascal_evaluator import Evaluator
from pascal_gdb_backend import BACKEND
from pascal_gdb_symbols import SYMBOLS, log
from pascal_types import (
    ANSI_STRING,
    CLASS,
    DYNAMIC_ARRAY,
    POINTER,
    POINTERS,
    STRINGS,
    UNICODE_STRING,
    VOID,
    PascalError,
    Value,
    literal,
    text_value,
)

variables_module = dap_module("varref")
scopes_module = dap_module("scopes")
evaluate_module = dap_module("evaluate")

MAX_TEXT = 4000
MAX_COMPLETIONS = 200
NUMBER_FORMAT = re.compile(r",\s*[xhdb]\s*$")
# Symbols of the compiler that look like variables of a unit.
COMPILER_SYMBOL = re.compile(r"\$|rtti_|init_|tc_\$|_\$|vmt_|.*\$_\$")


def evaluator(allow_calls=False, allow_assignment=False):
    return Evaluator(BACKEND.reader, allow_calls, allow_assignment)


class Reference(variables_module.BaseReference):
    """Something with children. It has its own list of them: that of GDB changed in version 17."""

    def __init__(self, name):
        self.label = name
        super().__init__(name)

    def reset_children(self):
        super().reset_children()
        self.loaded = None

    def load(self):
        """[(name, Value, expression or None)]"""
        raise NotImplementedError

    def variables(self):
        """{unique name: Variable}"""
        if self.loaded is None:
            self.loaded = {}
            for name, value, expression in self.load():
                unique, count = str(name), 1
                while unique in self.loaded:  # hidden by an inner block, or fields of a base class
                    count += 1
                    unique = "%s #%d" % (name, count)
                self.loaded[unique] = Variable(unique, value, expression)
        return self.loaded

    def child_count(self):
        return len(self.variables())

    def fetch_one_child(self, index):
        return list(self.variables().values())[index]

    def fetch_children(self, start, count):
        variables = list(self.variables().values())
        return variables[start : start + count] if count else variables[start:]

    def find_child_by_name(self, name):
        if name not in self.variables():
            raise DAPException("no variable named '%s'" % name)
        return self.loaded[name]


class Variable(Reference):
    def __init__(self, name, value, expression=None, text_key="value"):
        super().__init__(name)
        self.value = value
        self.expression = expression
        self.text_key = text_key

    def has_children(self):
        try:
            return BACKEND.reader.has_children(self.value)
        except GDB_ERRORS as error:
            log("children of %s: %r" % (self.label, error))
            return False

    def load(self):
        try:
            return BACKEND.reader.children(self.value, self.expression)
        except (PascalError,) + GDB_ERRORS as error:
            return [("error", text_value("<%s>" % error), None)]

    def to_object(self):
        result = super().to_object()
        try:
            result[self.text_key] = BACKEND.reader.show(self.value, MAX_TEXT)
        except (PascalError,) + GDB_ERRORS as error:
            result[self.text_key] = "<%s>" % error
        try:
            result["type"] = BACKEND.reader.type_label(self.value)
            address = self.memory_address()
            if address:
                result["memoryReference"] = hex(address)
        except (PascalError,) + GDB_ERRORS as error:
            log("type of %s: %r" % (self.label, error))
        if self.expression:
            result["evaluateName"] = self.expression
        if self.value.kind == VOID:
            result["presentationHint"] = {"kind": "virtual", "attributes": ["readOnly"]}
        return result

    def memory_address(self):
        value = self.value
        is_pointer = value.kind in POINTERS + (ANSI_STRING, UNICODE_STRING, DYNAMIC_ARRAY)
        if is_pointer and (value.address or value.register):
            return BACKEND.reader.pointer_of(value)
        return value.address

    def assign(self, text):
        try:
            source = evaluator(True).evaluate(text)
        except PascalError:
            if self.value.kind not in STRINGS:
                raise
            source = literal(text)  # a text without quotes
        evaluator(True, True).assign(self.value, source)
        self.reset_children()


class Scope(Reference):
    def __init__(self, name, frame, load_variables, hint=None, expensive=False):
        super().__init__(name)
        self.frame = frame
        self.load_variables = load_variables
        self.hint = hint
        self.expensive = expensive

    def has_children(self):
        return True

    def load(self):
        try:
            self.frame.select()
            return self.load_variables()
        except (PascalError,) + GDB_ERRORS as error:
            return [("error", text_value("<%s>" % error), None)]

    def to_object(self):
        result = super().to_object()
        result["expensive"] = self.expensive
        if self.hint:
            result["presentationHint"] = self.hint
        return result


def value_or_error(symbol, frame, siblings=None):
    try:
        return BACKEND.symbol_value(symbol, frame, siblings)
    except (PascalError,) + GDB_ERRORS as error:
        log("variable %s: %r" % (symbol.name, error))
        return text_value("<%s>" % error)


def frame_variables(frame):
    """The parameters, with Self at the start, and the local variables."""
    symbols, by_name = BACKEND.frame_symbols(frame)
    symbols.sort(key=lambda variable: (variable[0] != "Self", not variable[2]))
    variables = [(name, value_or_error(symbol, frame, by_name), name) for name, symbol, _ in symbols]
    exception = BACKEND.exception_variable(frame)
    if exception is not None:
        variables.insert(0, (exception[0], exception[1], exception[0]))
    return variables


def unit_variables(frame):
    """The variables and typed constants of the unit of a frame."""
    try:
        block = frame.block()
    except (gdb.error, RuntimeError):
        return []
    variables, seen = [], set()
    for scope in (block.static_block, block.global_block):
        for symbol in scope or ():
            lower = symbol.name.lower()
            if symbol.is_variable and lower not in seen and not COMPILER_SYMBOL.match(lower):
                seen.add(lower)
                name = BACKEND.source_case(symbol.name)
                variables.append((name, value_or_error(symbol, frame), name))
    return sorted(variables, key=lambda variable: variable[0].lower())


def register_variables(frame):
    variables = []
    for register in frame.architecture().registers("general"):
        value = frame.read_register(register)
        try:
            text = "$%X" % (int(value) & ((1 << 8 * value.type.sizeof) - 1))
        except (gdb.error, TypeError, ValueError):
            text = str(value)
        variables.append((register.name, text_value(text), "$" + register.name))
    return variables


def local_variables(frame):
    variables = frame_variables(frame)
    returned = getattr(scopes_module, "_last_return_value", None)
    if frame.level() == 0 and returned is not None:  # after "step out"
        variables.insert(0, ("(return)", text_value(str(returned)), None))
    if exceptions.STATE.current and frame.level() == exceptions.STATE.frame_level:
        value = BACKEND.reader.object_value(exceptions.STATE.current.instance)
        if value is not None:
            variables.insert(0, ("$exception", value, "$exception"))
    return variables


def scopes(*, frameId: int, **arguments):
    frame = find_frame(frameId)
    if not is_pascal_frame(frame):
        return stock_scopes(frameId=frameId, **arguments)
    if frameId not in scopes_module.frame_to_scope:
        frame.select()
        result = [Scope("Locals", frame, lambda: local_variables(frame), "locals")]
        outer = BACKEND.outer_frame(frame, BACKEND.frame_symbols(frame)[1])
        while outer is not None and len(result) < 8:
            result.append(Scope("Locals of %s" % frame_name(outer), outer, lambda scope=outer: frame_variables(scope)))
            outer = BACKEND.outer_frame(outer, BACKEND.frame_symbols(outer)[1])
        function = frame.function()
        if function is not None:
            unit = os.path.splitext(os.path.basename(function.symtab.filename))[0]
            result.append(Scope("Unit %s" % unit, frame, lambda: unit_variables(frame), "globals", True))
        result.append(Scope("Registers", frame, lambda: register_variables(frame), "registers", True))
        scopes_module.frame_to_scope[frameId] = result
    return {"scopes": [scope.to_object() for scope in scopes_module.frame_to_scope[frameId]]}


def evaluate(*, expression: str, frameId=None, context: str = "variables", format=None, **_arguments):
    in_console = context == "repl"
    command = re.match(r"\s*(?:-exec\s+|`)(.*)", expression, re.S)
    if command and in_console:
        return evaluate_module._repl(command.group(1), frameId)
    try:
        frame = find_frame(frameId) if frameId is not None else gdb.selected_frame()
    except (gdb.error, IndexError, RuntimeError):
        frame = None
    if frame is None or not is_pascal_frame(frame):
        if in_console:
            return evaluate_module._repl(expression, frameId)
        return evaluate_module._evaluate(expression, frameId, format)
    if isinstance(format, dict) and format.get("hex") and not NUMBER_FORMAT.search(expression):
        expression += ",x"
    watching = context in ("watch", "repl", "clipboard")
    allow_calls = Options.call_functions == "always" or Options.call_functions == "watch" and watching
    try:
        select_frame(frameId)
        value = evaluator(allow_calls, in_console).evaluate(expression)
        return Variable(None, value, None if ":=" in expression else expression.strip(" ;"), "result").to_object()
    except (PascalError, gdb.error, RuntimeError) as error:
        if in_console and is_gdb_command(expression):
            return evaluate_module._repl(expression, frameId)
        raise DAPException(str(error))


def is_gdb_command(text):
    match = re.match(r"\s*([a-z!][\w-]*)(/\w+)?(\s|$)", text)
    if not match:
        return False
    try:
        gdb.execute("help " + match.group(1), to_string=True)
        return True
    except gdb.error:
        return False


def set_variable(*, variablesReference: int, name: str, value: str, format=None, **arguments):
    parent = variables_module.find_variable(variablesReference)
    if not isinstance(parent, Reference):
        return stock_set_variable(
            variablesReference=variablesReference, name=name, value=value, format=format, **arguments
        )
    if isinstance(parent, Scope):
        parent.frame.select()
    return assign(parent.find_child_by_name(name), value)


def set_expression(*, expression: str, value: str, frameId=None, format=None, **_arguments):
    select_frame(frameId)
    try:
        variable = Variable(None, evaluator(True).evaluate(expression), expression)
    except PascalError as error:
        raise DAPException(str(error))
    return assign(variable, value)


def assign(variable, text):
    try:
        variable.assign(text)
    except (PascalError, gdb.error, RuntimeError) as error:
        raise DAPException(str(error))
    return variable.to_object()


def completions(*, text: str, column: int, frameId=None, line: int = 1, **_arguments):
    select_frame(frameId)
    before = text[: max(column - 1, 0)] if server_module._columns_start_at_1 else text[:column]
    match = re.search(r"((?:[\w$&]+(?:\[[^\[\]]*\]|\([^()]*\))?\^?\.)*)([\w$]*)$", before)
    owner, prefix = match.group(1)[:-1], match.group(2)
    try:
        names = member_names(owner) if owner else visible_names()
    except (PascalError, gdb.error, RuntimeError) as error:
        log("completions: %s" % error)
        names = {}
    targets = [
        {"label": name, "type": kind, "start": column - len(prefix), "length": len(prefix)}
        for lower, (name, kind) in sorted(names.items())
        if lower.startswith(prefix.lower())
    ]
    return {"targets": targets[:MAX_COMPLETIONS]}


def member_names(expression):
    """{name in lower case: (name, kind)}"""
    reader = BACKEND.reader
    value = evaluator().evaluate(expression)
    if value.kind == POINTER and value.type.element:
        value = Value(value.type.element, reader.pointer_of(value))
    names = field_names(reader.runtime_type(value) if value.kind == CLASS else value.type)
    if value.kind == CLASS:
        SYMBOLS.update()
        classes = {name.upper() for _, name in reader.class_chain(reader.object_vmt(reader.pointer_of(value)))}
        for class_name, method in SYMBOLS.methods:
            if class_name in classes and not method.startswith(("$", "_")):
                names.setdefault(method.lower(), (BACKEND.source_case(method), "method"))
    return names


def field_names(type_):
    names = {}
    for _, field in BACKEND.reader.members(type_):
        if not field.name.startswith("_") and "$" not in field.name:
            names.setdefault(field.name.lower(), (field.name, "property" if field.alias else "field"))
    return names


def visible_names():
    frame = gdb.selected_frame()
    names = {name.lower(): (name, "variable") for name, _, _ in BACKEND.frame_symbols(frame)[0]}
    instance = BACKEND.lookup("Self")
    if instance is not None and instance.kind == CLASS:
        names = {**field_names(instance.type), **names}
    for name, _, _ in unit_variables(frame):
        names.setdefault(name.lower(), (name, "variable"))
    return names


stock_scopes = stock_set_variable = None


@installation_step
def install_variables():
    global stock_scopes, stock_set_variable
    stock_scopes = replace_request("scopes", scopes)
    stock_set_variable = replace_request("setVariable", set_variable, defer_events=False)
    replace_request("evaluate", evaluate, defer_events=False)
    replace_request("setExpression", set_expression, defer_events=False)
    replace_request("completions", completions)
    add_capabilities(supportsCompletionsRequest=True, completionTriggerCharacters=["."])
