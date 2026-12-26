"""End to end tests of the debugger scripts: they debug real programs through the Debug Adapter Protocol.

    python3 test_debugger.py [-v] [Class[.test]]

Environment:
    PASCAL_TEST_FPC       the compiler (default: fpc)
    PASCAL_TEST_GDB       GDB 15 or newer, with Python (default: gdb)
    PASCAL_TEST_CODELLDB  codelldb of the CodeLLDB extension; the tests of LLDB are skipped without it
    PASCAL_TEST_UPDATE=1  write the values found into expected/ instead of comparing with them
"""

import contextlib
import ctypes
import difflib
import json
import os
import pty
import re
import shutil
import subprocess
import tempfile
import time
import unittest

from dap_client import CAPABILITIES, DapClient, RequestFailed

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPTS = os.path.join(HERE, "../../src/debugger/scripts")
PROGRAMS = os.path.join(HERE, "programs")
VARIABLES = os.path.join(PROGRAMS, "variables.lpr")
UNIT = os.path.join(PROGRAMS, "units", "ShapesUnit.pas")
INCLUDE = os.path.join(PROGRAMS, "include", "helpers.inc")
EXCEPTIONS = os.path.join(PROGRAMS, "exceptions.lpr")

FPC = os.environ.get("PASCAL_TEST_FPC") or "fpc"
GDB = os.environ.get("PASCAL_TEST_GDB") or "gdb"
CODELLDB = os.environ.get("PASCAL_TEST_CODELLDB")
IS_UPDATING = bool(os.environ.get("PASCAL_TEST_UPDATE"))

VARIANTS = {
    "dwarf2": ["-gw2"],
    "dwarf2-sets": ["-gw2", "-godwarfsets"],
    "dwarf3": ["-gw3"],
    "dwarf3-sets": ["-gw3", "-godwarfsets"],
    "dwarf3-prefix": ["-gw3", "-godwarfmethodclassprefix"],
    "dwarf3-separate": ["-gw3", "-Xg"],
    "dwarf4": ["-gw4"],
    "default": ["-g"],
    "optimized": ["-gw3", "-O3"],
    "none": ["-Xs"],
}

temporary_directory = tempfile.TemporaryDirectory(prefix="pascal-debugger-")


def tearDownModule():
    temporary_directory.cleanup()


def compiled(source, variant="dwarf3"):
    """The path of the program, which is compiled the first time."""
    directory = os.path.join(temporary_directory.name, variant)
    program = os.path.join(directory, os.path.splitext(os.path.basename(source))[0])
    if not os.path.exists(program):
        os.makedirs(directory, exist_ok=True)
        options = ["-l-", "-vew", "-gl" if variant != "none" else "-g-", *VARIANTS[variant]]
        paths = ["-Fuunits", "-Fiinclude", "-FU" + directory, "-FE" + directory]
        process = subprocess.run(
            [FPC, *options, *paths, os.path.basename(source)], cwd=PROGRAMS, capture_output=True, text=True
        )
        if process.returncode != 0:
            raise RuntimeError("the compiler failed:\n" + process.stdout + process.stderr)
    return program


def line_of(source, tag):
    with open(source, encoding="utf-8") as file:
        return next(number for number, line in enumerate(file, 1) if tag in line)


def without_addresses(text):
    text = re.sub(r"\$[0-9A-F]{6,16}\b", "$ADDRESS", text)
    return re.sub(r"0x[0-9a-f]{6,16}\b", "0xADDRESS", text)


