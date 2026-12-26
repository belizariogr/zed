"""Names of the stack frames for the debug adapter protocol."""

import os
import re

import gdb

from pascal_dap_exceptions import STATE
from pascal_dap_server import GDB_ERRORS, dap_module, find_frame, installation_step, is_pascal_frame
from pascal_gdb_backend import BACKEND, SOURCE_EXTENSIONS
from pascal_gdb_symbols import log, symbol_at
from pascal_types import PascalError

# Zed asks for the whole stack at every stop, which takes many seconds in an endless recursion.
MAX_FRAMES = 400
# The runtime library and the packages of Free Pascal and Lazarus: the editor collapses their frames.
LIBRARY_SOURCE = re.compile(
    r"[/\\](?:rtl[/\\](?:inc|objpas|unix|linux|darwin|bsd|freebsd|win\w*|x86_64|i386|aarch64|arm)"
    r"|packages[/\\](?:rtl|fcl)-[\w-]+[/\\]src"
    r"|lazarus[\w.-]*[/\\](?:lcl|components))[/\\]",
    re.I,
)

frame_names = {}  # {address: name}


def frame_name(frame):
    address = frame.pc()
    if address not in frame_names:
        frame_names[address] = find_frame_name(frame)
    return frame_names[address]


def find_frame_name(frame):
    """TShape.Scale, Outer.Inner or "program demo"."""
    function = frame.function()
    name = function.name if function else frame.name()
    if function is not None and name in ("$main", "main", "PASCALMAIN"):
        stem, extension = os.path.splitext(os.path.basename(function.symtab.filename))
        if extension.lower() in SOURCE_EXTENSIONS:
            return "program %s" % stem
    symbol = symbol_at(frame.pc())
    return BACKEND.readable_name(name if function else None, symbol) or name or symbol or "$%X" % frame.pc()


def decorate(stack_frame, is_step):
    frame = find_frame(stack_frame["id"])
    if frame.type() == gdb.NORMAL_FRAME and is_pascal_frame(frame):
        stack_frame["name"] = frame_name(frame)
    path = (stack_frame.get("source") or {}).get("path")
    if not path or not os.path.exists(path):
        stack_frame["presentationHint"] = "subtle"
        stack_frame.pop("source", None)
    elif LIBRARY_SOURCE.search(path) and not is_step:
        stack_frame["presentationHint"] = "subtle"


def stopped_by_error():
    thread = gdb.selected_thread()
    return STATE.current is not None or thread is not None and thread.global_num in STATE.signal_threads


@installation_step
def install_stack():
    module = dap_module("bt")
    stock = module._backtrace

    def backtrace(thread_id, levels, start, *arguments):
        limit = MAX_FRAMES + 1 if levels == 0 else levels
        result = stock(thread_id, limit, start, *arguments)
        stack_frames = result["stackFrames"]
        if levels == 0 and len(stack_frames) == limit:
            last = stack_frames.pop()
            text = "The frames after these %d are not shown" % MAX_FRAMES
            stack_frames.append({"id": last["id"], "name": text, "line": 0, "column": 0, "presentationHint": "label"})
        for index, stack_frame in enumerate(stack_frames[:MAX_FRAMES] if levels == 0 else stack_frames):
            try:
                # A step into the code of a library must show it, but an error raised there belongs to the caller.
                decorate(stack_frame, start + index == 0 and not stopped_by_error())
            except (PascalError,) + GDB_ERRORS as error:
                log("stack frame: %r" % error)
        return result

    module._backtrace = backtrace
    for registry in (gdb.events.new_objfile, gdb.events.clear_objfiles):
        registry.connect(lambda _event: frame_names.clear())
