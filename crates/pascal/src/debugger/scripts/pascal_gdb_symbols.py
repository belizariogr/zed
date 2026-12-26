"""Helpers for GDB and the linker symbols of a Free Pascal program.

The debug information of Free Pascal does not list the methods of the classes,
GDB finds global symbols only by their exact case and the runtime library
normally has no debug information at all. The symbol table of the executable has
all of it in the mangled names, which are described in pascal_types.demangle.
"""

import os
import re
import struct

import gdb

LOG_FILE = os.environ.get("PASCAL_DEBUG_LOG")


def log(text):
    if LOG_FILE:
        try:
            with open(LOG_FILE, "a") as file:
                file.write(text + "\n")
        except OSError:
            pass


def execute_quietly(command):
    """The output of a GDB command, or an empty text when it fails."""
    try:
        return gdb.execute(command, to_string=True)
    except (gdb.error, RuntimeError):
        return ""


class parameters:
    """Changes GDB parameters inside a `with`. Those that this version of GDB does not have are ignored."""

    def __init__(self, **values):
        self.values = {name.replace("_", "-"): value for name, value in values.items()}
        self.saved = []

    def __enter__(self):
        for name, value in self.values.items():
            try:
                previous = gdb.parameter(name)
                gdb.execute("set %s %s" % (name, value), to_string=True)
            except (gdb.error, RuntimeError):
                continue
            if isinstance(previous, bool):
                previous = "on" if previous else "off"
            self.saved.append((name, "unlimited" if previous is None else previous))

    def __exit__(self, *_):
        for name, previous in reversed(self.saved):
            execute_quietly("set %s %s" % (name, previous))


def symbol_address(name):
    """The address of a linker symbol, or 0."""
    try:
        with parameters(language="c"):
            return int(gdb.parse_and_eval("(unsigned long long)&'%s'" % name))
    except (gdb.error, RuntimeError):
        return 0


def symbol_at(address):
    """The linker symbol that contains an address, or None."""
    match = re.match(r"(\S+)", execute_quietly("info symbol %d" % address))
    return match.group(1) if match and match.group(1) != "No" else None


class Procedure:
    """A procedure or method found in the symbol table."""

    __slots__ = ("symbol", "link_address", "table")

    def __init__(self, symbol, link_address, table=None):
        self.symbol = symbol
        self.link_address = link_address
        self.table = table

    @property
    def signature(self):
        symbol = self.symbol
        return symbol.split("_$__$$_", 1)[-1] if "_$__$$_" in symbol else symbol.rsplit("_$$_", 1)[-1]

    @property
    def parameters(self):
        """The names of their types, or None: the compiler replaces long lists by a hash."""
        names = [name for name in self.signature.partition("$$")[0].split("$")[1:] if name]
        return None if any(re.match(r"(crc|h)\w{8}", name) for name in names) else names

    @property
    def result(self):
        return self.signature.partition("$$")[2] or None

    @property
    def address(self):
        return self.link_address + (self.table.load_offset() if self.table is not None else 0)


class SymbolTable:
    VARIABLE_OR_TYPE = re.compile(r"(U|TC|VMT|RTTI)_\$(P\$)?([^$]+?)_\$\$_([A-Z_]\w*)$")

    def __init__(self):
        self.key = None
        self.clear()

    def clear(self):
        self.methods = {}  # {(CLASS, METHOD): [Procedure]}
        self.procedures = {}  # {NAME: [Procedure]}
        self.units = set()  # in lower case
        self.variable_units = {}  # {NAME: [unit]} of variables and typed constants
        self.type_units = {}  # {NAME: [unit]} of classes and types with RTTI
        self.unit_addresses = {}  # {unit: address of some code of the unit}
        self.programs = set()  # the "unit" of the program, without the prefix P$
        self.program_entry = None
        self.raise_exception = None
        self.offset = (None, 0)

    def update(self):
        """Reads the executable again when it is another one or it was compiled again."""
        program_space = gdb.current_progspace()
        path = program_space.filename if program_space else None
        if not path:
            return
        try:
            status = os.stat(path)
            key = (path, status.st_mtime, status.st_size)
        except OSError:
            key = (path,)
        if key == self.key:
            return
        self.key = key
        self.clear()
        for candidate in (path, path + ".dbg", os.path.splitext(path)[0] + ".dbg"):  # -Xg: external debug information
            try:
                if os.path.exists(candidate) and self.read(candidate):
                    break
            except (OSError, struct.error, IndexError, ValueError) as error:
                log("cannot read the symbols of %s: %r" % (candidate, error))

    def load_offset(self):
        """Difference between the addresses in the file and in memory of a position independent program,
        which changes when the program starts."""
        process = gdb.selected_inferior().pid
        if self.offset[0] != process:
            address = symbol_address("FPC_RAISEEXCEPTION") if self.raise_exception else 0
            self.offset = (process, address - self.raise_exception if address else 0)
        return self.offset[1]

    def read(self, path):
        with open(path, "rb") as file:
            magic = file.read(4)
            if magic == b"\x7fELF":
                symbols = elf_symbols(file)
            elif magic[:2] == b"MZ":
                symbols = coff_symbols(file)
            else:
                return False
            found = False
            for name, address, is_code in symbols:
                found = True
                if b"_$" in name or name in (b"PASCALMAIN", b"FPC_RAISEEXCEPTION"):
                    self.add(name, address, is_code)
        if self.program_entry:
            for unit in self.programs:  # a program without procedures
                self.unit_addresses.setdefault(unit, self.program_entry)
        return found

    def add(self, name, address, is_code):
        name = name.decode("latin-1")
        if name == "PASCALMAIN":
            self.program_entry = address
        elif name == "FPC_RAISEEXCEPTION":
            self.raise_exception = address
        elif name.startswith("$"):
            return
        elif name.startswith("INIT$_$"):
            self.add_unit(name[7:], address)
        elif is_code:
            self.add_procedure(name, address)
        else:
            match = self.VARIABLE_OR_TYPE.match(name)
            if match:
                prefix, program, unit, symbol = match.groups()
                table = self.variable_units if prefix in ("U", "TC") else self.type_units
                units = table.setdefault(symbol.upper(), [])
                if unit.lower() not in units:
                    units.append(unit.lower())
                if program and prefix == "U":
                    self.programs.add(unit.lower())

    def add_unit(self, unit, address):
        unit = unit.lower()
        if unit not in self.unit_addresses:
            self.units.add(unit)
            self.unit_addresses[unit] = address

    def add_procedure(self, symbol, address):
        name = symbol[2:] if symbol.startswith("P$") else symbol
        if "_$__$$_" in name:
            head, _, method = name.partition("_$__$$_")
            unit, _, class_name = head.partition("$_$")
            key = class_name.split("_$_")[-1].upper(), method.split("$", 1)[0]
            self.methods.setdefault(key, []).append(Procedure(symbol, address, self))
        else:
            unit, _, procedure = name.partition("_$$_")
            if not procedure or "$_$" in unit:  # nested procedures cannot be called
                return
            self.procedures.setdefault(procedure.split("$", 1)[0], []).append(Procedure(symbol, address, self))
        self.add_unit(unit, address)

    def unit_address(self, unit):
        address = self.unit_addresses.get(unit)
        return address + self.load_offset() if address else None

    def find_methods(self, class_name, name):
        self.update()
        return self.methods.get((class_name.upper(), name.upper()), [])

    def find_procedures(self, name, unit=None):
        self.update()
        procedures = self.procedures.get(name.upper(), [])
        if unit is None:
            return procedures
        prefixes = (unit.upper() + "_$$_", "P$" + unit.upper() + "_$$_")
        return [procedure for procedure in procedures if procedure.symbol.startswith(prefixes)]