class Session:
    """A program being debugged with one of the engines."""

    def __init__(self, engine="gdb", options=None):
        self.engine = engine
        environment = dict(os.environ, PYTHONDONTWRITEBYTECODE="1", PASCAL_DEBUG_OPTIONS=json.dumps(options or {}))
        if engine == "gdb":
            command = [GDB, "-q", "-ix", os.path.join(SCRIPTS, "pascal_gdb.py"), "-i=dap"]
        else:
            command = [CODELLDB]
        self.client = DapClient(command, environment)
        self.request = self.client.request
        self.capabilities = self.request("initialize", **CAPABILITIES)
        self.thread = None
        self.frames = []

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.client.close()

    def start(self, program, breakpoints=(), filters=(), command="launch", **arguments):
        """Start until the first stop. A breakpoint is (source, tag of the line, optional extra attributes)."""
        if self.engine == "lldb":
            scripts = os.path.join(SCRIPTS, "pascal_lldb.py")
            arguments.setdefault("initCommands", ["command script import %s" % scripts])
            arguments.setdefault("preRunCommands" if command == "launch" else "postRunCommands", ["pascal_prepare"])
            arguments.setdefault("expressions", "python")
            arguments.setdefault("console", "internalConsole")
        started = self.client.send(command, program=program, cwd=PROGRAMS, **arguments)
        if self.client.wait_for_event("initialized", timeout=20) is None:
            self.client.wait_for(started)
            raise RequestFailed("not initialized")
        by_source = {}
        for source, tag, *attributes in breakpoints:
            line = line_of(source, tag) if isinstance(tag, str) else tag
            by_source.setdefault(source, []).append({"line": line, **(attributes[0] if attributes else {})})
        for source, lines in by_source.items():
            self.request("setBreakpoints", source={"path": source}, breakpoints=lines)
        if self.engine == "gdb":
            self.request("setExceptionBreakpoints", filters=list(filters))
        self.request("configurationDone")
        self.client.wait_for(started)
        return self.stopped()

    def stopped(self, timeout=30):
        """The body of the next `stopped` event, or None when the program ends."""
        event = self.client.wait_for_event("stopped", "terminated", timeout=timeout)
        if event is None:
            raise AssertionError("the program did not stop nor end\n" + self.client.text_of())
        if event["event"] == "terminated":
            self.frames = []
            return None
        self.thread = event["body"]["threadId"]
        self.frames = self.request("stackTrace", threadId=self.thread)["stackFrames"]
        return event["body"]

    def resume(self, command="continue"):
        self.client.send(command, threadId=self.thread)
        return self.stopped()

    def place(self):
        """The function and the line of the first frame with source."""
        frame = next((frame for frame in self.frames if frame.get("line") and frame.get("source")), None)
        return (frame["name"].split(".")[-1], frame["line"]) if frame else None

    def evaluate(self, expression, context="watch", frame=0):
        frame = self.frames[frame]["id"]
        return self.request("evaluate", expression=expression, frameId=frame, context=context)

    def value(self, expression, context="watch", frame=0):
        try:
            return self.evaluate(expression, context, frame)["result"]
        except RequestFailed as error:
            return "error: %s" % error

    def children(self, reference):
        return self.request("variables", variablesReference=reference)["variables"]

    def locals_reference(self, frame=0):
        return self.request("scopes", frameId=self.frames[frame]["id"])["scopes"][0]["variablesReference"]

    def locals(self, frame=0):
        return {variable["name"]: variable for variable in self.children(self.locals_reference(frame))}


@contextlib.contextmanager
def running_program():
    """A process that is not a child of the debugger."""
    allow_any_tracer = 0x59616D61, ctypes.c_ulong(-1)
    library = ctypes.CDLL(None)
    process = subprocess.Popen(
        [compiled(VARIABLES), "loop"],
        stdout=subprocess.DEVNULL,
        preexec_fn=lambda: library.prctl(*allow_any_tracer, 0, 0, 0),
    )
    try:
        time.sleep(1)
        yield process
    finally:
        process.kill()
        process.wait()


# Values


def read_expressions():
    sections = {}
    with open(os.path.join(HERE, "expressions.txt"), encoding="utf-8") as file:
        for line in filter(None, map(str.strip, file)):
            if re.fullmatch(r"\[BP_\w+\]", line):
                sections[line[1:-1]] = expressions = []
            else:
                expressions.append(line)
    return sections


def shortened(text):
    return text if len(text) <= 120 else "%s... (%d characters)" % (text[:80], len(text))


