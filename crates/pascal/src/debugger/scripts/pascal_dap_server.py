"""Access to the debug adapter server that GDB has in its Python module gdb.dap.

GDB has no interface to extend it, so requests are registered again and a few
functions are replaced. Their names change between releases: this was tested
with GDB 15.2, 16.3 and 18.1. Each step of the installation can fail on its own
and leaves the behaviour of GDB for that part.
"""

import importlib
import inspect
import json
import os

import gdb

from pascal_gdb_symbols import execute_quietly, log, symbol_address


def dap_module(name):
    # The attribute gdb.dap.server is already the server and not the module.
    return importlib.import_module("gdb.dap." + name)


server_module = dap_module("server")
events_module = dap_module("events")
frames_module = dap_module("frames")
DAPException = dap_module("startup").DAPException

# What GDB raises besides PascalError when a variable or a frame is not valid any more. gdb.error is a
# RuntimeError.
GDB_ERRORS = (RuntimeError, ValueError, AttributeError, IndexError, TypeError)


class Options:
    """The options of the debug configuration that belong to this script. They come in the environment because
    the filters of exceptions are announced before the request `launch`."""

    call_functions = "watch"  # "never", "watch" (watches and console) or "always" (hovers too)
    break_on_exceptions = "always"  # "always", "unhandled" or "never"
    ignore_exceptions = ["EAbort"]  # the classes and their descendants
    ignore_exact_exceptions = []

    @classmethod
    def read(cls):
        text = os.environ.pop("PASCAL_DEBUG_OPTIONS", None)
        execute_quietly("unset environment PASCAL_DEBUG_OPTIONS")  # the program must not inherit it
        try:
            options = json.loads(text) if text else {}
        except ValueError as error:
            log("invalid options: %s" % error)
            return
        for name in ("call_functions", "break_on_exceptions", "ignore_exceptions", "ignore_exact_exceptions"):
            if options.get(name) is not None:
                setattr(cls, name, options[name])


Options.read()


class Session:
    is_pascal = False  # whether the program was compiled with Free Pascal
    run = None  # starts the program or attaches to it, after `configurationDone`
    stop_details = None  # what the next event `stopped` tells besides the reason of GDB


def current_server():
    return server_module._server


def send_event(event, body=None):
    """Sends an event at once and not after the response of the current request."""
    server = current_server()
    (getattr(server, "_send_event", None) or server.send_event)(event, body)


def send_output(text, category="console"):
    server_module.send_event("output", {"category": category, "output": text})


def replace_request(name, function, **options):
    """Registers another implementation of a request and returns the previous one."""
    known = inspect.signature(server_module.request).parameters
    options = {option: value for option, value in options.items() if option in known}
    previous = server_module._commands.pop(name, None)
    try:
        server_module.request(name, **options)(function)
    except Exception:
        if previous is not None:
            server_module._commands[name] = previous
        raise
    return undecorated(previous) if previous is not None else None


def undecorated(function):
    """The function inside the wrappers that `request` adds, which check the thread and send the response."""
    while True:
        if hasattr(function, "__wrapped__"):
            function = function.__wrapped__
            continue
        variables = dict(zip(function.__code__.co_freevars, function.__closure__ or ()))
        cell = variables.get("check_cmd") or variables.get("func")
        if cell is None:
            return function
        function = cell.cell_contents


def add_capabilities(**capabilities):
    server_module._capabilities.update(capabilities)


def installation_step(function):
    """Runs a function that changes gdb.dap."""
    try:
        function()
    except Exception as error:
        log("%s: %r" % (function.__name__, error))
    return function


def find_frame(frame_id):
    return frames_module.frame_for_id(frame_id).inferior_frame()


def select_frame(frame_id):
    if frame_id is not None:
        frames_module.select_frame(frame_id)


def is_pascal_frame(frame):
    try:
        if frame.language() == "pascal":
            return True
        # The runtime library normally has no debug information.
        return frame.function() is None and Session.is_pascal
    except (gdb.error, RuntimeError):
        return False


def detect_pascal():
    Session.is_pascal = bool(symbol_address("FPC_RAISEEXCEPTION") or symbol_address("PASCALMAIN"))
