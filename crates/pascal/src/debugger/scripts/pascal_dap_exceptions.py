"""Breakpoints for raised exceptions, and steps that an exception interrupts."""

import os
import re

import gdb

from pascal_dap_server import (
    DAPException,
    Options,
    Session,
    add_capabilities,
    dap_module,
    events_module,
    installation_step,
    is_pascal_frame,
    replace_request,
    send_output,
    undecorated,
)
from pascal_gdb_backend import BACKEND
from pascal_gdb_calls import argument_register, is_calling
from pascal_gdb_symbols import log, parameters, symbol_address
from pascal_types import PascalError, clean_generic

breakpoint_module = dap_module("breakpoint")

FILTER_RAISED, FILTER_UNHANDLED = "pascal", "pascal-unhandled"
FILTERS = [
    {
        "filter": FILTER_RAISED,
        "label": "Pascal exceptions (raise)",
        "description": "Stop where an exception is raised, even when the program handles it",
        "default": Options.break_on_exceptions == "always",
        "supportsCondition": True,
        "conditionDescription": "Class names: EConvertError, EDatabaseError; or -EAbort to ignore one",
    },
    {
        "filter": FILTER_UNHANDLED,
        "label": "Unhandled Pascal exceptions",
        "description": "Stop when no handler was found, before the program ends",
        "default": Options.break_on_exceptions != "never",
        "supportsCondition": False,
    },
]
# The runtime library calls one of them when no handler was found. The first one is meant for debuggers, older
# releases do not have it.
UNHANDLED_SYMBOLS = (
    "FPC_BREAK_UNHANDLED_EXCEPTION",
    "SYSTEM_$$_DOUNHANDLEDEXCEPTION",
    "SYSTEM_$$_DOUNHANDLEDEXCEPTION$TOBJECT$CODEPOINTER$LONGINT$PCODEPOINTER",
)
SIGNALS = {
    "SIGSEGV": ("EAccessViolation", "Access violation"),
    "SIGBUS": ("EBusError", "Bus error"),
    "SIGFPE": ("EMathError", "Arithmetic error"),
    "SIGILL": ("EPrivilege", "Illegal instruction"),
}


class RaisedException:
    def __init__(self, instance):
        reader = BACKEND.reader
        vmt = reader.object_vmt(instance)
        self.instance = instance
        self.classes = [name for _, name in reader.class_chain(vmt)]  # and the ancestors
        self.class_name = clean_generic(self.classes[0]) if vmt else "Exception"
        self.message = reader.exception_message(instance) if vmt else ""
        self.is_unhandled = False
        self.stack = []  # texts

    def is_one_of(self, names):
        classes = {name.lower() for name in self.classes}
        return any(name.lower() in classes for name in names)

    def is_ignored(self):
        exact = {name.lower() for name in Options.ignore_exact_exceptions}
        return self.is_one_of(Options.ignore_exceptions) or self.class_name.lower() in exact


class ExceptionState:
    def __init__(self):
        self.current = None  # the exception that stopped the program
        self.frame_level = 0  # of the first frame with source
        self.reported = 0  # instance that was already shown
        self.signal_threads = set()  # threads whose next exception comes from a signal that was shown
        self.raised_breakpoint = None
        self.unhandled_breakpoint = None

    def clear(self):
        self.current, self.frame_level = None, 0


STATE = ExceptionState()