def describe_values(engine, variant):
    """Every variable, with its children, and the value of every expression of expressions.txt."""
    expressions = read_expressions()
    sources = {tag: UNIT if tag == "BP_METHOD" else VARIABLES for tag in expressions}
    tags = {line_of(source, tag): tag for tag, source in sources.items()}
    lines = []

    def add_variables(session, reference, depth):
        for variable in session.children(reference):
            if variable["name"] in ("[raw]", "$parentfp"):
                continue
            value = shortened(variable["value"].replace("\n", "\\n"))
            lines.append("%s%s: %s = %s" % ("  " * depth, variable["name"], variable.get("type"), value))
            if variable["variablesReference"] and depth == 1:
                add_variables(session, variable["variablesReference"], depth + 1)

    # The variable of `on E: Exception` is known when the debugger sees the `raise`, also if it is ignored.
    with Session(engine, {"ignore_exceptions": ["Exception"]}) as session:
        breakpoints = [(source, tag) for tag, source in sources.items()]
        stop = session.start(compiled(VARIABLES, variant), breakpoints, ["pascal"])
        while stop:
            name, line = session.place()
            lines.append("[%s] %s" % (tags[line], name))
            add_variables(session, session.locals_reference(), 1)
            for expression in expressions[tags[line]]:
                try:
                    result = session.evaluate(expression)
                    lines.append("%s => %s <%s>" % (expression, shortened(result["result"]), result.get("type")))
                except RequestFailed as error:
                    lines.append("%s => error: %s" % (expression, error))
            lines.append("")
            stop = session.resume()
    return without_addresses("\n".join(lines))


class ValueTests(unittest.TestCase):
    def check(self, engine, variant, ignores_case=False):
        found = describe_values(engine, variant)
        path = os.path.join(HERE, "expected", "%s.txt" % engine)
        if IS_UPDATING and variant == "dwarf3":
            with open(path, "w", encoding="utf-8") as file:
                file.write(found)
            return
        with open(path, encoding="utf-8") as file:
            expected = file.read()
        if ignores_case:
            # DWARF 2 has the names in upper case; some of them are not in the source files of the program.
            expected, found = expected.lower(), found.lower()
        difference = "\n".join(difflib.unified_diff(expected.splitlines(), found.splitlines(), lineterm="", n=1))
        self.assertFalse(difference, "\n" + difference)

    def test_dwarf2(self):
        self.check("gdb", "dwarf2", ignores_case=True)

    def test_dwarf2_sets(self):
        self.check("gdb", "dwarf2-sets", ignores_case=True)

    def test_dwarf3(self):
        self.check("gdb", "dwarf3")

    def test_dwarf3_sets(self):
        self.check("gdb", "dwarf3-sets")

    def test_dwarf3_with_class_prefix(self):
        self.check("gdb", "dwarf3-prefix")

    def test_dwarf3_in_a_separate_file(self):
        self.check("gdb", "dwarf3-separate")

    def test_dwarf4(self):
        self.check("gdb", "dwarf4")

    def test_default_format(self):
        self.check("gdb", "default", ignores_case=True)

    @unittest.skipUnless(CODELLDB, "needs PASCAL_TEST_CODELLDB")
    def test_lldb(self):
        self.check("lldb", "dwarf3")


# GDB


