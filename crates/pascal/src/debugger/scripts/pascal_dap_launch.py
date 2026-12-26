"""Starts the program: launch, attach, its terminal and its output, for the debug adapter protocol."""

import codecs
import os
import re
import select
import shlex
import shutil
import tempfile
import threading
import time

import gdb

from pascal_dap_server import (
    DAPException,
    Session,
    current_server,
    detect_pascal,
    events_module,
    installation_step,
    log,
    replace_request,
    send_event,
    send_output,
    server_module,
)
from pascal_gdb_backend import BACKEND
from pascal_gdb_symbols import execute_quietly, symbol_address


def start_helper(target, args=()):
    """GDB keeps SIGCHLD on its main thread only when the helper is a gdb.Thread."""
    helper = getattr(gdb, "Thread", threading.Thread)
    try:
        helper(target=target, args=args, daemon=True).start()
    except TypeError:
        helper(target=target, args=args).start()

# Runs in the terminal of the client. It writes the name of the terminal to the file $1 and waits until GDB ($2)
# or the program end. The exit code of the program comes in the file $1.done.
TERMINAL_SCRIPT = """
tty > "$1.tmp" && mv "$1.tmp" "$1"
trap "" INT
while kill -0 "$2" 2>/dev/null && [ ! -e "$1.done" ]; do sleep 0.2; done
[ -e "$1.done" ] && printf "\\n[process exited with code %s]\\n" "$(cat "$1.done")"
rm -rf "$(dirname "$1")"
"""
# Messages of GDB that are only noise for the user of a graphical client.
GDB_NOISE = re.compile(
    r"^\s*$|No source file named|No line |No compiled code|Breakpoint \d+ |Make breakpoint pending|Function \""
    r"|\[(New |Thread |Inferior |Switching |Detaching|Attaching)|Starting program|Using host libthread"
    r"|Temporary breakpoint|warning: GDB: Failed to set controlling|Continuing|(Hardware )?[Ww]atchpoint"
)
GDB_PROBLEM = re.compile(r"(warning|error|Cannot|Could not)", re.I)


class Terminal:
    """The terminal of the program.

    The programs of Free Pascal flush each Write to a terminal but not to a pipe, and with a terminal of its own
    the output does not mix with the messages of GDB.
    """

    path = None
    descriptors = None  # (master, slave) of a terminal created here
    exit_code_file = None
    error = None
    ready = None  # threading.Event

    @classmethod
    def is_open(cls):
        return cls.path is not None or cls.descriptors is not None


class ReverseRequests:
    """Requests from the adapter to the client, which gdb.dap does not have."""

    def __init__(self):
        self.sequence = 900000  # far from the numbers that gdb.dap uses
        self.pending = {}  # {sequence number: [Event, response]}

    def send(self, server, command, arguments, timeout=20):
        self.sequence += 1
        received = threading.Event()
        entry = self.pending[self.sequence] = [received, None]
        # gdb.dap numbers every message itself, so the response has another number: see `receive`.
        server._send_json({"type": "request", "command": command, "arguments": arguments})
        received.wait(timeout)
        self.pending.pop(self.sequence, None)
        return entry[1]

    def receive(self, response):
        for entry in self.pending.values():  # there is at most one
            entry[1] = response
            entry[0].set()


REVERSE_REQUESTS = ReverseRequests()


def open_client_terminal(server, console, program, directory):
    """Asks the client for a terminal and returns the path of its device."""
    folder = tempfile.mkdtemp(prefix="pascal-debugger-")
    file = os.path.join(folder, "tty")
    response = REVERSE_REQUESTS.send(
        server,
        "runInTerminal",
        {
            "kind": "external" if console == "externalTerminal" else "integrated",
            "title": os.path.basename(program or "Pascal"),
            "cwd": directory or os.getcwd(),
            "args": ["/bin/sh", "-c", TERMINAL_SCRIPT, "sh", file, str(os.getpid())],
        },
    )
    if not response or not response.get("success"):
        shutil.rmtree(folder, ignore_errors=True)
        raise DAPException("Cannot open a terminal: %s" % ((response or {}).get("message") or "no answer"))
    for _ in range(100):
        if os.path.exists(file):
            Terminal.exit_code_file = file + ".done"
            with open(file) as terminal:
                return terminal.read().strip()
        time.sleep(0.05)
    raise DAPException("The terminal did not start")


