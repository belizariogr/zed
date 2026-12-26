"""Breakpoints for the debug adapter protocol: Pascal conditions, log messages, procedures and data."""

import operator
import re

import gdb

from pascal_dap_server import (
    GDB_ERRORS,
    DAPException,
    add_capabilities,
    dap_module,
    installation_step,
    replace_request,
    select_frame,
    send_output,
)
from pascal_dap_variables import evaluator, variables_module
from pascal_evaluator import Parser
from pascal_gdb_backend import BACKEND
from pascal_gdb_symbols import parameters
from pascal_types import STRINGS, PascalError

breakpoint_module = dap_module("breakpoint")

PASCAL_EXTENSIONS = (".pas", ".pp", ".lpr", ".dpr", ".inc", ".p", ".dpk", ".lpk")
HIT_OPERATORS = {
    "": operator.ge,
    ">=": operator.ge,
    ">": operator.gt,
    "<=": operator.le,
    "<": operator.lt,
    "=": operator.eq,
    "==": operator.eq,
    "%": lambda hits, count: hits % count == 0,
}


def parse_hit_condition(text):
    """A function that tells whether to stop at the hit with a number."""
    match = re.fullmatch(r"\s*(>=?|<=?|==?|%|)\s*(\d+)\s*", text)
    if not match or match.group(1) == "%" and int(match.group(2)) == 0:
        raise gdb.error("invalid hit count '%s': write 5, >= 5, = 5, < 5 or %% 5" % text)
    compare, count = HIT_OPERATORS[match.group(1)], int(match.group(2))
    return lambda hits: compare(hits, count)


class PascalBreakpoint(gdb.Breakpoint):
    """Its condition and the expressions of its log message are Pascal."""

    def __init__(self, log_message=None, hit_condition=None, **arguments):
        self.hits = 0  # that of GDB also counts those without the condition
        self.is_wanted_hit = parse_hit_condition(hit_condition) if hit_condition else None
        self.log_message = log_message
        self.pascal_condition = None
        self.reported_error = False
        super().__init__(**arguments)

    @property
    def condition(self):
        return self.pascal_condition

    @condition.setter
    def condition(self, text):
        text = (text or "").strip()
        if text:
            try:
                Parser(text).parse()
            except PascalError as error:
                raise gdb.error("invalid condition: %s" % error)
        self.pascal_condition = text or None
        self.reported_error = False

    def stop(self):
        if self.pascal_condition is not None:
            try:
                if not BACKEND.reader.load(evaluator().evaluate(self.pascal_condition)):
                    return False
            except (PascalError,) + GDB_ERRORS as error:
                if not self.reported_error:
                    self.reported_error = True
                    text = "Breakpoint condition '%s': %s\n" % (self.pascal_condition, error)
                    send_output(text, "important")
                return True
        self.hits += 1
        if self.is_wanted_hit is not None and not self.is_wanted_hit(self.hits):
            return False
        if self.log_message is not None:
            message = re.sub(r"\{(.*?)\}", lambda match: self.log_text(match.group(1)), self.log_message)
            send_output(message + "\n")
            return False
        return True

    @staticmethod
    def log_text(expression):
        try:
            value = evaluator().evaluate(expression)
            loaded = BACKEND.reader.load(value) if value.kind in STRINGS else None
            return loaded if isinstance(loaded, str) else BACKEND.reader.show(value, 500)
        except (PascalError,) + GDB_ERRORS as error:
            return "<%s>" % error


def is_pascal_location(source=None, function=None, **_arguments):
    return function is not None or (source or "").lower().endswith(PASCAL_EXTENSIONS)


def set_breakpoints(kind, specifications, *creator):
    for specification in specifications:
        if is_pascal_location(**specification) and specification.get("hitCondition"):
            # GDB takes it for the number of hits to ignore, which must be an expression.
            specification["hit_condition"] = specification["hitCondition"]
            specification["hitCondition"] = None
    return stock_set_breakpoints(kind, specifications, *creator)