class BreakpointTests(unittest.TestCase):
    def test_conditions(self):
        breakpoints = [
            (VARIABLES, "BP_STRINGS", {"condition": "AnsiS = 'never'"}),
            (VARIABLES, "BP_NESTED", {"condition": "(X = 5) and (OuterText <> 'abc')"}),
            (VARIABLES, "BP_RESULT", {"condition": "Unknown = 1"}),
        ]
        with Session() as session:
            session.start(compiled(VARIABLES), breakpoints)
            self.assertEqual(session.place(), ("Inner", line_of(VARIABLES, "BP_NESTED")))
            session.resume()
            self.assertEqual(session.place(), ("OuterProc", line_of(VARIABLES, "BP_RESULT")))
            self.assertIn("Unknown", session.client.text_of("important"))

    def test_hit_counts(self):
        with Session() as session:
            session.start(compiled(VARIABLES), [(VARIABLES, "BP_LOOP", {"hitCondition": "3"})], args=["loop"])
            first = int(session.value("I"))

            def next_hits(condition):
                breakpoints = [{"line": line_of(VARIABLES, "BP_LOOP"), "hitCondition": condition}]
                answer = session.request("setBreakpoints", source={"path": VARIABLES}, breakpoints=breakpoints)
                if not answer["breakpoints"][0]["verified"]:
                    return answer["breakpoints"][0]["message"]
                start = int(session.value("I"))
                return [int(session.value("I")) - start for _ in range(2) if session.resume()]

            self.assertEqual(first, 3)
            self.assertEqual(next_hits("3"), [1, 2])  # the same breakpoint, which was already hit
            self.assertEqual(next_hits("4"), [4, 5])
            self.assertEqual(next_hits("%  5"), [5, 10])
            self.assertEqual(next_hits("> 2"), [3, 4])
            self.assertIn("invalid hit count 'often'", next_hits("often"))

    def test_log_message(self):
        message = "Result={Result} length={Length(Result)} double={OuterLocal * 2}"
        with Session() as session:
            self.assertIsNone(session.start(compiled(VARIABLES), [(VARIABLES, "BP_RESULT", {"logMessage": message})]))
            self.assertIn("Result=outer47 length=7 double=84", session.client.text_of())

    def test_paths_in_any_case(self):
        paths = [INCLUDE, UNIT, UNIT.lower(), UNIT.replace("units", "Units")]
        with Session() as session:
            session.start(compiled(VARIABLES), stopOnEntry=True)
            for path in paths:
                line = line_of(INCLUDE, "BP_INCLUDE") if path == INCLUDE else line_of(UNIT, "BP_METHOD")
                arguments = {"source": {"path": path}, "breakpoints": [{"line": line}]}
                breakpoint_ = session.request("setBreakpoints", **arguments)["breakpoints"][0]
                self.assertTrue(breakpoint_["verified"], path)
                self.assertTrue(os.path.exists(breakpoint_["source"]["path"]), breakpoint_["source"]["path"])
                session.request("setBreakpoints", source={"path": path}, breakpoints=[])

    def test_function(self):
        with Session() as session:
            session.start(compiled(VARIABLES), [(VARIABLES, "BP_MAIN")])
            breakpoint_ = session.request("setFunctionBreakpoints", breakpoints=[{"name": "CallHelper"}])
            self.assertTrue(breakpoint_["breakpoints"][0]["verified"])
            session.resume()
            self.assertEqual(session.place()[0], "CallHelper")

    def test_data(self):
        with Session() as session:
            session.start(compiled(VARIABLES), [(UNIT, "BP_METHOD")])
            instance = session.locals()["Self"]["variablesReference"]
            information = session.request("dataBreakpointInfo", variablesReference=instance, name="FRadius")
            breakpoints = [{"dataId": information["dataId"], "accessType": "write"}]
            session.request("setDataBreakpoints", breakpoints=breakpoints)
            self.assertEqual(session.resume()["reason"], "data breakpoint")
            self.assertEqual(session.value("FRadius"), "5")


