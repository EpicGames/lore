#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Writes the roots of a crate's unit test binaries, and their `[[test]]` entries in the crate's
`Cargo.toml`, from the crate's table, and checks that every file of `tests/unit/` that holds a test
is declared once, in one root.

    generate.py <crate dir>            write the roots and the entries, then check
    generate.py <crate dir> --check    write nothing: check that the roots and the entries are
                                       what the table writes, and that each test runs in one binary

The table is `<crate name>.json` beside this script, or the file `--table` names, such as a table of
another binary count that `sweep.py` measures. Its fields:

- `binaries`: each binary's `name`, its `root` file in `tests/unit/` (`main.rs` for `unit`, which
  cargo finds by itself), the `modules` whose tests it runs (a module path such as `fs/fuse`, every
  module below it included), `linux_only` for a binary whose root holds
  `#![cfg(target_os = "linux")]`, and `by_hand` for a binary that `cargo test` and `cargo unit`
  build and run only when `--test` names it, whose `[[test]]` entry sets `test = false`.
- `helpers`: modules that hold no test of their own and that tests of several binaries use. Every
  binary that doesn't hold one declares it.
- `helper_deps`: helper modules that a module uses, by the module's path. Every binary that
  declares the module, or a module above or below it, declares them too.
- `attrs`: the attributes and doc lines of a module's declaration, by its path.
- `own_allow`: helper modules whose file allows its own unused code with an inner attribute. Every
  other module declared as a helper gets `#[allow(dead_code, unused_imports)]`.
- `fixture_reexport`: the visibility of the re-export of a `fixture` module's items, by the prefix
  of its path; `pub(crate)` elsewhere.
- `tail`: the lines that end every root.

A module whose tests are in one binary and whose children are held by other binaries declares only
the children no other binary holds, by hand, in its own file. A module held in parts by several
binaries, with no file of its own, is declared inline in each root that holds a part of it.

The check walks each root's module declarations (`mod x;`, inline `mod x { ... }`, `#[path]`) as
rustc resolves them, whatever their `cfg`: a file that holds a `#[test]` or `#[tokio::test]` must be
declared once, in one root. A file declared twice, in two roots or in one, runs its tests twice; a
file declared in none runs none. The check also refuses a target of `Cargo.toml`, outside the
entries this script writes, whose file is in `tests/unit/`: it would run a root's tests a second
time.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import textwrap
from pathlib import Path

HERE = Path(__file__).resolve().parent
BEGIN = "# BEGIN unit test binaries: written by scripts/unit-test-roots/generate.py"
# The words every root this script writes carries in its documentation.
WRITTEN_BY = "Written by `scripts/unit-test-roots/generate.py`"
END = "# END unit test binaries"
ENTRIES = re.compile(r"\n*" + re.escape(BEGIN) + r".*?" + re.escape(END) + r"\n", re.S)
TARGET_TABLE = re.compile(r"\[\[(?:bin|test|bench|example)\]\]|\[lib\]")
TARGET_PATH = re.compile(r"""path\s*=\s*(?:"([^"]*)"|'([^']*)')""")
ALLOW = "#[allow(dead_code, unused_imports)]"
TEST_ATTR = re.compile(r"#\[\s*(?:tokio::)?test\b")
MOD_DECL = re.compile(r"((?:#\[[^\]]*\]\s*)*)(?:pub(?:\([^)]*\))?\s+)?mod\s+(r#)?(\w+)\s*([;{])")
PATH_ATTR = re.compile(r'#\[\s*path\s*=\s*"([^"]+)"\s*\]')


class Refused(Exception):
    """The table, or the roots on disk, would not run every test exactly once."""


def tree_of(paths: list[str], kind: str, tree: dict | None = None) -> dict:
    """Adds each module path to `tree`, a nested dict by path component, with its leaf marked
    `kind` under the key `__leaf__`."""
    tree = {} if tree is None else tree
    for path in paths:
        node = tree
        for part in path.split("/"):
            node = node.setdefault(part, {})
        node["__leaf__"] = kind
    return tree


