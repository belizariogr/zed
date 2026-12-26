"""Free Pascal and Lazarus support for GDB 15 or later: gdb -ix pascal_gdb.py [-i=dap]

With -i=dap the requests of the debug adapter protocol understand Pascal, see
pascal_dap_server. In the console the command `pas EXPRESSION` evaluates an
expression. PASCAL_DEBUG_LOG can have the path of a log file.
"""

import os
import sys

import gdb

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from pascal_evaluator import Evaluator  # noqa: E402
from pascal_gdb_backend import BACKEND  # noqa: E402
from pascal_gdb_symbols import log  # noqa: E402
from pascal_types import PascalError  # noqa: E402


class PascalPrint(gdb.Command):
    """Evaluate a Pascal expression: pas EXPRESSION"""

    def __init__(self):
        super().__init__("pas", gdb.COMMAND_DATA, gdb.COMPLETE_EXPRESSION)

    def invoke(self, argument, _from_tty):
        reader = BACKEND.reader
        try:
            value = Evaluator(reader, allow_calls=True, allow_assignment=True).evaluate(argument)
            print("%s = %s" % (reader.type_label(value), reader.show(value)))
            for name, child, _ in reader.children(value, argument)[:50]:
                print("  %s: %s = %s" % (name, reader.type_label(child), reader.short(child, 200)))
        except PascalError as error:
            raise gdb.GdbError(str(error))


PascalPrint()

if "gdb.dap" in sys.modules:
    try:
        import pascal_dap  # noqa: F401
    except Exception as error:  # the stock adapter is better than none
        log("no support for the debug adapter protocol: %r" % error)
        print("Pascal support is not available: %r" % error, file=sys.stderr)