def read_at(file, offset, size):
    file.seek(offset)
    return file.read(size)


def text_at(strings, offset):
    return strings[offset : strings.find(b"\0", offset)]


def elf_symbols(file):
    """(name, address, is code) of an ELF file."""
    header = read_at(file, 0, 64)
    wide = header[4] == 2
    if wide:
        section_format = "<IIQQQQIIQQ"
        (offset,), (size, count) = struct.unpack_from("<Q", header, 0x28), struct.unpack_from("<HH", header, 0x3A)
    else:
        section_format = "<IIIIIIIIII"
        (offset,), (size, count) = struct.unpack_from("<I", header, 0x20), struct.unpack_from("<HH", header, 0x2E)
    table = read_at(file, offset, size * count)
    sections = [struct.unpack_from(section_format, table, index * size) for index in range(count)]
    for section in sections:
        if section[1] != 2:  # SHT_SYMTAB
            continue
        symbols = read_at(file, section[4], section[5])
        strings = read_at(file, sections[section[6]][4], sections[section[6]][5])
        # Large programs have half a million symbols: take whole columns of the table, and skip the local labels
        # and the constants before anything else is done with them.
        symbols = memoryview(symbols)[: len(symbols) - len(symbols) % (24 if wide else 16)]
        names = symbols.cast("I")[:: 6 if wide else 4].tolist()
        kinds = symbols[4::24].tolist() if wide else symbols[12::16].tolist()
        addresses = symbols.cast("Q")[1::3].tolist() if wide else symbols.cast("I")[1::4].tolist()
        for name, kind, address in zip(names, kinds, addresses):
            kind &= 15
            if address and (kind == 2 or kind == 1 and strings[name] in b"ITUVR"):  # STT_FUNC, STT_OBJECT
                yield strings[name : strings.find(b"\0", name)], address, kind == 2


def coff_symbols(file):
    """(name, address, is code) of a Windows program: its linker keeps the COFF symbols."""
    (header,) = struct.unpack("<I", read_at(file, 0x3C, 4))
    _, _, section_count, _, table, count, optional_size, _ = struct.unpack("<IHHIIIHH", read_at(file, header, 24))
    optional = read_at(file, header + 24, optional_size)
    wide = optional[:2] == b"\x0b\x02"
    (image_base,) = struct.unpack_from("<Q" if wide else "<I", optional, 24 if wide else 28)
    data = read_at(file, header + 24 + optional_size, 40 * section_count)
    sections = [struct.unpack_from("<8sIIIIIIHHI", data, 40 * index) for index in range(section_count)]
    symbols = read_at(file, table, 18 * count)
    (size,) = struct.unpack("<I", read_at(file, table + 18 * count, 4) or b"\0\0\0\0")
    strings = read_at(file, table + 18 * count, size)
    index = 0
    while index < count:
        name, offset, section, _, _, auxiliary = struct.unpack_from("<8sIhHBB", symbols, 18 * index)
        index += 1 + auxiliary
        if not 0 < section <= section_count:
            continue
        if name[:4] == b"\0\0\0\0":
            name = text_at(strings, struct.unpack("<I", name[4:])[0])
        is_code = sections[section - 1][9] & 0x20 != 0  # IMAGE_SCN_CNT_CODE
        yield name.rstrip(b"\0"), image_base + sections[section - 1][2] + offset, is_code


SYMBOLS = SymbolTable()
