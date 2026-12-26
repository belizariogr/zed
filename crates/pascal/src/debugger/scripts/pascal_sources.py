"""What the debug information of Free Pascal does not have, read from the source files.

The compiler writes nothing about property getters, the clauses `uses`, the
variable of `on E: Exception do` or the size of a string[N]. The source is
searched with regular expressions: a wrong guess only means that an expression
is not found.
"""

import collections
import os
import re

MAX_FILE_SIZE = 8 << 20
MAX_CLASS_SIZE = 200000
MAX_INCLUDE_FILES = 40

Property = collections.namedtuple("Property", "name parameters type index read write is_default")
SourceClass = collections.namedtuple("SourceClass", "name properties")

COMMENT_OR_STRING = re.compile(r"\{[^}]*\}|\(\*.*?\*\)|//[^\n]*|'(?:[^'\n]|'')*'", re.S)
INCLUDE = re.compile(r"\{\$(?:I|INCLUDE)\s+'?([^}'\s]+)'?\s*\}", re.I)
USES = re.compile(r"\b(?:uses|contains)\b([^;]*);", re.I)
CLASS_START = re.compile(
    r"\b([A-Za-z_]\w*)\s*(?:<[^>=;]*>)?\s*=\s*(?:packed\s+)?(?:class|record|object|interface)\b(?!\s*;|\s+of\b)", re.I
)
ON_CLAUSE = re.compile(r"\bon\s+(\w+)\s*:\s*([\w.]+)\s+do\b", re.I)
HANDLER_LIMIT = re.compile(r"\s*(?:except|try|procedure|function)\b", re.I)
PROPERTY = re.compile(
    r"\bproperty\s+(?P<name>[A-Za-z_]\w*)\s*(?P<parameters>\[[^\]]*\])?\s*"
    r"(?::(?P<type>(?:(?!\b(?:index|read|write|stored|default|nodefault|implements)\b)[\w.<>,\s])+))?"
    r"(?:index\s+(?P<index>[-\w$.]+)\s*)?"
    r"(?:read\s+(?P<read>[\w.]+))?\s*(?:write\s+(?P<write>[\w.]+)[^;]*)?[^;]*;(?P<default>\s*default\s*;)?",
    re.I,
)


class SourceFile:
    def __init__(self, path, text):
        self.lines = text.splitlines()
        self.directory = os.path.dirname(path)
        self.includes = [name.replace("\\", "/") for name in INCLUDE.findall(text)][:MAX_INCLUDE_FILES]
        code = COMMENT_OR_STRING.sub(lambda match: "''" if match.group().startswith("'") else " ", text)
        self.names = {}  # {name in lower case: name as written the first time}
        for match in re.finditer(r"[A-Za-z_]\w*", code):
            self.names.setdefault(match.group().lower(), match.group())
        self.uses = []
        for match in USES.finditer(code):
            units = (re.split(r"\s+in\s+", unit.strip(), flags=re.I)[0].strip() for unit in match.group(1).split(","))
            self.uses += [unit.lower() for unit in units if unit]
        self.classes = self.parse_classes(code)

    def parse_classes(self, code):
        classes = {}
        starts = list(CLASS_START.finditer(code))
        for index, start in enumerate(starts):
            end = start.end() + MAX_CLASS_SIZE
            implementation = code.find("implementation", start.end())
            if implementation > 0:
                end = min(end, implementation)
            if index + 1 < len(starts):
                end = min(end, starts[index + 1].start())
            properties = {}
            for match in PROPERTY.finditer(code, start.end(), end):
                name, parameters, type_, index_, read, write, default = match.groups()
                type_ = (type_ or "").strip() or None
                properties[name.lower()] = Property(name, parameters, type_, index_, read, write, bool(default))
            classes[start.group(1).lower()] = SourceClass(start.group(1), properties)
        return classes


class SourceIndex:
    def __init__(self):
        self.files = {}

    def load(self, path):
        """The SourceFile, or None when it cannot be read."""
        try:
            status = os.stat(path)
            key = (status.st_mtime, status.st_size)
            cached = self.files.get(path)
            if cached and cached[0] == key:
                return cached[1]
            with open(path, "rb") as file:
                text = file.read(MAX_FILE_SIZE).decode("utf-8", "replace")
        except OSError:
            return None
        source = SourceFile(path, text)
        self.files[path] = (key, source)
        return source

    def lines(self, path):
        source = self.load(path)
        return source.lines if source else []

    def line(self, path, number):
        lines = self.lines(path)
        return lines[number - 1] if 0 < number <= len(lines) else ""

    def exception_clauses(self, path, line, first_line):
        """(variable, class name) of the clauses `on E: EFoo do` around a line, from the nearest one up to the
        start of the handler. The debug information does not have these variables."""
        for number in range(line, max(first_line, line - 300), -1):
            text = self.line(path, number)
            clause = ON_CLAUSE.search(text)
            if clause:
                yield clause.group(1), clause.group(2).split(".")[-1]
            if HANDLER_LIMIT.match(text):
                return

    def find_class(self, path, name):
        source = self.load(path)
        if source is None:
            return None
        name = name.lower()
        if name in source.classes:
            return source.classes[name]
        for include in source.includes:
            included = self.load(os.path.join(source.directory, include))
            if included and name in included.classes:
                return included.classes[name]
        return None


SOURCES = SourceIndex()