class RaisedBreakpoint(gdb.Breakpoint):
    """Stops at each `raise`. Its condition is a list of classes: "EFoo, EBar" or "-EAbort"."""

    def __init__(self, only_unhandled=False):
        # By name and not by address: GDB moves the breakpoint when it loads a position independent program.
        # The internal one only helps to stop at unhandled exceptions.
        super().__init__("FPC_RAISEEXCEPTION", gdb.BP_BREAKPOINT, internal=only_unhandled)
        self.silent = True
        self.only_unhandled = only_unhandled
        self.condition_text = None
        self.wanted, self.ignored = [], []

    @property
    def condition(self):
        return self.condition_text

    @condition.setter
    def condition(self, text):
        self.condition_text = text
        names = [name for name in re.split(r"[,;\s]+", text or "") if name]
        self.ignored = [name[1:] for name in names if name[0] in "-!"]
        self.wanted = [name for name in names if name[0] not in "-!"]

    def stop(self):
        if is_calling():
            return False
        try:
            return self.should_stop(RaisedException(argument_register(gdb.newest_frame(), 0)))
        except (PascalError, RuntimeError, ValueError) as error:
            log("raised exception: %r" % error)
            return False

    def should_stop(self, exception):
        thread = gdb.selected_thread()
        BACKEND.raised[thread.num] = exception.instance
        if thread.global_num in STATE.signal_threads:  # already shown at the line with the error
            STATE.signal_threads.discard(thread.global_num)
            STATE.reported = exception.instance
            return False
        unhandled = STATE.unhandled_breakpoint
        # Inferior calls from Breakpoint.stop() hang or drop raises when more than one thread is running.
        many_threads = len(gdb.selected_inferior().threads()) > 1
        if (
            unhandled is not None
            and unhandled.is_valid()
            and not many_threads
            and BACKEND.has_exception_handler() is False
        ):
            # Stop here and not where the runtime library gives up: the `finally` blocks have unwound the stack
            # by then.
            exception.is_unhandled = True
        elif self.only_unhandled or exception.is_one_of(self.ignored):
            return False
        elif self.wanted:
            if not exception.is_one_of(self.wanted):
                return False
        elif exception.is_ignored():
            return False
        STATE.current, STATE.reported = exception, exception.instance
        return True


class UnhandledBreakpoint(gdb.Breakpoint):
    def __init__(self):
        symbol = next((name for name in UNHANDLED_SYMBOLS if symbol_address(name)), UNHANDLED_SYMBOLS[0])
        super().__init__(symbol, gdb.BP_BREAKPOINT)
        self.silent = True

    def stop(self):
        if is_calling():
            return False
        try:
            exception = RaisedException(argument_register(gdb.newest_frame(), 0))
            exception.is_unhandled = True
            exception.stack = raise_stack()
        except (PascalError, RuntimeError, ValueError) as error:
            log("unhandled exception: %r" % error)
            return True
        thread = gdb.selected_thread()
        BACKEND.raised[thread.num] = exception.instance
        STATE.signal_threads.discard(thread.global_num)
        if exception.instance and exception.instance == STATE.reported:
            return False
        STATE.current, STATE.reported = exception, exception.instance
        return True


def raise_stack():
    """The places that the runtime library recorded when the exception was raised, for the procedures
    (Exception, Address, FrameCount, Frames)."""
    frame, reader = gdb.newest_frame(), BACKEND.reader
    count = min(argument_register(frame, 2) & 0xFFFFFFFF, 32)
    frames = argument_register(frame, 3)
    addresses = [argument_register(frame, 1)]
    try:
        addresses += [reader.pointer(frames + index * BACKEND.pointer_size) for index in range(count)]
    except PascalError as error:
        log("stack of an exception: %s" % error)
    places = []
    for address in addresses:
        position = gdb.find_pc_line(address - 1)
        name = BACKEND.procedure_name(address - 1)
        places.append("%s (%s)" % (name, place_of(position)) if position.symtab else name)
    return places


def place_of(position):
    return "%s:%d" % (os.path.basename(position.symtab.filename), position.line)


def catch_exception(filterId, **arguments):
    """A breakpoint for a filter of `setExceptionBreakpoints`."""
    if filterId == FILTER_RAISED:
        if STATE.raised_breakpoint is not None and STATE.raised_breakpoint.is_valid():
            if STATE.raised_breakpoint.only_unhandled:
                STATE.raised_breakpoint.delete()
        STATE.raised_breakpoint = RaisedBreakpoint()
        return STATE.raised_breakpoint
    if filterId == FILTER_UNHANDLED:
        STATE.unhandled_breakpoint = UnhandledBreakpoint()
        if STATE.raised_breakpoint is None or not STATE.raised_breakpoint.is_valid():
            STATE.raised_breakpoint = RaisedBreakpoint(only_unhandled=True)
        return STATE.unhandled_breakpoint
    return stock_catch_exception(filterId, **arguments)


def exception_info(*, threadId: int, **_arguments):
    exception = STATE.current
    if exception is None:
        raise DAPException("no exception")
    return {
        "exceptionId": exception.class_name,
        "description": exception.message,
        "breakMode": "unhandled" if exception.is_unhandled else "always",
        "details": {
            "message": exception.message,
            "typeName": exception.class_name,
            "evaluateName": "$exception",
            "stackTrace": "\n".join(exception.stack),
        },
    }