def set_one_breakpoint(*, logMessage=None, hit_condition=None, **arguments):
    source, function = arguments.get("source"), arguments.get("function")
    if not is_pascal_location(source, function):
        return stock_set_one_breakpoint(logMessage=logMessage, **arguments)
    if function is not None:
        location = procedure_location(function)
        if location:
            arguments = {"source": location[0], "line": location[1]}
    breakpoint_ = PascalBreakpoint(logMessage, hit_condition, **arguments)
    if source and breakpoint_.pending and gdb.current_progspace().filename:
        similar = BACKEND.similar_file(source)
        if similar:
            breakpoint_.delete()
            arguments["source"] = similar
            breakpoint_ = PascalBreakpoint(logMessage, hit_condition, **arguments)
    return breakpoint_


def procedure_location(name):
    """(file, first line of the body) of TShape.Scale, ShapesUnit.MakeCircle or MakeCircle, or None."""
    if "$" in name:
        return None
    *owner, procedure = name.split(".")
    procedures = BACKEND.find_methods(owner[-1], procedure) if owner else []
    procedures = procedures or BACKEND.find_procedures(procedure, ".".join(owner) or None)
    if not procedures:
        return None
    address = procedures[0].address
    position = gdb.find_pc_line(address)
    if not position.symtab:
        return None
    # The first line is that of `begin`, where the parameters are not in the stack yet.
    lines = [(entry.pc, entry.line) for entry in position.symtab.linetable() if entry.pc > address]
    return position.symtab.fullname(), min(lines)[1] if lines else position.line


def data_breakpoint_info(*, name: str, variablesReference=None, frameId=None, **_arguments):
    try:
        if variablesReference:
            value = variables_module.find_variable(variablesReference).find_child_by_name(name).value
        else:
            select_frame(frameId)
            value = evaluator().evaluate(name)
    except (PascalError, DAPException) + GDB_ERRORS as error:
        return {"dataId": None, "description": str(error)}
    size = value.type.size or BACKEND.pointer_size
    if not value.address or size > 8:
        return {"dataId": None, "description": "%s cannot be watched" % name}
    return {
        "dataId": "%d:%d" % (value.address, size),
        "description": "%s ($%X, %d bytes)" % (name, value.address, size),
        "accessTypes": ["write", "read", "readWrite"],
        "canPersist": False,
    }


def make_watchpoint(*, dataId, accessType=None, **_arguments):
    address, size = (int(part) for part in dataId.split(":"))
    type_ = {1: "unsigned char", 2: "unsigned short", 4: "unsigned int"}.get(size, "unsigned long long")
    access = {"read": gdb.WP_READ, "readWrite": gdb.WP_ACCESS}.get(accessType, gdb.WP_WRITE)
    with parameters(language="c"):
        return gdb.Breakpoint("*(%s*)%d" % (type_, address), type=gdb.BP_WATCHPOINT, wp_class=access)


def set_data_breakpoints(*, breakpoints=(), **_arguments):
    keys = ("dataId", "accessType", "condition", "hitCondition")
    specifications = [{key: breakpoint_.get(key) for key in keys} for breakpoint_ in breakpoints]
    set_with_creator = getattr(breakpoint_module, "_set_breakpoints_callback", stock_set_breakpoints)
    return {"breakpoints": set_with_creator("data", specifications, make_watchpoint)}


stock_set_breakpoints = stock_set_one_breakpoint = None


@installation_step
def install_breakpoints():
    global stock_set_breakpoints, stock_set_one_breakpoint
    stock_set_breakpoints = breakpoint_module._set_breakpoints
    breakpoint_module._set_breakpoints = set_breakpoints
    stock_set_one_breakpoint = breakpoint_module._set_one_breakpoint
    breakpoint_module._set_one_breakpoint = set_one_breakpoint
    replace_request("dataBreakpointInfo", data_breakpoint_info)
    replace_request("setDataBreakpoints", set_data_breakpoints, expect_stopped=False)
    add_capabilities(supportsDataBreakpoints=True)


@installation_step
def hide_internal_breakpoints():
    # They have negative numbers, which are not valid ids for a client.
    for registry, handler in (
        (gdb.events.breakpoint_created, breakpoint_module._bp_created),
        (gdb.events.breakpoint_modified, breakpoint_module._bp_modified),
        (gdb.events.breakpoint_deleted, breakpoint_module._bp_deleted),
    ):
        registry.disconnect(handler)
        registry.connect(lambda breakpoint_, handler=handler: handler(breakpoint_) if breakpoint_.number > 0 else None)
