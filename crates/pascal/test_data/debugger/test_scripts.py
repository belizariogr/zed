"""Tests of the parts of the debugger scripts that need neither GDB, LLDB nor the compiler."""

import os
import struct
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../src/debugger/scripts"))

from pascal_evaluator import Evaluator, Parser, tokenize  # noqa: E402
from pascal_reader import Reader  # noqa: E402
from pascal_sources import SourceIndex  # noqa: E402
from pascal_types import (  # noqa: E402
    ARRAY,
    DYNAMIC_ARRAY,
    ENUM,
    POINTER,
    RECORD,
    SET,
    Field,
    PascalError,
    Type,
    Value,
    builtin_type,
    clean_generic,
    decode_extended,
    decode_text,
    demangle,
    format_datetime,
    format_float,
    quote,
)

INTEGER = builtin_type("Integer", 8)
STRING = builtin_type("AnsiString", 8)


class MemoryBackend:
    """Variables in a block of memory instead of a program."""

    pointer_size = 8
    base = 0x100000

    def __init__(self):
        self.memory = bytearray()
        self.variables = {}
        self.types = {}

    def allocate(self, data):
        address = self.base + len(self.memory)
        self.memory += data
        self.memory += bytes(-len(self.memory) % 8)
        return address

    def declare(self, name, type_, data):
        self.variables[name.lower()] = Value(type_, self.allocate(data))

    def text(self, value):
        """The address of the text of a string, after its header."""
        data = value.encode("utf-8")
        header = struct.pack("<HHiqq", 65001, 1, 0, 1, len(data))
        return self.allocate(header + data + b"\0") + len(header)

    def read(self, address, size):
        start = address - self.base
        if start < 0 or start + size > len(self.memory):
            raise PascalError("cannot read memory at $%X" % address)
        return bytes(self.memory[start : start + size])

    def write(self, address, data):
        self.memory[address - self.base : address - self.base + len(data)] = data

    def lookup(self, name, unit=None):
        return self.variables.get(name.lower())

    def find_type(self, name):
        return self.types.get(name.lower()) or builtin_type(name, 8)

    def lookup_static(self, _type, _name):
        return None

    def find_methods(self, _class_name, _name):
        return []

    def unit_source(self, _type):
        return None

    def is_unit(self, _name):
        return False

    def class_type(self, _name, _vmt):
        return None

    def find_procedures(self, _name, unit=None):
        return []

    def set_element_name(self, _type, _ordinal):
        return None


class EvaluatorTests(unittest.TestCase):
    def setUp(self):
        backend = self.backend = MemoryBackend()
        color = Type(ENUM, "TColor", 4, enumerators=[("clRed", 0), ("clGreen", 1), ("clBlue", 2)])
        point = Type(RECORD, "TPoint", 16, fields=[Field("X", 0, INTEGER), Field("Name", 8, STRING)])
        integers = Type(DYNAMIC_ARRAY, "TIntegers", 8, element=INTEGER)
        table = Type(ARRAY, None, 24, element=INTEGER, low=5, high=6)
        backend.types.update(tcolor=color, tpoint=point)
        backend.declare("Count", INTEGER, struct.pack("<i", -7))
        backend.declare("Title", STRING, struct.pack("<Q", backend.text("It's ação")))
        backend.declare("Empty", STRING, bytes(8))
        backend.declare("Color", color, struct.pack("<i", 1))
        backend.declare("Colors", Type(SET, "TColors", 4, element=color), struct.pack("<i", 0b101))
        backend.declare("Point", point, struct.pack("<iiQ", 3, 0, backend.text("origin")))
        items = backend.allocate(struct.pack("<qqiii", 1, 2, 10, 20, 30)) + 16
        backend.declare("Items", integers, struct.pack("<Q", items))
        backend.declare("Table", table, struct.pack("<ii", 50, 60))
        pointer = Type(POINTER, "PPoint", 8, element=point)
        backend.declare("Link", pointer, struct.pack("<Q", backend.variables["point"].address))
        self.reader = Reader(backend)

    def show(self, expression, **options):
        try:
            return self.reader.show(Evaluator(self.reader, **options).evaluate(expression))
        except PascalError as error:
            return "error: %s" % error

    def check(self, values, **options):
        for expression, expected in values.items():
            with self.subTest(expression):
                self.assertEqual(self.show(expression, **options), expected)

    def test_variables(self):
        self.check(
            {
                "count": "-7",
                "Title": "'It''s ação'",
                "Title[1]": "'I'",
                "Empty": "''",
                "Color": "clGreen",
                "Colors": "[clRed, clBlue]",
                "Point": "(X: 3; Name: 'origin')",
                "Point.name": "'origin'",
                "Items": "Length=3 [10, 20, 30]",
                "Items[2]": "30",
                "Table": "[50, 60]",
                "Table[6]": "60",
                "Link^.X": "3",
                "Link.Name": "'origin'",
            }
        )

    def test_operators(self):
        self.check(
            {
                "1 + 2 * 3": "7",
                "(1 + 2) * 3": "9",
                "-7 div 2": "-3",
                "-7 mod 2": "-1",
                "7 / 2": "3.5",
                "1 shl 4 or 1": "17",
                "$FF and not 1": "254",
                "%101 xor &7": "2",
                "'a' + 'b' = 'ab'": "True",
                "(Count < 0) and (Count <> -1)": "True",
                "Color = clGreen": "error: Identifier not found: clGreen",
                "Color = TColor.clGreen": "True",
                "TColor(2)": "clBlue",
                "TColor.clRed in Colors": "True",
                "[1..3, 7]": "[1..3, 7]",
                "@Count = nil": "False",
            }
        )

    def test_functions(self):
        self.check(
            {
                "Length(Title)": "11",
                "Length(Items) + High(Items)": "5",
                "Low(Table)": "5",
                "UpperCase(Title)": "'IT''S AÇÃO'",
                "Copy(Title, 1, 4)": "'It''s'",
                "Ord(Color)": "1",
                "Succ(Color)": "clBlue",
                "StrToInt('$10')": "16",
                "StrToInt('ten')": 'error: StrToInt: "ten" is an invalid integer',
                "IntToHex(255, 4)": "'00FF'",
                "Assigned(Link)": "True",
                "SizeOf(TPoint)": "16",
                "Count,x": "$FFFFFFF9",
                "255,b": "%11111111",
            }
        )

    def test_errors(self):
        self.check(
            {
                "": "error: unexpected 'end of expression'",
                "1 +": "error: unexpected 'end of expression'",
                "Missing": "error: Identifier not found: Missing",
                "Point.Y": "error: TPoint has no member 'Y'",
                "1 div 0": "error: division by zero",
                "Count := 1": "error: assignment is not allowed here",
            }
        )

    def test_assignment(self):
        self.check(
            {"Count := Count * 2": "-14", "Point.X := 9": "9", "Color := TColor.clBlue": "clBlue"},
            allow_assignment=True,
        )
        self.check({"Count": "-14", "Point.X": "9", "Color": "clBlue"})

    def test_damaged_memory(self):
        self.backend.declare("Bad", STRING, struct.pack("<Q", 0x123456789))
        self.assertIn("error", self.show("Bad"))
        self.assertIn("<", self.reader.short(self.backend.variables["bad"]))