def describe_exception_stop():
    """The details of `stopped` for an exception, which is also written to the console."""
    exception = STATE.current
    frame, level = gdb.newest_frame(), 0
    while frame is not None and (frame.function() is None or not frame.find_sal().symtab) and level < 20:
        frame, level = frame.older(), level + 1
    STATE.frame_level = level
    position = frame.find_sal() if frame is not None else None
    title = "%s %s" % ("Unhandled exception" if exception.is_unhandled else "Exception", exception.class_name)
    place = " at %s" % place_of(position) if position is not None and position.symtab else ""
    stack = "".join("    raised in %s\n" % line for line in exception.stack)
    send_output("%s%s: %s\n%s" % (title, place, exception.message, stack), "important")
    text = "%s: %s" % (exception.class_name, exception.message)
    return {"reason": "exception", "description": title, "text": text}


def describe_signal_stop(signal):
    """The runtime library turns these signals into exceptions, after this stop."""
    class_name, text = SIGNALS[signal]
    if signal == "SIGSEGV":
        try:
            with parameters(language="c"):
                address = int(gdb.parse_and_eval("$_siginfo._sifields._sigfault.si_addr"))
            text += " reading or writing address $%X" % address
        except (gdb.error, RuntimeError) as error:
            log("address of the signal: %s" % error)
    STATE.signal_threads.add(gdb.selected_thread().global_num)
    title = "%s (%s)" % (class_name, signal)
    send_output("%s: %s\n" % (title, text), "important")
    return {"reason": "exception", "description": title, "text": text}


# A raise ends in a longjmp to the handler. GDB follows it only when the handler is in the frame of the step:
# otherwise `next`, `step` and `finish` would run until the next breakpoint.


class JumpBreakpoint(gdb.Breakpoint):
    """Finds the address where fpc_longjmp continues when it leaves the frame of a step."""

    def __init__(self, frame):
        self.thread_number = gdb.selected_thread().num
        self.target = None
        older = frame.older()
        self.stack_limit = stack_pointer(older) if older is not None else 1 << 64
        super().__init__("FPC_LONGJMP", gdb.BP_BREAKPOINT, internal=True)
        self.silent = True

    def stop(self):
        if is_calling() or gdb.selected_thread().num != self.thread_number:
            return False
        try:
            address, stack = self.read_jump_buffer()
        except (PascalError, RuntimeError, ValueError) as error:
            log("longjmp: %r" % error)
            return False
        if stack < self.stack_limit:
            return False
        self.target = address
        return True

    @staticmethod
    def read_jump_buffer():
        """(address, stack pointer)"""
        frame, pointer = gdb.newest_frame(), BACKEND.reader.pointer
        buffer = argument_register(frame, 0)
        if "aarch64" in frame.architecture().name():  # x19..x28, fp, lr, sp
            return pointer(buffer + 88), pointer(buffer + 96)
        if BACKEND.pointer_size == 8:  # rbx, rbp, r12..r15, rsp, rip
            return pointer(buffer + 56), pointer(buffer + 48)
        return pointer(buffer + 20), pointer(buffer + 16)  # ebx, esi, edi, ebp, esp, eip


def stack_pointer(frame):
    for register in ("rsp", "sp", "esp"):
        try:
            return int(frame.read_register(register))
        except (ValueError, gdb.error):
            pass
    raise PascalError("no stack pointer")


class ReturnBreakpoint(gdb.Breakpoint):
    """Stops when the program returns to a frame."""

    def __init__(self, frame):
        self.thread_number = gdb.selected_thread().num
        self.stack_limit = stack_pointer(frame)
        super().__init__("*%d" % frame.pc(), gdb.BP_BREAKPOINT, internal=True)
        self.silent = True

    def stop(self):
        if is_calling() or gdb.selected_thread().num != self.thread_number:
            return False
        return stack_pointer(gdb.newest_frame()) >= self.stack_limit


def has_line(frame):
    position = frame.find_sal()
    return position.symtab is not None and position.line > 0


def has_source(frame):
    return has_line(frame) and os.path.exists(frame.find_sal().symtab.fullname())