def only_helpers(node: dict) -> bool:
    if node.get("__leaf__") == "full":
        return False
    return all(only_helpers(child) for name, child in node.items() if name != "__leaf__")


def covered(path: str, modules: list[str]) -> bool:
    return any(path == module or path.startswith(module + "/") for module in modules)


class Table:
    def __init__(self, crate: Path, table: dict) -> None:
        self.crate = crate
        self.unit = crate / "tests" / "unit"
        self.binaries: list[dict] = table["binaries"]
        self.helpers: list[str] = table.get("helpers", [])
        self.helper_deps: dict[str, list[str]] = table.get("helper_deps", {})
        self.attrs: dict[str, list[str]] = table.get("attrs", {})
        self.own_allow = set(table.get("own_allow", []))
        self.fixture_reexport: dict[str, str] = table.get("fixture_reexport", {})
        self.tail: list[str] = table.get("tail", [""])

    def reexport_of(self, path: str) -> str:
        for prefix, visibility in self.fixture_reexport.items():
            if path.startswith(prefix):
                return visibility
        return "pub(crate)"

    def closure(self, paths: list[str]) -> list[str]:
        """`paths` with the helper modules they use, and those the helpers use."""
        out: list[str] = []
        todo = list(paths)
        while todo:
            path = todo.pop(0)
            if path in out:
                continue
            out.append(path)
            for user, deps in self.helper_deps.items():
                if path == user or path.startswith(user + "/") or user.startswith(path + "/"):
                    todo += deps
        return out

    def emit(self, tree: dict, prefix: str, depth: int, out: list[str], in_helper: bool) -> None:
        indent = "    " * depth
        for name in sorted(key for key in tree if key != "__leaf__"):
            node = tree[name]
            path = f"{prefix}{name}"
            attrs = self.attrs.get(path, [])
            docs = [attr for attr in attrs if attr.startswith("//")]
            rest = [attr for attr in attrs if not attr.startswith("//")]
            helper_here = not in_helper and only_helpers(node)
            if helper_here and path not in self.own_allow:
                rest = [ALLOW] + rest
            lines = [indent + attr for attr in docs + rest]
            visibility = "" if depth == 0 else "pub(crate) "
            children = [key for key in node if key != "__leaf__"]
            if node.get("__leaf__") and not children:
                if name == "fixture" and depth > 0:
                    out += lines + [f"{indent}mod fixture;", f"{indent}{self.reexport_of(path)} use fixture::*;"]
                else:
                    out += lines + [f"{indent}{visibility}mod {name};"]
                continue
            if node.get("__leaf__") == "full":
                raise Refused(f"{path} is held whole and in parts by one binary: its file would be replaced")
            out += lines + [f"{indent}{visibility}mod {name} {{"]
            self.emit(node, path + "/", depth + 1, out, in_helper or helper_here)
            out.append(f"{indent}}}")

    def root_text(self, binary: dict) -> str:
        modules: list[str] = binary["modules"]
        helpers = [
            helper
            for helper in self.closure(modules + self.helpers)
            if not covered(helper, modules)
        ]
        if len(self.binaries) > 1:
            what = (
                f"Unit tests of the crate that can share a process: `{binary['name']}`, one of the "
                f"{len(self.binaries)} binaries the crate's `tests/unit/` is split into, so that they "
                "compile in parallel and an edit of a test rebuilds one of them. Each module's tests "
                "are in exactly one binary, and a binary also declares the modules without tests of "
                "their own that its tests use."
            )
        else:
            what = "The crate's tests that can share a process, as one integration-test binary."
        paragraphs = [
            what,
            "They link the library as an ordinary dependency instead of compiling it a second time "
            "in test mode. A test that needs a process of its own goes in the `tests/standalone/` "
            "binary instead.",
        ]
        if binary.get("by_hand"):
            paragraphs.append(
                f"`cargo test` and `cargo unit` build and run this binary only when "
                f"`--test {binary['name']}` names it."
            )
        paragraphs.append(f"{WRITTEN_BY} from `scripts/unit-test-roots/{self.crate.name}.json`.")
        lines = ["// SPDX-FileCopyrightText: 2026 Epic Games, Inc.", "// SPDX-License-Identifier: MIT"]
        for number, paragraph in enumerate(paragraphs):
            if number > 0:
                lines.append("//!")
            lines += ["//! " + line for line in textwrap.wrap(paragraph, width=96, break_on_hyphens=False)]
        lines.append("")
        if binary.get("linux_only"):
            lines += ['#![cfg(target_os = "linux")]', ""]
        tree = tree_of(modules, "full")
        tree_of(helpers, "helper", tree)
        self.emit(tree, "", 0, lines, False)
        lines += self.tail
        return "\n".join(lines)

    def manifest_text(self, manifest: str) -> str:
        entries = [
            BEGIN,
            "# The unit tests in `tests/unit/`, split into binaries that compile in parallel. Cargo finds",
            "# `unit` (`tests/unit/main.rs`) by itself; these are the others. Each module's tests are in",
            f"# exactly one of them, as `scripts/unit-test-roots/{self.crate.name}.json` says.",
        ]
        for binary in self.binaries:
            if binary["root"] == "main.rs":
                continue
            entries += ["[[test]]", f'name = "{binary["name"]}"', f'path = "tests/unit/{binary["root"]}"']
            if binary.get("by_hand"):
                entries.append("test = false")
            entries.append("")
        entries.append(END)
        block = "\n".join(entries)
        manifest = without_entries(manifest)
        if len(self.binaries) == 1:
            return manifest
        if "\n[lints]\n" not in manifest:
            raise Refused(f"{self.crate}/Cargo.toml has no [lints] table to put the [[test]] entries before")
        return manifest.replace("\n[lints]\n", "\n" + block + "\n\n[lints]\n", 1)

    def check_names(self) -> None:
        """Refuses a table whose binaries share a name or a root, which cargo would build twice and
        whose tests it would run twice, or share a module."""
        names: set[str] = set()
        roots: dict[str, str] = {}
        for binary in self.binaries:
            if binary["name"] in names:
                raise Refused(f"two binaries are named {binary['name']}")
            names.add(binary["name"])
            root = os.path.normpath(binary["root"])
            if root in roots:
                raise Refused(f"{roots[root]} and {binary['name']} both have the root {binary['root']}")
            roots[root] = binary["name"]
            if binary.get("by_hand") and root == "main.rs":
                raise Refused(f"{binary['name']} has the root main.rs, which cargo finds by itself: it can't run by hand")
        seen: dict[str, str] = {}
        for binary in self.binaries:
            for module in binary["modules"]:
                if module in seen:
                    raise Refused(f"{module} is in both {seen[module]} and {binary['name']}")
                seen[module] = binary["name"]
        if sum(binary["root"] == "main.rs" for binary in self.binaries) != 1:
            raise Refused("exactly one binary has the root main.rs")


