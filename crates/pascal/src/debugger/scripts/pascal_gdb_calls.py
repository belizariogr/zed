"""Calls functions of the debuggee.

GDB does not know the calling convention of Pascal: hidden parameters for Self
and for managed results, reference counted strings. The functions are called as C
functions with those parameters made explicit, which works in 64 bit programs.
"""

import struct

import gdb

from pascal_gdb_symbols import execute_quietly, log, parameters, symbol_address
from pascal_types import (
    ANSI_STRING,
    ARRAY,
    CHAR,
    CURRENCY,
    DATETIME,
    DYNAMIC_ARRAY,
    FLOAT,
    GUID,
    INTERFACE,
    NUMBERS,
    RECORD,
    SHORT_STRING,
    STRINGS,
    UNICODE_STRING,
    VARIANT,
    PascalError,
    Value,
    builtin_type,
    text_value,
)

CALL_TIMEOUT = 5  # seconds
FLOATS = {4: "float", 8: "double"}
RETURNED_IN_MEMORY = (ANSI_STRING, UNICODE_STRING, DYNAMIC_ARRAY, INTERFACE, VARIANT, SHORT_STRING, RECORD)
PASSED_BY_ADDRESS = (RECORD, VARIANT, SHORT_STRING, ARRAY, GUID)


class CallState:
    """The breakpoints and event handlers must ignore what happens while an expression calls a function."""

    depth = 0


def is_calling():
    return CallState.depth > 0


def is_windows():
    return "windows" in execute_quietly("show osabi").lower()


def argument_register(frame, index):
    """An integer argument of a function that is stopped at its first instructions."""
    architecture = frame.architecture().name()
    if "aarch64" in architecture:
        registers = ("x0", "x1", "x2", "x3")
    elif "x86-64" in architecture or "x86_64" in architecture:
        registers = ("rcx", "rdx", "r8", "r9") if is_windows() else ("rdi", "rsi", "rdx", "rcx")
    elif "i386" in architecture:
        registers = ("eax", "edx", "ecx")
    else:
        registers = ("r0", "r1", "r2", "r3")
    value = frame.read_register(registers[index])
    return int(value) & ((1 << 8 * value.type.sizeof) - 1)


class RaiseGuard(gdb.Breakpoint):
    """Stops a called function that raises an exception, which would unwind the frames of GDB."""

    def __init__(self, reader):
        self.reader = reader
        self.message = None
        super().__init__("FPC_RAISEEXCEPTION", gdb.BP_BREAKPOINT, internal=True)
        self.silent = True

    def stop(self):
        self.message = "the function raised an exception"
        try:
            instance = argument_register(gdb.newest_frame(), 0)
            name = self.reader.class_name(self.reader.object_vmt(instance))
            self.message = "%s: %s" % (name, self.reader.exception_message(instance))
        except (gdb.error, RuntimeError, PascalError) as error:
            log("exception in a call: %s" % error)
        return True