class EditingTests(unittest.TestCase):
    def test_set_variable(self):
        values = {
            "AnsiS": ("'novo ção' + #33", "'novo ção!'"),
            "UniS": ("'unicode €'", "'unicode €'"),
            "Ch": ("'z'", "'z'"),
            "EmptyS": ("without quotes", "'without quotes'"),
            "PC": ("nil", "nil"),
        }
        with Session() as session:
            session.start(compiled(VARIABLES), [(VARIABLES, "BP_STRINGS")])
            reference = session.locals_reference()
            for name, (text, expected) in values.items():
                result = session.request("setVariable", variablesReference=reference, name=name, value=text)
                self.assertEqual(result["value"], expected)
                self.assertEqual(session.value(name), expected)
            with self.assertRaises(RequestFailed):
                session.request("setVariable", variablesReference=reference, name="Short10", value="'0123456789ABC'")
            session.resume()
            self.assertIn("novo ção!", session.client.text_of("stdout"))

    def test_set_fields_and_expressions(self):
        with Session() as session:
            session.start(compiled(VARIABLES), [(VARIABLES, "BP_OBJECTS")])
            shape = session.locals()["Shape"]["variablesReference"]
            session.children(shape)
            for name, value in (("FRadius", "7.5"), ("FColor", "clRed"), ("FName", "'renamed'")):
                result = session.request("setVariable", variablesReference=shape, name=name, value=value)
                self.assertEqual(result["value"], value)
            frame = session.frames[0]["id"]
            session.request("setExpression", expression="Rec.X", value="Rec.Y * 10", frameId=frame)
            self.assertEqual(session.value("Rec.X"), "20")
            self.assertEqual(session.value("Shape.Description"), "'TCircle:renamed'")

    def test_console(self):
        with Session() as session:
            session.start(compiled(VARIABLES), [(VARIABLES, "BP_STRINGS")], args=["a", "b c"], env={"FOO": "bar baz"})
            self.assertEqual(session.value("AnsiS := 'changed'", "repl"), "'changed'")
            self.assertEqual(session.value("AnsiS", "repl"), "'changed'")
            self.assertEqual(session.value("GetEnvironmentVariable('FOO')", "repl"), "'bar baz'")
            self.assertIn("TestStrings", session.value("bt 1", "repl"))
            self.assertIn("= 2", session.value("-exec print 1+1", "repl"))
            self.assertIn("StrToInt", session.value("StrToInt('zzz')", "repl"))

    def test_hover_does_not_call_functions(self):
        with Session() as session:
            session.start(compiled(VARIABLES), [(VARIABLES, "BP_OBJECTS")])
            self.assertEqual(session.value("Shape.FName", "hover"), "'Círculo'")
            self.assertIn("error", session.value("Shape.Area", "hover"))
            self.assertTrue(session.value("Shape.Area", "watch").startswith("19.6"))
        with Session(options={"call_functions": "never"}) as session:
            session.start(compiled(VARIABLES), [(VARIABLES, "BP_OBJECTS")])
            self.assertIn("error", session.value("Shape.Area", "watch"))

    def test_completions(self):
        with Session() as session:
            session.start(compiled(VARIABLES), [(VARIABLES, "BP_OBJECTS")])
            frame = session.frames[0]["id"]
            targets = session.request("completions", text="Shape.F", column=8, frameId=frame)["targets"]
            self.assertLessEqual({"FName", "FColor", "FRadius"}, {target["label"] for target in targets})


class SteppingTests(unittest.TestCase):
    """Steps continue in the handler of an exception instead of running until the next breakpoint."""

    def steps(self, tag, commands, filters=()):
        with Session() as session:
            session.start(compiled(EXCEPTIONS), [(EXCEPTIONS, tag)], filters)
            places = []
            for command in commands:
                stop = session.resume(command)
                places.append((session.place()[0], self.lines[session.place()[1] - 1]) if stop else None)
        return places

    @classmethod
    def setUpClass(cls):
        with open(EXCEPTIONS, encoding="utf-8") as file:
            cls.lines = [line.strip() for line in file]

    def test_over(self):
        expected = [
            ("WithFinally", "WriteLn('finally');"),
            ("WithExcept", "WriteLn('handled');"),
            ("WithExcept", "WriteLn('end of the handler');"),
        ]
        self.assertEqual(self.steps("BP_CALLER", ["next"] * 3), expected)
        self.assertEqual(self.steps("BP_HANDLER", ["next"] * 2), expected[1:])

    def test_out(self):
        self.assertEqual(self.steps("BP_RAISE", ["stepOut"]), [("WithFinally", "WriteLn('finally');")])

    def test_into(self):
        steps = self.steps("BP_CALLER", ["stepIn"] * 3)
        self.assertEqual([name for name, _ in steps], ["Fail", "Fail", "WithFinally"])

    def test_over_with_a_stop_at_the_exception(self):
        steps = self.steps("BP_CALLER", ["next", "next"], ["pascal"])
        self.assertEqual([name for name, _ in steps], ["Fail", "WithFinally"])