def without_entries(manifest: str) -> str:
    """The manifest text `manifest` without the `[[test]]` entries this script writes."""
    return ENTRIES.sub("\n", manifest)


def check_other_targets(manifest: str) -> None:
    """Refuses a target of the manifest text `manifest`, outside the entries this script writes,
    whose `path` is in `tests/unit/`: cargo would run the tests of a root there in that target as
    well. Reads each target table's `path = "..."` line."""
    table = None
    for line in without_entries(manifest).splitlines():
        line = line.strip()
        if line.startswith("["):
            match = TARGET_TABLE.match(line)
            table = match.group(0) if match else None
        elif table is not None and (match := TARGET_PATH.match(line)):
            value = match.group(1) if match.group(1) is not None else match.group(2)
            path = Path(os.path.normpath(value))
            if path.parts[:2] == ("tests", "unit"):
                raise Refused(
                    f"a {table} target of Cargo.toml outside the entries this script writes runs "
                    f"{path.as_posix()}, so its tests would run twice"
                )


def strip(text: str) -> str:
    """The source with comments, strings and character literals blanked, so that braces and `mod`
    inside them don't count, with every position kept. The string of a `#[path = "..."]` stays."""
    out = list(text)
    i, n = 0, len(text)

    def blank(start: int, end: int) -> None:
        for k in range(start, end):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        c = text[i]
        if text.startswith("//", i):
            j = text.find("\n", i)
            j = n if j < 0 else j
            blank(i, j)
            i = j
        elif text.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if text.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif text.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif c == "r" and re.match(r'r#*"', text[i : i + 10]) and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            match = re.match(r'r(#*)"', text[i:])
            assert match is not None
            end = text.find('"' + match.group(1), i + len(match.group(0)))
            end = n if end < 0 else end + 1 + len(match.group(1))
            blank(i, end)
            i = end
        elif c == '"':
            line_start = text.rfind("\n", 0, i) + 1
            keep = re.search(r"#\[\s*path\s*=\s*$", text[line_start:i]) is not None
            j = i + 1
            while j < n and text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            if not keep:
                blank(i, j + 1)
            i = j + 1
        elif c == "'":
            match = re.match(r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]+\}|.)|[^'\\\n])'", text[i:])
            if match:
                blank(i, i + len(match.group(0)))
                i += len(match.group(0))
            else:
                i += 1
        else:
            i += 1
    return "".join(out)


def matching_brace(text: str, open_at: int) -> int:
    depth = 0
    for k in range(open_at, len(text)):
        if text[k] == "{":
            depth += 1
        elif text[k] == "}":
            depth -= 1
            if depth == 0:
                return k
    raise Refused("unbalanced braces")


def walk(path: str, owns_directory: bool, reached: list[str], roots: dict[str, str]) -> None:
    """Appends to `reached` every file reachable from the module file `path`, once for each
    declaration that reaches it. `owns_directory` holds for `mod.rs`, `main.rs` and a root, whose
    children are beside them; a file `x.rs` has its children in `x/`. `roots` holds the text of roots not written yet, by path."""
    path = os.path.normpath(path)
    reached.append(path)
    text = roots[path] if path in roots else Path(path).read_text(encoding="utf-8")
    text = strip(text)
    base = os.path.dirname(path)
    own_dir = base if owns_directory else os.path.join(base, os.path.splitext(os.path.basename(path))[0])
    scan(text, 0, len(text), base, own_dir, reached, roots)


def scan(text: str, start: int, end: int, base: str, own_dir: str, reached: list[str], roots: dict[str, str]) -> None:
    """Follows the module declarations in `text[start:end]`: `own_dir` is where a child without
    `#[path]` is, `base` the directory a `#[path]` is relative to."""
    pos = start
    while True:
        match = MOD_DECL.search(text, pos, end)
        if not match:
            return
        attrs, name, kind = match.group(1), match.group(3), match.group(4)
        path_attr = PATH_ATTR.search(attrs)
        if kind == ";":
            if path_attr:
                child = os.path.join(base, path_attr.group(1))
                walk(child, os.path.basename(child) == "mod.rs", reached, roots)
            else:
                flat = os.path.join(own_dir, name + ".rs")
                nested = os.path.join(own_dir, name, "mod.rs")
                if os.path.exists(flat):
                    walk(flat, False, reached, roots)
                elif os.path.exists(nested):
                    walk(nested, True, reached, roots)
                else:
                    raise Refused(f"module {name} declared in {own_dir} has no file")
            pos = match.end()
        else:
            close = matching_brace(text, match.end() - 1)
            inner_dir = os.path.join(base, path_attr.group(1)) if path_attr else os.path.join(own_dir, name)
            scan(text, match.end(), close, inner_dir, inner_dir, reached, roots)
            pos = close + 1


def holds_tests(path: str, roots: dict[str, str]) -> bool:
    text = roots[path] if path in roots else Path(path).read_text(encoding="utf-8")
    return TEST_ATTR.search(strip(text)) is not None


def check_roots(table: Table, roots: dict[str, str]) -> int:
    """Checks that each file of `tests/unit/`, or reached from a root through `#[path]`, that holds
    a test is declared once in all of `roots`, the text of each root by path: in exactly one root,
    and once there. Returns the number of such files."""
    by_file: dict[str, list[str]] = {}
    for root in roots:
        reached: list[str] = []
        walk(root, True, reached, roots)
        for path in reached:
            by_file.setdefault(path, []).append(os.path.basename(root))
    tested = {path for path in by_file if holds_tests(path, roots)}
    for directory, _, files in os.walk(table.unit):
        for file in files:
            path = os.path.normpath(os.path.join(directory, file))
            if file.endswith(".rs") and holds_tests(path, roots):
                tested.add(path)
    errors = []
    for path in sorted(tested):
        declared_by = by_file.get(path, [])
        if len(declared_by) != 1:
            errors.append(f"{os.path.relpath(path, table.crate)} holds tests and is declared {len(declared_by)} times, in roots {sorted(declared_by)}")
    if errors:
        raise Refused("\n  ".join(errors))
    return len(tested)


def stale_roots(unit: Path, roots: dict[str, str]) -> list[Path]:
    """The roots this script wrote in `unit` before that are not among `roots` now: each
    `main_*.rs` that says it was written here, so that a module of that name a person wrote stays."""
    return sorted(
        path
        for path in unit.glob("main_*.rs")
        if os.path.normpath(path) not in roots and WRITTEN_BY in path.read_text(encoding="utf-8")
    )


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("crate", type=Path, help="the crate's directory, such as lore-revision")
    parser.add_argument("--check", action="store_true", help="write nothing; fail where the roots or the entries differ from the table's")
    parser.add_argument("--table", type=Path, help="the table to write the roots from, in place of <crate name>.json beside this script")
    args = parser.parse_args()
    crate = args.crate.resolve()
    table_path = args.table or HERE / f"{crate.name}.json"
    table = Table(crate, json.loads(table_path.read_text(encoding="utf-8")))
    manifest_path = crate / "Cargo.toml"
    try:
        table.check_names()
        roots = {os.path.normpath(table.unit / binary["root"]): table.root_text(binary) for binary in table.binaries}
        manifest = table.manifest_text(manifest_path.read_text(encoding="utf-8"))
        check_other_targets(manifest)
        count = check_roots(table, roots)
    except Refused as refused:
        print(f"refused:\n  {refused}", file=sys.stderr)
        return 1
    stale = stale_roots(table.unit, roots)
    if args.check:
        differ = [
            os.path.relpath(path, crate)
            for path, text in roots.items()
            if not os.path.exists(path) or Path(path).read_text(encoding="utf-8") != text
        ]
        differ += [os.path.relpath(path, crate) for path in stale]
        if manifest_path.read_text(encoding="utf-8") != manifest:
            differ.append("Cargo.toml")
        if differ:
            print(
                f"differ from {table_path.name}: {', '.join(differ)}; "
                f"run scripts/unit-test-roots/generate.py {crate.name}",
                file=sys.stderr,
            )
            return 1
    else:
        for path, text in roots.items():
            Path(path).write_text(text, encoding="utf-8", newline="\n")
        for path in stale:
            path.unlink()
        manifest_path.write_text(manifest, encoding="utf-8", newline="\n")
    print(f"{crate.name}: {count} files with tests, each declared once, in one of {len(roots)} roots")
    return 0


if __name__ == "__main__":
    sys.exit(main())