def open_own_terminal(server):
    import termios

    master, slave = os.openpty()
    attributes = termios.tcgetattr(slave)
    attributes[1] &= ~termios.OPOST
    attributes[3] &= ~termios.ECHO
    termios.tcsetattr(slave, termios.TCSANOW, attributes)
    os.set_inheritable(master, False)
    Terminal.descriptors = (master, slave)
    gdb.execute("set inferior-tty " + os.ttyname(slave), to_string=True)
    # Nobody can type in this terminal: a program that reads finds the end of the input instead of waiting.
    gdb.execute("set args %s < /dev/null" % (gdb.parameter("args") or ""), to_string=True)
    start_helper(forward_output, (master, "stdout"))


def decode_error(error):
    return error.object[error.start : error.end].decode("cp1252", "replace"), error.end


codecs.register_error("pascal-cp1252", decode_error)


def forward_output(descriptor, category, is_wanted=None):
    """Sends the output as it arrives, also lines without an end (prompts) and text that is not UTF-8."""
    decoder = codecs.getincrementaldecoder("utf-8")("pascal-cp1252")
    while True:
        try:
            data = os.read(descriptor, 65536)
        except OSError:  # no process has the terminal open: the program did not start yet, or it ended
            time.sleep(0.05)
            continue
        if not data:
            return
        text = decoder.decode(data)
        if is_wanted is not None:
            text = "".join(line for line in text.splitlines(True) if is_wanted(line))
        if text:
            send_event("output", {"category": category, "output": text})


def wait_for_output():
    """The program ended: its last output must reach the client before that news."""
    if Terminal.descriptors is None:
        return
    for _ in range(50):
        time.sleep(0.01)  # also for the thread of forward_output to send what it already read
        if not select.select([Terminal.descriptors[0]], [], [], 0)[0]:
            return


def is_wanted_message(line):
    """This pipe has the messages of GDB, and the output of the program when there is no terminal for it."""
    if GDB_NOISE.match(line):
        return False
    return not Terminal.is_open() or GDB_PROBLEM.match(line) is not None


def read_inferior_output(server):
    stream = getattr(server, "_child_stream", None) or server.child_stream
    forward_output(stream.fileno(), "stdout", is_wanted_message)


def load_program(program, directory, arguments, environment):
    if directory:
        try:
            gdb.execute("cd " + directory, to_string=True)
        except gdb.error:
            raise DAPException("The working directory %s does not exist." % directory)
    if program:
        program = os.path.join(directory or os.getcwd(), program)
        if not os.path.exists(program) and os.path.exists(program + ".exe"):
            program += ".exe"
        if not os.path.exists(program):
            raise DAPException("%s does not exist. Build the project first." % program)
        try:
            gdb.execute("file " + re.sub(r"""([ \t\n\r\f\v\\'"])""", r"\\\1", program), to_string=True)
        except gdb.error as error:
            raise DAPException(str(error))
        detect_pascal()
        if not BACKEND.unit_files():
            send_output(
                "%s has no debug information: breakpoints will not stop and variables will not be shown. Compile it "
                "with -gw3 and without -Xs (Lazarus: Project Options > Debugging).\n" % os.path.basename(program),
                "important",
            )
    set_arguments(arguments)
    inferior = gdb.selected_inferior()
    for name, value in (environment or {}).items():
        if hasattr(inferior, "set_env") and value is None:
            inferior.unset_env(name)
        elif hasattr(inferior, "set_env"):  # GDB 16
            inferior.set_env(name, str(value))
        elif value is not None:
            gdb.execute("set environment %s = %s" % (name, value), to_string=True)


def set_arguments(arguments):
    if not arguments:
        return
    inferior = gdb.selected_inferior()
    if isinstance(arguments, str):
        gdb.execute("set args " + arguments, to_string=True)
    elif hasattr(inferior, "arguments"):  # GDB 15
        inferior.arguments = list(arguments)
    else:
        gdb.execute("set args " + " ".join(shlex.quote(argument) for argument in arguments), to_string=True)


def launch(
    *, program=None, cwd=None, args=(), env=None, stopOnEntry=False, console=None, setupCommands=(), **_arguments
):
    server = current_server()
    server_module.send_gdb_with_response(lambda: load_program(program, cwd, args, env))
    wants_terminal = console in ("integratedTerminal", "externalTerminal")
    if wants_terminal and os.name == "posix" and server_module.client_bool_capability("supportsRunInTerminalRequest"):
        Terminal.ready = threading.Event()

        def ask():
            try:
                Terminal.path = open_client_terminal(server, console, program, cwd)
            except (DAPException, OSError) as error:
                Terminal.error = str(error)
            Terminal.ready.set()

        # This thread must stay free: it is the one that receives the response.
        start_helper(ask)
    for command in setupCommands or ():
        text = command.get("text", "") if isinstance(command, dict) else str(command)
        server_module.send_gdb(lambda text=text: execute_quietly(text))

    def run():
        if Terminal.ready is not None:
            Terminal.ready.wait(30)
            if Terminal.error:
                send_event("output", {"category": "important", "output": Terminal.error + "\n"})
        server_module.send_gdb(lambda: set_terminal(server, console))
        server_module.send_gdb(lambda: start_program(stopOnEntry))

    Session.run = run
    # Breakpoints that come from now on are resolved at once, because the program is loaded.
    send_event("initialized")