class Stepper:
    def __init__(self):
        self.jump = None
        self.landing = None
        self.caller = None

    def start(self, command):
        self.cancel()
        try:
            # From a `raise` the step begins in the frame that raises, which is not the newest one.
            frame = gdb.selected_frame() if command == "finish" else gdb.newest_frame()
            if is_pascal_frame(frame) and symbol_address("FPC_LONGJMP"):
                self.jump = JumpBreakpoint(frame)
        except (PascalError, RuntimeError) as error:
            log("step: %r" % error)

    def cancel(self):
        for breakpoint_ in (self.jump, self.landing, self.caller):
            try:
                if breakpoint_ is not None and breakpoint_.is_valid():
                    breakpoint_.delete()
            except RuntimeError as error:
                log("step: %s" % error)
        self.jump = self.landing = self.caller = None

    def handle_stop(self, event, breakpoints):
        """Whether the stop is an intermediate one, which the client must not see."""
        if self.jump is not None and self.jump in breakpoints and self.jump.target:
            target, self.jump.target = self.jump.target, None
            gdb.post_event(lambda: self.run_to_handler(target))
            return True
        if self.landing is not None and self.landing in breakpoints:
            gdb.post_event(self.enter_handler)
            return True
        reason = getattr(event, "details", {}).get("reason")
        if self.jump is not None and reason in ("end-stepping-range", "function-finished"):
            frame, caller = gdb.newest_frame(), nearest_frame_with_source()
            if caller is None and not has_line(frame) or caller is not None and caller != frame:
                gdb.post_event(lambda: self.leave_library(caller))
                return True
        gdb.post_event(self.cancel)
        return False

    def run_to_handler(self, target):
        self.landing = gdb.Breakpoint("*%d" % target, gdb.BP_BREAKPOINT, internal=True, temporary=True)
        self.landing.silent = True
        self.jump.enabled = False
        resume("continue &")

    def enter_handler(self):
        """The jump ends in the `try` statement: go to the first line of the handler."""
        self.landing = None
        self.start("next")
        resume("next &")


    def leave_library(self, caller):
        """The step ended in a library without debug information or source, normally because an event handler
        returned to it: continue until there is something to show, as Delphi and Lazarus do."""
        self.start("next")
        if caller is not None:
            self.caller = ReturnBreakpoint(caller)
        resume("continue &")


def nearest_frame_with_source():
    frame, count = gdb.newest_frame(), 0
    while frame is not None and count < 200:
        if frame.type() == gdb.NORMAL_FRAME and has_source(frame):
            return frame
        frame, count = frame.older(), count + 1
    return None


def resume(command):
    events_module._suppress_cont = True  # for the client the program is still running
    dap_module("startup").exec_and_log(command)


STEPPER = Stepper()


def stepping_request(command, stock):
    def run(**arguments):
        try:
            if arguments.get("threadId"):
                dap_module("state").set_thread(arguments["threadId"])
            if command == "finish":
                gdb.newest_frame().select()
            if arguments.get("granularity") != "instruction":
                STEPPER.start(command)
        except (gdb.error, RuntimeError) as error:
            log("step: %r" % error)
        return stock(**arguments)

    return run


stock_catch_exception = None


@installation_step
def install_exceptions():
    global stock_catch_exception
    stock_catch_exception = breakpoint_module._catch_exception
    breakpoint_module._catch_exception = catch_exception
    replace_request("exceptionInfo", exception_info)
    add_capabilities(exceptionBreakpointFilters=FILTERS, supportsExceptionInfoRequest=True)


@installation_step
def install_steps():
    commands = dap_module("server")._commands
    for name, command in (("next", "next"), ("stepIn", "step"), ("stepOut", "finish")):
        run = stepping_request(command, undecorated(commands[name]))
        # Only `stepOut` has a response to wait for.
        replace_request(name, run, response=name == "stepOut")


def on_stop(event, stock):
    """The handler of GDB's stop event."""
    if is_calling():
        return
    try:
        breakpoints = event.breakpoints if isinstance(event, gdb.BreakpointEvent) else []
        if STEPPER.handle_stop(event, breakpoints):
            events_module.inferior_running = False
            return
        signal = getattr(event, "stop_signal", None)
        Session.stop_details = {"reason": "step"} if STEPPER.caller in breakpoints else None
        stopped_by = (STATE.raised_breakpoint, STATE.unhandled_breakpoint)
        if STATE.current is not None and any(breakpoint_ in stopped_by for breakpoint_ in breakpoints):
            Session.stop_details = describe_exception_stop()
        else:
            STATE.clear()
            if signal in SIGNALS and Session.is_pascal:
                Session.stop_details = describe_signal_stop(signal)
    except (PascalError, RuntimeError, ValueError, AttributeError) as error:
        log("stop: %r" % error)
    stock(event)