class ExceptionTests(unittest.TestCase):
    ALL = ("pascal", "pascal-unhandled")

    def stops(self, source, filters, options=None, **arguments):
        with Session(options=options) as session:
            stop = session.start(compiled(source), filters=filters, **arguments)
            texts = []
            while stop:
                self.assertEqual(stop["reason"], "exception")
                texts.append(stop["text"])
                stop = session.resume()
        return texts

    def test_filters(self):
        raised = [
            "Exception: Falha número 1",
            "EMyError: Meu erro",
            'EConvertError: "abc" is an invalid integer',
            "EMyError: não tratada",
        ]
        self.assertEqual(self.stops(VARIABLES, self.ALL, args=["raise"]), raised)
        self.assertEqual(self.stops(VARIABLES, ["pascal-unhandled"], args=["raise"]), raised[-1:])
        self.assertEqual(self.stops(VARIABLES, [], args=["raise"]), [])

    def test_ignored_classes(self):
        descendants = {"ignore_exceptions": ["exception"]}
        self.assertEqual(self.stops(VARIABLES, self.ALL, descendants), [])
        exact = {"ignore_exact_exceptions": ["EConvertError", "EMyError"]}
        self.assertEqual(self.stops(VARIABLES, self.ALL, exact), ["Exception: Falha número 1"])

    def test_information(self):
        with Session() as session:
            session.start(compiled(VARIABLES), filters=self.ALL)
            stop = session.resume()
            self.assertEqual(stop["text"], "EMyError: Meu erro")
            information = session.request("exceptionInfo", threadId=session.thread)
            self.assertEqual((information["exceptionId"], information["description"]), ("EMyError", "Meu erro"))
            frame = next(index for index, frame in enumerate(session.frames) if frame["name"] == "TestExceptions")
            self.assertEqual(session.value("$exception.Message", frame=frame), "'Meu erro'")
            self.assertEqual(session.value("E2.ErrorCodeX", frame=frame), "77")
            self.assertIn("$exception", session.locals(frame))
            line = line_of(VARIABLES, "raise E2;")
            message = "Exception EMyError at variables.lpr:%d: Meu erro" % line
            self.assertIn(message, session.client.text_of("important"))

    def test_unhandled(self):
        for argument, text in (("unhandled", "EConvertError: without a handler"), ("finally", "Exception: from Fail")):
            with self.subTest(argument), Session() as session:
                program = compiled(EXCEPTIONS)
                stop = session.start(program, filters=["pascal-unhandled"], args=[argument])
                self.assertEqual(stop["text"], text)
                self.assertIsNone(session.resume())
                self.assertIn("exited with code 217", session.client.text_of("console"))

    def test_access_violation(self):
        with Session() as session:
            stop = session.start(compiled(VARIABLES), filters=["pascal-unhandled"], args=["av"])
            self.assertIn("SIGSEGV", json.dumps(stop))
            self.assertEqual(session.place()[1], line_of(VARIABLES, "PInteger(nil)^ := 1"))