def set_terminal(server, console):
    try:
        if Terminal.path:
            gdb.execute("set inferior-tty " + Terminal.path, to_string=True)
        elif os.name == "posix":
            open_own_terminal(server)
        elif console in ("integratedTerminal", "externalTerminal"):  # Windows only has the second one
            gdb.execute("set new-console on", to_string=True)
    except (gdb.error, OSError) as error:
        log("terminal: %r" % error)


def start_program(stop_on_entry):
    expect("process", "process")
    if not stop_on_entry:
        events_module.exec_and_expect_stop("run")
        return
    expect("stop", "entry")
    main = next((name for name in ("PASCALMAIN", "main") if symbol_address(name)), None)
    if main is None:  # a program without symbols
        events_module.exec_and_expect_stop("starti")
        return
    gdb.Breakpoint(main, gdb.BP_BREAKPOINT, internal=True, temporary=True).silent = True
    events_module.exec_and_expect_stop("run")


def expect(what, reason):
    """Tells gdb.dap the reason of the next event."""
    function = getattr(events_module, "expect_" + what, None)
    if function is not None:
        function(reason)


def attach(*, program=None, cwd=None, pid=None, target=None, coreFile=None, stopOnEntry=True, **_arguments):
    if program:
        server_module.send_gdb_with_response(lambda: load_program(program, cwd, None, None))
    if pid is not None:
        command = "attach %d" % int(pid)
    elif target is not None:
        command = "target remote " + target
    elif coreFile is not None:
        command = "core-file " + coreFile
    else:
        raise DAPException("attach needs `pid`, `target` or `coreFile`")

    def run():
        expect("process", "attach")
        expect("stop", "attach")
        try:
            gdb.execute(command, from_tty=True, to_string=True)
        except gdb.error as error:
            text = "Cannot attach: %s." % str(error).rstrip(".")
            if pid is not None and "permitted" in text:
                text += " On Linux allow it with: sudo sysctl kernel.yama.ptrace_scope=0"
            send_output(text + "\n", "important")
            send_event("terminated")
            return
        detect_pascal()
        if not stopOnEntry and coreFile is None:
            events_module.exec_and_expect_stop("continue")

    Session.run = lambda: server_module.send_gdb(run)
    send_event("initialized")


def configuration_done(**_arguments):
    """`launch` and `attach` answered at once: the program runs from here, in every version of GDB."""
    run, Session.run = Session.run, None
    if run is None:
        raise DAPException("launch or attach not specified")
    # It waits for the terminal of the client, whose response this thread receives.
    start_helper(run)


def initialize(**arguments):
    """Like that of GDB, but `initialized` is sent when the program is loaded."""
    current_server().config = arguments
    for name in ("lines", "columns"):
        value = arguments.get(name + "StartAt1")
        setattr(server_module, "_%s_start_at_1" % name, value if isinstance(value, bool) else True)
    return server_module._capabilities.copy()


def write_exit_code(code):
    if Terminal.exit_code_file:
        try:
            with open(Terminal.exit_code_file, "w") as file:
                file.write(str(code))
        except OSError as error:
            log("exit code: %s" % error)


@installation_step
def install_launch():
    replace_request("initialize", initialize, on_dap_thread=True)
    replace_request("launch", launch, on_dap_thread=True)
    replace_request("attach", attach, on_dap_thread=True)
    replace_request("configurationDone", configuration_done, on_dap_thread=True)


@installation_step
def install_messages():
    server_class = server_module.Server
    stock_handle_command, stock_send_json = server_class._handle_command, server_class._send_json

    def handle_command(server, message):
        if message.get("type") == "response":
            REVERSE_REQUESTS.receive(message)
            return None
        return stock_handle_command(server, message)

    def send_json(server, message):
        if message is not None:  # GDB 15 sends whatever _handle_command returns
            stock_send_json(server, message)

    server_class._handle_command = handle_command
    server_class._send_json = send_json
    server_class._read_inferior_output = read_inferior_output