class ParserTests(unittest.TestCase):
    def test_tokens(self):
        self.assertEqual(
            tokenize("&type.X := #13'a''b'#$41 1.5e3 1..2;")[:-1],
            [
                ("identifier", "type"),
                ("operator", "."),
                ("identifier", "X"),
                ("operator", ":="),
                ("string", "\ra'bA"),
                ("number", 1500.0),
                ("number", 1),
                ("operator", ".."),
                ("number", 2),
            ],
        )

    def test_precedence(self):
        tree = Parser("a or b and not c").parse()
        self.assertEqual(tree[:3], ("binary", "or", ("identifier", "a")))
        self.assertEqual(tree[3][:2], ("binary", "and"))


class TextTests(unittest.TestCase):
    def test_strings(self):
        self.assertEqual(quote("It's\r\n"), "'It''s'#13#10")
        self.assertEqual(quote(""), "''")
        self.assertEqual(decode_text(b"a\xe7", 1252), "aç")
        self.assertEqual(decode_text(b"a\xe7", 65001), "aç")

    def test_numbers(self):
        self.assertEqual(format_float(2.0), "2")
        self.assertEqual(format_float(struct.unpack("<f", struct.pack("<f", 0.1))[0], 4), "0.1")
        self.assertEqual(format_float(float("nan")), "Nan")
        self.assertEqual(decode_extended(bytes(7) + b"\xa0\x00\x40"), 2.5)
        self.assertEqual(decode_extended(bytes(10)), 0.0)

    def test_dates(self):
        self.assertEqual(format_datetime(46381.5), "2026-12-25 12:00:00 (46381.5)")
        self.assertEqual(format_datetime(46381.0), "2026-12-25 (46381)")
        self.assertEqual(format_datetime(0.25, "ttime"), "06:00:00 (0.25)")
        self.assertEqual(format_datetime(1e300), "1e+300")

    def test_symbols(self):
        self.assertEqual(demangle("SYSUTILS_$$_STRTOINT$ANSISTRING$$LONGINT"), ("SYSUTILS", None, [], "STRTOINT"))
        self.assertEqual(demangle("SHAPES$_$TSHAPE_$__$$_AREA$$DOUBLE"), ("SHAPES", "TSHAPE", [], "AREA"))
        self.assertEqual(demangle("P$DEMO$_$OUTER$LONGINT_$$_INNER"), ("DEMO", None, ["OUTER"], "INNER"))
        self.assertIsNone(demangle("main"))
        self.assertEqual(clean_generic("TFPGLIST$1$CRC713F463B_CRC4B04FC19"), "TFPGLIST<>")


class SourceTests(unittest.TestCase):
    SOURCE = """unit Sample;
interface
uses Classes, Other in 'other.pas';
type
  TSample = class
  private
    FItems: TStringList; { property Fake: String read FFake; }
  public
    property Items[Index: Integer]: String read GetItem write SetItem; default;
    property Name: String index 3 read FName;
  end;
implementation
procedure Handle;
begin
  try
    Run;
  except
    on E: EConvertError do
      Log(E.Message);
  end;
end;
end.
"""

    def test_index(self):
        with tempfile.TemporaryDirectory() as directory:
            path = os.path.join(directory, "sample.pas")
            with open(path, "w", encoding="utf-8") as file:
                file.write(self.SOURCE)
            index = SourceIndex()
            self.assertEqual(index.load(path).uses, ["classes", "other"])
            properties = index.find_class(path, "tsample").properties
            self.assertEqual(sorted(properties), ["items", "name"])
            self.assertTrue(properties["items"].is_default)
            self.assertEqual(properties["items"][:3], ("Items", "[Index: Integer]", "String"))
            self.assertEqual((properties["items"].read, properties["items"].write), ("GetItem", "SetItem"))
            self.assertEqual((properties["name"].read, properties["name"].index), ("FName", "3"))
            line = self.SOURCE[: self.SOURCE.index("Log(")].count("\n") + 1
            self.assertEqual(list(index.exception_clauses(path, line, 1)), [("E", "EConvertError")])
            self.assertIsNone(index.load(os.path.join(directory, "missing.pas")))


if __name__ == "__main__":
    unittest.main()
