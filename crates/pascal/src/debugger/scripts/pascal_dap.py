"""Makes the debug adapter server of GDB understand Pascal. Imported by pascal_gdb."""

import gdb

import pascal_dap_breakpoints  # noqa: F401
from pascal_dap_exceptions import STATE, STEPPER, on_stop
from pascal_dap_launch import wait_for_output, write_exit_code
from pascal_dap_server import (
    Session,
    dap_module,
    events_module,
    frames_module,
    installation_step,
    log,
    send_output,
)
from pascal_gdb_calls import is_calling
from pascal_gdb_symbols import execute_quietly

RUNTIME_ERRORS = {
    200: "Division by zero",
    201: "Range check error",
    202: "Stack overflow",
    203: "Heap overflow",
    204: "Invalid pointer operation",
    205: "Floating point overflow",
    206: "Floating point underflow",
    207: "Invalid floating point operation",
    208: "Overlay manager error",
    210: "Object not initialized",
    211: "Call to abstract method",
    212: "Stream registration error",
    213: "Collection index out of range",
    214: "Collection overflow",
    215: "Arithmetic overflow",
    216: "General protection fault",
    217: "Unhandled exception",
    218: "Invalid value",
    219: "Invalid typecast",
    222: "Variant dispatch error",
    227: "Assertion failed",
    231: "Exception stack corrupted",
    232: "Threads not supported",
}


def on_exit(event, stock):
    try:
        STEPPER.cancel()
        STATE.clear()
        wait_for_output()
        code = getattr(event, "exit_code", None)
        if code is not None:
            error = " (%s)" % RUNTIME_ERRORS[code] if code in RUNTIME_ERRORS else ""
            send_output("Process exited with code %d%s\n" % (code, error))
        write_exit_code(code)
    except (RuntimeError, AttributeError, OSError) as error:
        log("exit: %r" % error)
    stock(event)


def add_stop_details(event, body):
    if event == "stopped" and body is not None:
        body.update(Session.stop_details or {})
        Session.stop_details = None
        if "hitBreakpointIds" in body:  # without the internal breakpoints
            body["hitBreakpointIds"] = [number for number in body["hitBreakpointIds"] if number > 0]


@installation_step
def install_event_details():
    for name in ("send_event", "send_event_maybe_later"):
        stock = getattr(events_module, name, None)
        if stock is None:
            continue

        def send(event, body=None, stock=stock):
            add_stop_details(event, body)
            stock(event, body)

        setattr(events_module, name, send)


@installation_step
def install_stop_and_exit():
    stock_stop, stock_exit = events_module._on_stop, events_module._on_exit
    gdb.events.stop.disconnect(stock_stop)
    gdb.events.stop.connect(lambda event: on_stop(event, stock_stop))
    gdb.events.exited.disconnect(stock_exit)
    gdb.events.exited.connect(lambda event: on_exit(event, stock_exit))


@installation_step
def ignore_function_calls():
    # The call of a function by an expression is not a "continue": it must neither send events to the client nor
    # invalidate its frames and variables.
    for registry, handler in (
        (gdb.events.cont, events_module._cont),
        (gdb.events.cont, dap_module("varref").clear_vars),
        (gdb.events.cont, dap_module("scopes").clear_scopes),
        (gdb.events.cont, frames_module._clear_frame_ids),
        (gdb.events.inferior_call, events_module._on_inferior_call),
    ):
        registry.disconnect(handler)
        registry.connect(lambda event, handler=handler: None if is_calling() else handler(event))


for command in (
    "set debuginfod enabled off",
    "set confirm off",
    "set print object off",
    "handle SIGUSR1 SIGUSR2 SIGPIPE nostop noprint pass",
):
    execute_quietly(command)