class FunctionCaller:
    """The part of the GDB backend that runs code of the debuggee."""

    def choose_overload(self, candidates, arguments):
        """Compares the arguments with the names of the parameter types in the linker symbols."""
        best, best_score = None, 0
        for candidate in candidates:
            score = self.overload_score(candidate, arguments)
            if score is not None and (best is None or score > best_score):
                best, best_score = candidate, score
        if best is None:
            counts = sorted({str(len(candidate.parameters)) for candidate in candidates})
            raise PascalError("wrong number of parameters: %s expected" % " or ".join(counts))
        return best

    def overload_score(self, candidate, arguments):
        if candidate.parameters is None:
            return 0
        if len(candidate.parameters) != len(arguments):
            return None
        score = 1
        for name, argument in zip(candidate.parameters, arguments):
            wanted = self.type_in_symbol(name)
            if wanted is None:
                continue
            if wanted.kind == argument.kind:
                same_name = (wanted.name or "").lower() == (argument.type.name or "").lower()
                score += 3 if same_name else 2
            elif all((wanted.kind in kinds) == (argument.kind in kinds) for kinds in (STRINGS + (CHAR,), NUMBERS)):
                score += 1
            else:
                score -= 10
        return score

    def type_in_symbol(self, name):
        return self.find_type(name) or builtin_type(name.capitalize() if name.isupper() else name, self.pointer_size)

    def call_address(self, address, arguments, result="long long", guarded=True):
        """Calls a function with [(C type, literal)] as arguments and returns a gdb.Value."""
        if self.pointer_size != 8:
            raise PascalError("function calls are only available in 64 bit programs")
        types = ",".join(type_ for type_, _ in arguments) or "void"
        literals = ",".join(text for _, text in arguments)
        expression = "((%s(*)(%s))%d)(%s)" % (result, types, address, literals)
        frame = gdb.selected_frame()
        guard = RaiseGuard(self.reader) if guarded else None
        CallState.depth += 1
        try:
            with parameters(
                language="c",
                scheduler_locking="on",
                unwind_on_signal="on",
                unwindonsignal="on",  # the name before GDB 14
                direct_call_timeout=CALL_TIMEOUT,
                unwind_on_timeout="on",
            ):
                return gdb.parse_and_eval(expression)
        except gdb.error as error:
            message = guard.message if guard else None
            self.abandon_call()
            raise PascalError(message or str(error).split("\n")[0])
        finally:
            CallState.depth -= 1
            try:
                if guard is not None and guard.is_valid():
                    guard.delete()
                frame.select()
            except (gdb.error, RuntimeError) as error:
                log("after a call: %s" % error)

    @staticmethod
    def abandon_call():
        """Removes the frames of an interrupted call, which also restores the registers."""
        try:
            frame = gdb.newest_frame()
            for _ in range(200):
                if frame is None:
                    return
                if frame.type() == gdb.DUMMY_FRAME:
                    frame.select()
                    with parameters(confirm="off"):
                        gdb.execute("return", to_string=True)
                    return
                frame = frame.older()
        except (gdb.error, RuntimeError) as error:
            log("cannot abandon a call: %s" % error)

    def call(self, procedure, instance, arguments):
        """The result of a function as a Value. Its memory is never freed: the value may still be shown."""
        result = self.result_type(procedure)
        native_arguments = []
        if instance is not None:
            native_arguments.append(("long long", str(self.reader.pointer_of(instance))))
        memory = None
        if result is not None and result.kind in RETURNED_IN_MEMORY:
            if result.kind == RECORD and result.size <= 16:
                raise PascalError("functions that return small records cannot be called")
            memory = self.allocate(max(result.size, 32))
            native_arguments.append(("long long", str(memory)))
        names = procedure.parameters or []
        for index, argument in enumerate(arguments):
            wanted = self.type_in_symbol(names[index]) if index < len(names) else None
            native_arguments.append(self.native_argument(argument, wanted or argument.type))
        native_result = "long long"
        if result is not None and result.kind in (FLOAT, DATETIME):
            native_result = FLOATS.get(result.size, "long double")
        returned = self.call_address(procedure.address, native_arguments, native_result)
        if result is None:
            return text_value("(done)")
        if memory is not None:
            return self.string_or_pointer(Value(result, memory))
        if native_result != "long long":
            return Value(result, literal=float(returned))
        data = (int(returned) & 0xFFFFFFFFFFFFFFFF).to_bytes(8, "little")
        return self.string_or_pointer(Value(result, register=data))

    def result_type(self, procedure):
        try:
            block = gdb.block_for_pc(procedure.address)
            native = block.function.type.target() if block and block.function else None
            if native is not None and native.code != gdb.TYPE_CODE_VOID:
                return self.convert(native)
        except (gdb.error, RuntimeError):
            pass
        return self.type_in_symbol(procedure.result) if procedure.result else None

    def native_argument(self, value, type_):
        """(C type, literal)"""
        if type_.kind in (ANSI_STRING, UNICODE_STRING):
            if value.kind == type_.kind:
                return "long long", str(self.reader.pointer_of(value))
            text = self.reader.load(value)
            if not isinstance(text, str):
                raise PascalError("string expected")
            return "long long", str(self.new_string(text, type_.kind == UNICODE_STRING) if text else 0)
        if type_.kind in PASSED_BY_ADDRESS:
            if value.address is None:
                raise PascalError("parameters of the type %s are not supported" % self.reader.type_name(type_))
            return "long long", str(value.address)
        loaded = self.reader.load(value)
        if type_.kind in (FLOAT, DATETIME) and isinstance(loaded, (int, float)):
            return FLOATS.get(type_.size, "long double"), repr(float(loaded))
        if type_.kind == CURRENCY and isinstance(loaded, (int, float)):
            return "long long", str(int(round(loaded * 10000)))
        if isinstance(loaded, str) and len(loaded) == 1:
            loaded = ord(loaded)
        if not isinstance(loaded, int):
            raise PascalError("parameters of the type %s are not supported" % self.reader.type_name(type_))
        return "long long", str(int(loaded))

    def allocate(self, size):
        function = symbol_address("FPC_GETMEM")
        if not function:
            raise PascalError("the program has no function to allocate memory")
        memory = int(self.call_address(function, [("long long", str(size))]))
        self.write(memory, b"\0" * size)
        return memory

    def new_string(self, text, is_unicode):
        """The address of a constant string, whose reference count is -1."""
        data, unit_size, code_page = encode_string(text, is_unicode)
        address = self.allocate(24 + len(data) + 2) + 24
        length = struct.pack("<q", len(data) // unit_size)
        # See Reader.string_header.
        if self.has_short_string_header():
            header = struct.pack("<HHi", code_page, unit_size, -1)
        else:
            header = struct.pack("<HHIq", code_page, unit_size, 0, -1)
        header += length
        self.write(address - len(header), header + data + b"\0\0")
        return address

    def has_short_string_header(self):
        """FPC 3.3.1 made the string header shorter. It also added a field to TObject, which can be seen."""
        vmt = symbol_address("VMT_$SYSTEM_$$_TOBJECT")
        try:
            return not vmt or self.reader.signed(vmt, self.pointer_size) > self.pointer_size
        except PascalError:
            return True

    def assign_string(self, target, text):
        is_unicode = target.kind == UNICODE_STRING
        function = symbol_address("FPC_UNICODESTR_SETLENGTH" if is_unicode else "FPC_ANSISTR_SETLENGTH")
        if not function or target.address is None:
            raise PascalError("this string cannot be changed")
        data, unit_size, code_page = encode_string(text, is_unicode)
        arguments = [("long long", str(target.address)), ("long long", str(len(data) // unit_size))]
        if not is_unicode:
            arguments.append(("long long", str(code_page)))
        self.call_address(function, arguments)
        address = self.reader.pointer(target.address)
        if address:
            self.write(address, data)

    def has_exception_handler(self):
        """Whether a try..except, a try..finally or the implicit one of a procedure with managed variables is
        active in this thread, or None when it is not known. The runtime library does not tell them apart."""
        if is_windows():  # structured exception handling
            return None
        try:
            return self.reader.pointer(self.thread_variable("U_$SYSTEM_$$_EXCEPTADDRSTACK")) != 0
        except PascalError as error:
            log("exception handlers: %s" % error)
            return None

    def thread_variable(self, symbol):
        """The address of a threadvar for the selected thread."""
        address, relocate = symbol_address(symbol), symbol_address("FPC_THREADVAR_RELOCATE")
        if not address or not relocate:
            raise PascalError("no threadvar %s" % symbol)
        function = self.reader.pointer(relocate)
        if not function:  # a program without threads
            return address + self.pointer_size
        offset = str(self.reader.unsigned(address, 4))
        return int(self.call_address(function, [("unsigned int", offset)], guarded=False))


def encode_string(text, is_unicode):
    """(data, size of a code unit, code page)"""
    return (text.encode("utf-16-le"), 2, 1200) if is_unicode else (text.encode("utf-8"), 1, 65001)