class LaunchTests(unittest.TestCase):
    def test_terminal(self):
        output = []
        terminal = []

        def run_in_terminal(request):
            arguments = request["arguments"]["args"]
            descriptor, program_side = pty.openpty()
            streams = dict.fromkeys(("stdin", "stdout", "stderr"), program_side)
            process = subprocess.Popen(arguments, preexec_fn=lambda: os.login_tty(program_side), **streams)
            os.close(program_side)
            terminal.append(descriptor)
            session.client.respond(request, {"processId": process.pid, "shellProcessId": process.pid})
            try:
                while data := os.read(descriptor, 4096):
                    output.append(data)
            except OSError:
                pass

        with Session() as session:
            session.client.on_request = run_in_terminal
            breakpoints = [(VARIABLES, "BP_STRINGS")]
            session.start(compiled(VARIABLES), breakpoints, console="integratedTerminal", args=["read"])
            self.assertEqual(session.place()[0], "TestStrings")
            session.client.send("continue", threadId=session.thread)
            end = time.monotonic() + 10
            while b"nome? " not in b"".join(output) and time.monotonic() < end:
                time.sleep(0.05)
            os.write(terminal[0], "digitação\n".encode())
            self.assertIsNone(session.stopped())
            while "lido: digitação" not in b"".join(output).decode() and time.monotonic() < end:
                time.sleep(0.05)
        self.assertIn("lido: digitação", b"".join(output).decode())

    def test_attach(self):
        with running_program() as process:
            with Session() as session:
                session.start(None, [(VARIABLES, "BP_LOOP")], command="attach", pid=process.pid)
                while session.frames and session.place() != ("program variables", line_of(VARIABLES, "BP_LOOP")):
                    session.resume()
                self.assertTrue(session.value("I").isdigit())
                session.request("setBreakpoints", source={"path": VARIABLES}, breakpoints=[])
                session.request("disconnect", terminateDebuggee=False)
            time.sleep(0.5)
            self.assertIsNone(process.poll())

    def test_missing_program(self):
        with Session() as session, self.assertRaisesRegex(RequestFailed, "does not exist. Build the project first"):
            session.start("./missing")

    def test_program_without_debug_information(self):
        with Session() as session:
            self.assertEqual(session.start(compiled(VARIABLES, "none"), stopOnEntry=True)["reason"], "entry")
            self.assertIn("has no debug information", session.client.text_of("important"))


@unittest.skipUnless(CODELLDB, "needs PASCAL_TEST_CODELLDB")
class LldbTests(unittest.TestCase):
    def test_exceptions(self):
        with Session("lldb") as session:
            self.assertTrue(session.start(compiled(EXCEPTIONS), args=["unhandled"]))
            output = session.client.text_of()
            line = line_of(EXCEPTIONS, "BP_RAISE")
            self.assertIn("Exception Exception at exceptions.lpr:%d: from Fail" % line, output)
            session.resume()
            session.resume()
            self.assertIn("without a handler", session.client.text_of())

    def test_attach(self):
        with running_program() as process, Session("lldb") as session:
            session.start(compiled(VARIABLES), [(VARIABLES, "BP_LOOP")], command="attach", pid=process.pid)
            self.assertEqual(session.place()[1], line_of(VARIABLES, "BP_LOOP"))
            self.assertTrue(session.value("I").isdigit())

    def test_ignored_exceptions(self):
        with Session("lldb", {"ignore_exceptions": ["Exception"]}) as session:
            self.assertIsNone(session.start(compiled(EXCEPTIONS)))
        with Session("lldb", {"break_on_exceptions": "never"}) as session:
            self.assertIsNone(session.start(compiled(EXCEPTIONS)))

    def test_program_without_debug_information(self):
        with Session("lldb") as session:
            self.assertIsNone(session.start(compiled(EXCEPTIONS, "none")))
            self.assertIn("has no debug information", session.client.text_of())

    def test_condition(self):
        breakpoints = [
            (VARIABLES, "BP_STRINGS", {"condition": "AnsiS = 'never'"}),
            (VARIABLES, "BP_NESTED", {"condition": "(X = 5) and (OuterText <> 'abc')"}),
        ]
        with Session("lldb") as session:
            session.start(compiled(VARIABLES), breakpoints)
            self.assertEqual(session.place(), ("Inner", line_of(VARIABLES, "BP_NESTED")))


if __name__ == "__main__":
    if not shutil.which(FPC) or not shutil.which(GDB):
        raise SystemExit("these tests need the Free Pascal compiler (%s) and GDB (%s)" % (FPC, GDB))
    unittest.main()
