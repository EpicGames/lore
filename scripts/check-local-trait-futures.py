"""Finds impls of a crate's own traits that implement a method returning `impl Trait`.

    python3 scripts/check-local-trait-futures.py [<crate directory>]...

rustc 1.100 wf-checks such an impl method by asking for the crate's effective visibilities, which
borrow-checks every async fn and every function returning `impl Trait` of the crate on one thread
before the parallel borrow check starts. One such method anywhere in the crate is enough, so the
check fails on any. A method is such a method where the trait declares it `async fn`, or with
`impl` in its return type, and the trait is the crate's own. An impl of another crate's trait, and a
provided method that an impl doesn't override, is not. Code that only `test-util` builds compile is
not checked: a module, impl or impl method declared under `cfg(feature = "test-util")`, and every
module below such a module.

The check reads source tokens, not a build: every `cfg` branch counts, whatever the platform, and so
does code inside `macro_rules!`. Impls that a procedural macro of the workspace writes are found in
the macro's source. An impl whose trait a macro variable names, `$name` in `macro_rules!` or `#name`
in `quote!`, is reported where it implements such a method, since its trait cannot be told. An
impl whose trait path runs from `crate`, `$crate`, `self` or `super` through the crate's modules to
a trait one of them declares is checked against that trait alone, which a finding names by its
module path, where nothing but the modules' own items can bind a segment: no `use` of its name in
the module, no `include!` in it, no macro body or procedural macro naming it, and no module of the
crate declared with a `path` attribute. Any other path is read by its last name, against every
trait of the crate of that name, whatever `use` items bring into scope, as is a `self` or `super`
path in a `macro_rules!` body, which resolves where the macro is used. A path names another crate's
trait, and is not checked, where it starts with `::`, or with the name of a dependency that no
module, `use` item or macro of the crate also binds. So an impl of another crate's trait that a
`use` brings in under the name of one of the crate's own traits is read as that trait's, and
reported where it implements a method that trait declares so.
With no argument, it checks `lore-revision` and `lore`. It exits 1 and lists each method it finds,
0 where it finds none.
"""

import pathlib
import re
import sys
import tomllib
from dataclasses import dataclass

ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT_CRATES = ("lore-revision", "lore")
PROC_MACRO_CRATES = ("lore-macro", "lore-error-set-macro")

TOKEN = re.compile(
    r"""
    (?P<space>\s+)
  | (?P<line_comment>//[^\n]*)
  | (?P<block_comment>/\*)
  | (?P<raw_string>b?r(?P<hashes>\#*)")
  | (?P<string>b?"(?:\\.|[^"\\])*")
  | (?P<char>b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]{1,6}\}|.)|[^'\\\n])')
  | (?P<lifetime>'[A-Za-z_][A-Za-z0-9_]*)
  | (?P<ident>r\#[A-Za-z_][A-Za-z0-9_]*|\$?[A-Za-z_][A-Za-z0-9_]*)
  | (?P<number>[0-9][A-Za-z0-9_.]*)
  | (?P<punct>->|=>|::|.)
    """,
    re.VERBOSE | re.DOTALL,
)

ITEM_START = {None, ";", "}", "{", "]", "unsafe", "default", "=>"}

# The words a raw identifier keeps its `r#` for, so that it is never read as the keyword.
KEYWORDS = {
    "as",
    "async",
    "await",
    "break",
    "const",
    "continue",
    "crate",
    "dyn",
    "else",
    "enum",
    "extern",
    "false",
    "fn",
    "for",
    "gen",
    "if",
    "impl",
    "in",
    "let",
    "loop",
    "match",
    "mod",
    "move",
    "mut",
    "pub",
    "ref",
    "return",
    "self",
    "Self",
    "static",
    "struct",
    "super",
    "trait",
    "true",
    "type",
    "union",
    "unsafe",
    "use",
    "where",
    "while",
}


@dataclass(frozen=True)
class Token:
    text: str
    line: int


@dataclass(frozen=True)
class Finding:
    """An impl method of a crate's own trait that the trait declares returning `impl Trait`."""

    path: pathlib.Path
    line: int
    trait: str
    method: str


def tokens(source: str) -> list[Token]:
    """The tokens of Rust `source`, without comments and whitespace, with their line numbers. A
    raw identifier is read as its plain spelling, `r#Walk` as `Walk`, but for a keyword's."""
    found = []
    position = 0
    line = 1
    while position < len(source):
        match = TOKEN.match(source, position)
        kind = match.lastgroup
        end = match.end()
        if kind == "block_comment":
            depth = 1
            while depth and end < len(source):
                if source.startswith("/*", end):
                    depth += 1
                    end += 2
                elif source.startswith("*/", end):
                    depth -= 1
                    end += 2
                else:
                    end += 1
        elif kind == "raw_string":
            closing = '"' + match.group("hashes")
            end = source.find(closing, end)
            end = len(source) if end < 0 else end + len(closing)
        elif kind not in ("space", "line_comment"):
            text = source[position:end]
            if kind == "ident" and text.startswith("r#") and text[2:] not in KEYWORDS:
                text = text[2:]
            found.append(Token(text, line))
        line += source.count("\n", position, end)
        position = end
    return found


def matching(stream: list[Token], index: int) -> int:
    """The index of the bracket that closes the one at `index`."""
    pairs = {"(": ")", "[": "]", "{": "}"}
    opening = stream[index].text
    depth = 0
    for at in range(index, len(stream)):
        if stream[at].text == opening:
            depth += 1
        elif stream[at].text == pairs[opening]:
            depth -= 1
            if depth == 0:
                return at
    return len(stream) - 1


def skip_angles(stream: list[Token], index: int) -> int:
    """The index past the generic arguments that open at `index`, or `index` where none do. A
    group in brackets among them, such as a const argument `{ 1 << 2 }`, is passed whole."""
    if index >= len(stream) or stream[index].text != "<":
        return index
    depth = 0
    at = index
    while at < len(stream):
        text = stream[at].text
        if text in ("(", "[", "{"):
            at = matching(stream, at) + 1
            continue
        if text == "<":
            depth += 1
        elif text == ">":
            depth -= 1
            if depth == 0:
                return at + 1
        at += 1
    return len(stream)


def header_end(stream: list[Token], at: int) -> int:
    """The index of the `{` or `;` that ends the item header that runs on from `at`, past its
    generic arguments and its groups in brackets, such as a const argument `{ 1 + 1 }` or an array
    type `[u8; 4]`, or `len(stream)` where none does."""
    while at < len(stream) and stream[at].text not in ("{", ";"):
        text = stream[at].text
        if text == "<":
            at = skip_angles(stream, at)
        elif text in ("(", "["):
            at = matching(stream, at) + 1
        else:
            at += 1
    return at


FN_QUALIFIERS = {
    "pub",
    "crate",
    "(",
    ")",
    "const",
    "async",
    "unsafe",
    "extern",
    "default",
}


def qualifiers(stream: list[Token], at: int, floor: int) -> set[str]:
    """The qualifiers of the `fn` at `at`, such as `async` and `pub(crate)`, read back to
    `floor`."""
    found = set()
    back = at - 1
    while back > floor and (
        stream[back].text in FN_QUALIFIERS or stream[back].text.startswith('"')
    ):
        found.add(stream[back].text)
        back -= 1
    return found


def methods(stream: list[Token], body: int, end: int):
    """Each method of the item body between the braces at `body` and `end`: its `fn` token's
    index, its name, and whether it is `async` or returns `impl Trait`. The return type ends at a
    `{`, `;` or `where` outside its brackets and generic arguments, and a const argument in braces
    among those, such as `Tagged<{ 1 }, impl Debug>`, is passed whole. The methods inside a macro
    repetition of the body, `$( ... )` in `macro_rules!` or `#( ... )` in `quote!`, are read as
    the body's."""
    at = body + 1
    while at < end:
        text = stream[at].text
        if text == "(" and stream[at - 1].text in ("$", "#"):
            at += 1
            continue
        if text in "([{":
            at = matching(stream, at) + 1
            continue
        if text == "fn" and at + 1 < end:
            name = stream[at + 1].text
            is_async = "async" in qualifiers(stream, at, body)
            params = skip_angles(stream, at + 2)
            close = matching(stream, params) if stream[params].text == "(" else params
            returns_impl = False
            scan = close + 1
            if scan < end and stream[scan].text == "->":
                depth = 0
                while scan < end and (
                    depth > 0 or stream[scan].text not in ("{", ";", "where")
                ):
                    text = stream[scan].text
                    if text == "impl":
                        returns_impl = True
                    elif text == "{":
                        scan = matching(stream, scan)
                    elif text in ("(", "[", "<"):
                        depth += 1
                    elif text in (")", "]", ">"):
                        depth -= 1
                    scan += 1
            yield at, name, is_async or returns_impl
        at += 1


def traits_returning_impl(stream: list[Token]) -> list[tuple[int, str, set[str]]]:
    """The traits `stream` defines: where each is declared, its name, and the methods it declares
    returning `impl Trait`."""
    traits = []
    for at, token in enumerate(stream):
        if token.text != "trait" or at + 1 >= len(stream):
            continue
        if any(
            "async_trait" in attribute and attribute[0] != "cfg_attr"
            for attribute in attributes(stream, at)
        ):
            continue
        body = header_end(stream, at + 2)
        if body >= len(stream) or stream[body].text != "{":
            continue
        end = matching(stream, body)
        declared = {name for _, name, returns in methods(stream, body, end) if returns}
        traits.append((at, stream[at + 1].text, declared))
    return traits


def inline_modules(stream: list[Token]) -> list[tuple[int, int, str, bool]]:
    """Each inline module of `stream`, `mod name { ... }`: the indices of its braces, its name,
    and whether it is declared under `cfg(feature = "test-util")`."""
    found = []
    for at, token in enumerate(stream):
        if (
            token.text == "mod"
            and at + 2 < len(stream)
            and stream[at + 2].text == "{"
            and at_item_start_or_qualified(stream, at)
        ):
            found.append(
                (
                    at + 2,
                    matching(stream, at + 2),
                    stream[at + 1].text,
                    test_util_only(attributes(stream, at)),
                )
            )
    return found


def at_item_start_or_qualified(stream: list[Token], at: int) -> bool:
    """Whether the keyword at `at` begins an item, past its visibility."""
    back = at - 1
    if back >= 0 and stream[back].text == ")":
        while back >= 0 and stream[back].text != "(":
            back -= 1
        back -= 1
    if back >= 0 and stream[back].text == "pub":
        back -= 1
    previous = stream[back].text if back >= 0 else None
    return previous in ITEM_START


def scope_of(modules: list[tuple[int, int, str, bool]], at: int) -> int:
    """The index of the opening brace of the innermost inline module holding `at`, -1 for the
    file's own scope."""
    inner = -1
    for start, stop, _, _ in modules:
        if start < at < stop and start > inner:
            inner = start
    return inner


def module_of_file(crate: pathlib.Path, path: pathlib.Path) -> tuple[str, ...]:
    """The module path, below the crate's root, that the file at `path` in `crate`'s `src/`
    holds: none for `lib.rs` and `main.rs`, the directory's for a `mod.rs`."""
    parts = path.relative_to(crate / "src").with_suffix("").parts
    if parts in (("lib",), ("main",)):
        return ()
    if parts[-1] == "mod":
        return parts[:-1]
    return parts


def module_at(
    modules: list[tuple[int, int, str, bool]], at: int, file: tuple[str, ...]
) -> tuple[str, ...]:
    """The module path of the token at `at` of the file that holds module `file`: `file`, then the
    inline modules that hold `at`, outermost first."""
    holding = sorted(
        (start, name) for start, stop, name, _ in modules if start < at < stop
    )
    return file + tuple(name for _, name in holding)


def imports(stream: list[Token]) -> dict[str, list[list[str]]]:
    """The paths each name a `use` item brings into scope stands for, an alias included: every
    one, since `use` items under different `cfg`s may name one name. Each is listed by its name,
    for the whole file, and by `<scope>:<name>`, `<scope>` the index of the opening brace of the
    inline module the item stands in ([`scope_of`]), a `use` in a function's body counting for
    the module around the function. Nested groups are read, `self` in a group naming the group's
    module, and a path that starts with `::` has its first segment written `::name`. A glob brings
    in no name, and is listed as `<scope>:*`, by the module it names."""
    named: dict[str, list[list[str]]] = {}
    modules = inline_modules(stream)
    scope = -1

    def record(name: str, path: list[str]) -> None:
        if path[-1:] == ["self"]:
            path = path[:-1]
        named.setdefault(f"{scope}:{name}", []).append(path)
        named.setdefault(name, []).append(path)

    def tree(at: int, prefix: list[str]) -> int:
        path = list(prefix)
        aliased = False
        globbed = False
        rooted = False
        while at < len(stream):
            text = stream[at].text
            if text == "{":
                close = matching(stream, at)
                inner = at + 1
                while inner < close:
                    inner = tree(inner, path)
                    if inner < close and stream[inner].text == ",":
                        inner += 1
                return close + 1
            if text in (";", ",", "}"):
                if globbed:
                    named.setdefault(f"{scope}:*", []).append(path)
                elif len(path) > 1 and path[-1] == "self" and not aliased:
                    record(path[-2], path)
                elif path and not aliased:
                    record(path[-1], path)
                return at
            if text == "as":
                record(stream[at + 1].text, path)
                aliased = True
                at += 2
                continue
            if text == "*":
                globbed = True
            elif text == "::" and not path:
                rooted = True
            elif text != "::":
                path.append("::" + text if rooted and not path else text)
            at += 1
        return at

    for at, token in enumerate(stream):
        if token.text == "use" and (
            at == 0 or stream[at - 1].text in ITEM_START | {"pub", ")", "("}
        ):
            scope = scope_of(modules, at)
            tree(at + 1, [])
    return named


def at_item_start(stream: list[Token], at: int) -> bool:
    """Whether an item can start at `at`: after another item, an attribute, an interpolation
    `#name` in a procedural macro's `quote!`, a repetition such as `#(#attrs)*` or `$(#[$meta])*`,
    at the start of a repetition `$(...)` or `#(...)`, or at the start of a macro arm's body in
    parentheses."""
    previous = stream[at - 1].text if at else None
    before = stream[at - 2].text if at >= 2 else None
    return (
        previous in ITEM_START
        or before == "#"
        or (previous in ("*", "+") and before == ")")
        or (previous == "(" and before in ("$", "#", "=>"))
    )


def attributes(stream: list[Token], at: int) -> list[list[str]]:
    """The words of each attribute before the item whose keyword is at `at`, past its qualifiers,
    such as `pub(crate)`, `async` or `extern "C"`, in source order within an attribute."""
    found = []
    back = at - 1
    while back >= 0:
        text = stream[back].text
        if text == "]":
            depth = 0
            words = []
            while back >= 0:
                if stream[back].text == "]":
                    depth += 1
                elif stream[back].text == "[":
                    depth -= 1
                    if depth == 0:
                        break
                words.append(stream[back].text)
                back -= 1
            found.append([word for word in reversed(words) if word != "]"])
            back -= 1
            if back >= 0 and stream[back].text == "#":
                back -= 1
            continue
        if text == ")":
            while back >= 0 and stream[back].text != "(":
                back -= 1
            back -= 1
            continue
        if text in ("pub", "unsafe", "auto", "async", "const", "extern", "default") or (
            text.startswith('"')
        ):
            back -= 1
            continue
        break
    return found


def impls(stream: list[Token]):
    """Each trait impl of `stream`: the path that names its trait, its first segment written
    `::name` where the path starts with `::`, and the braces of its body."""
    for at, token in enumerate(stream):
        if token.text != "impl" or not at_item_start(stream, at):
            continue
        start = skip_angles(stream, at + 1)
        if start < len(stream) and stream[start].text == "!":
            start += 1
        rooted = start < len(stream) and stream[start].text == "::"
        path = []
        scan = start
        while scan < len(stream) and stream[scan].text not in ("for", "{", ";"):
            if stream[scan].text == "<":
                scan = skip_angles(stream, scan)
                continue
            if stream[scan].text in "([":
                scan = matching(stream, scan) + 1
                continue
            if stream[scan - 1].text == "#":
                path.append("#" + stream[scan].text)
            elif stream[scan].text not in ("::", "#"):
                path.append(stream[scan].text)
            scan += 1
        if scan >= len(stream) or stream[scan].text != "for" or not path:
            continue
        if rooted:
            path[0] = "::" + path[0]
        body = header_end(stream, scan)
        if body < len(stream) and stream[body].text == "{":
            yield path, body, matching(stream, body)


def external_crates(crate: pathlib.Path) -> set[str]:
    """The names a path in `crate` starts with to name another crate: its dependencies, by the key
    its manifest lists each under, which is the name Cargo gives a renamed one, and the standard
    library's crates."""
    manifest = tomllib.loads((crate / "Cargo.toml").read_text(encoding="utf-8"))
    names = {"std", "core", "alloc"}
    tables = [manifest]
    tables += [table for table in manifest.get("target", {}).values()]
    for table in tables:
        for section in ("dependencies", "dev-dependencies", "build-dependencies"):
            names.update(name.replace("-", "_") for name in table.get(section, {}))
    names.discard(crate.name.replace("-", "_"))
    return names


def test_util_only(attributes: list[list[str]]) -> bool:
    """Whether one of `attributes` is a `cfg` whose predicate is false with the `test-util`
    feature off, whatever else holds ([`cfg_without_test_util`]), such as
    `cfg(feature = "test-util")` or `cfg(all(feature = "test-util", unix))`, and not
    `cfg(any(feature = "test-util", unix))`."""
    return any(
        words[:2] == ["cfg", "("]
        and cfg_without_test_util(cfg_predicate(words, 2)[0]) is False
        for words in attributes
    )


def cfg_predicate(words: list[str], at: int) -> tuple[tuple, int]:
    """The `cfg` predicate whose first word is at `at` of `words`, and the index past it:
    `("feature", value)` for `feature = value`, `(name, [predicates])` for `all`, `any` and `not`,
    and `("other",)` for any other condition."""
    name = words[at] if at < len(words) else ""
    if name in ("all", "any", "not") and at + 1 < len(words) and words[at + 1] == "(":
        children = []
        at += 2
        while at < len(words) and words[at] != ")":
            child, at = cfg_predicate(words, at)
            children.append(child)
            if at < len(words) and words[at] == ",":
                at += 1
        return (name, children), at + 1
    if name == "feature" and at + 2 < len(words) and words[at + 1] == "=":
        return ("feature", words[at + 2]), at + 3
    depth = 0
    while at < len(words):
        word = words[at]
        if word == "(":
            depth += 1
        elif word == ")":
            if depth == 0:
                break
            depth -= 1
        elif word == "," and depth == 0:
            break
        at += 1
    return ("other",), at


def cfg_without_test_util(predicate: tuple) -> bool | None:
    """What `predicate` ([`cfg_predicate`]) is with the `test-util` feature off: `False` where it
    is false whatever else holds, `True` where it is true whatever else holds, and `None` where
    the other conditions decide."""
    kind = predicate[0]
    if kind == "feature":
        return False if predicate[1] == '"test-util"' else None
    if kind not in ("all", "any", "not"):
        return None
    values = [cfg_without_test_util(child) for child in predicate[1]]
    if kind == "all":
        return False if False in values else (True if None not in values else None)
    if kind == "any":
        return True if True in values else (False if None not in values else None)
    if kind == "not" and len(values) == 1:
        return None if values[0] is None else not values[0]
    return None


def gated_spans(stream: list[Token]) -> list[tuple[int, int]]:
    """The token ranges of the inline modules and impls of `stream` built only with `test-util`."""
    spans = []
    for at, token in enumerate(stream):
        if token.text not in ("mod", "impl") or not test_util_only(
            attributes(stream, at)
        ):
            continue
        body = header_end(stream, at + 1)
        if body < len(stream) and stream[body].text == "{":
            spans.append((at, matching(stream, body)))
    return spans


def test_util_files(
    crate: pathlib.Path, parsed: dict[pathlib.Path, list[Token]]
) -> set[pathlib.Path]:
    """The source files of `crate` that only builds with `test-util` compile: those that only
    modules declared under `cfg(feature = "test-util")` hold, followed from `src/lib.rs`. A file
    that a module declared without the gate also holds, as where a declaration under
    `cfg(not(feature = "test-util"))` stands beside it, is compiled either way."""
    reached = {False: set(), True: set()}
    pending = [(crate / "src" / "lib.rs", False)]
    while pending:
        path, under_gate = pending.pop()
        if path in reached[under_gate] or path not in parsed:
            continue
        reached[under_gate].add(path)
        stream = parsed[path]
        directory = (
            path.parent if path.name in ("lib.rs", "mod.rs") else path.with_suffix("")
        )
        modules = inline_modules(stream)
        for at, token in enumerate(stream):
            if (
                token.text != "mod"
                or at + 2 >= len(stream)
                or stream[at + 2].text != ";"
            ):
                continue
            words = attributes(stream, at)
            name = stream[at + 1].text
            enclosing = sorted(m for m in modules if m[0] < at < m[1])
            inline_gate = any(gated for _, _, _, gated in enclosing)
            within = directory.joinpath(*(module for _, _, module, _ in enclosing))
            explicit = [
                stream[word + 2].text.strip('"')
                for word in range(max(0, at - 12), at)
                if stream[word].text == "path" and stream[word + 1].text == "="
            ]
            candidates = (
                [path.parent / explicit[-1]]
                if explicit
                else [within / f"{name}.rs", within / name / "mod.rs"]
            )
            for candidate in candidates:
                pending.append(
                    (candidate, under_gate or inline_gate or test_util_only(words))
                )
    return reached[True] - reached[False]


def macro_rules_spans(stream: list[Token]) -> list[tuple[int, int]]:
    """The indices of the delimiters of each `macro_rules!` body of `stream`."""
    spans = []
    for at, token in enumerate(stream):
        if (
            token.text == "macro_rules"
            and at + 3 < len(stream)
            and stream[at + 1].text == "!"
            and stream[at + 3].text in "({["
        ):
            spans.append((at + 3, matching(stream, at + 3)))
    return spans


def names_bound_between(stream: list[Token], start: int, stop: int) -> set[str]:
    """Every name an item between the tokens at `start` and `stop` may bind: the name after each
    `trait`, `mod`, `struct`, `enum`, `type` and `as`, and each name in a `use` item."""
    bound = set()
    at = start + 1
    while at < stop:
        text = stream[at].text
        if text in ("trait", "mod", "struct", "enum", "type", "as") and at + 1 < stop:
            bound.add(stream[at + 1].text)
        elif text == "use":
            while at < stop and stream[at].text != ";":
                if stream[at].text not in ("crate", "self", "super", "use"):
                    bound.add(stream[at].text)
                at += 1
        at += 1
    return bound


class Index:
    """The traits a crate declares, by module path and name, and by name alone, and what can bind
    a name of a module other than the module's own items: its `use` items, a `macro_rules!` body
    or a procedural macro, and an `include!` in it."""

    def __init__(self, external: set[str]):
        self.external = external
        self.declared: dict[tuple[tuple[str, ...], str], set[str]] = {}
        self.by_name: dict[str, set[str]] = {}
        self.imported: set[tuple[tuple[str, ...], str]] = set()
        self.modules: set[tuple[str, ...]] = {()}
        self.macro_bound: set[str] = set()
        self.bound: set[str] = set()
        self.including: set[tuple[str, ...]] = set()
        self.has_path_modules = False

    def add_file(
        self,
        file: tuple[str, ...] | None,
        stream: list[Token],
        named: dict[str, list[list[str]]],
    ) -> None:
        """Records the traits, modules, `use` items and `include!`s of the file holding module
        `file`, whose imports [`imports`] gives as `named`, or of a procedural macro's source
        where `file` is none, every name of which a macro may bind."""
        macros = [(-1, len(stream))] if file is None else macro_rules_spans(stream)
        for start, stop in macros:
            self.macro_bound.update(names_bound_between(stream, start, stop))
        if file is None:
            return
        modules = inline_modules(stream)
        for depth in range(len(file) + 1):
            self.modules.add(file[:depth])
        for start, _, _, _ in modules:
            self.modules.add(module_at(modules, start + 1, file))
        self.bound.update(file)
        self.bound.update(name for _, _, name, _ in modules)
        self.bound.update(key for key in named if ":" not in key)
        for at, token in enumerate(stream):
            if (
                token.text == "include"
                and at + 1 < len(stream)
                and stream[at + 1].text == "!"
            ):
                self.including.add(module_at(modules, at, file))
            if (
                token.text == "mod"
                and at + 2 < len(stream)
                and stream[at + 2].text == ";"
                and any(word[:2] == ["path", "="] for word in attributes(stream, at))
            ):
                self.has_path_modules = True
        for at, name, declared in traits_returning_impl(stream):
            self.by_name.setdefault(name, set()).update(declared)
            if not any(start < at < stop for start, stop in macros):
                key = (module_at(modules, at, file), name)
                self.declared.setdefault(key, set()).update(declared)
        for key in named:
            scope, colon, name = key.partition(":")
            if colon:
                module = (
                    file if scope == "-1" else module_at(modules, int(scope) + 1, file)
                )
                self.imported.add((module, name))

    def resolve(
        self, module: tuple[str, ...], path: list[str]
    ) -> tuple[tuple[str, ...], str] | None:
        """The trait `path`, written in `module`, names where it names it through `crate`,
        `$crate`, `self` or `super` and the crate's modules alone, and nothing but the modules'
        own items can bind any of its segments: none where a `use`, a glob `use`, a macro or an
        `include!` can bind one, or where the crate declares a module with a `path` attribute."""
        if self.has_path_modules or path[0] not in ("crate", "$crate", "self", "super"):
            return None
        current, rest = (
            ((), path[1:]) if path[0] in ("crate", "$crate") else (module, path)
        )
        while rest and rest[0] in ("self", "super"):
            if rest[0] == "super":
                if not current:
                    return None
                current = current[:-1]
            rest = rest[1:]
        if not rest:
            return None
        for at, segment in enumerate(rest):
            if (
                current in self.including
                or (current, segment) in self.imported
                or (current, "*") in self.imported
                or segment in self.macro_bound
            ):
                return None
            if at == len(rest) - 1:
                return (
                    (current, segment) if (current, segment) in self.declared else None
                )
            if current + (segment,) not in self.modules:
                return None
            current += (segment,)
        return None

    def names_another_crate(self, path: list[str]) -> bool:
        """Whether `path` names an item of another crate: it starts with `::`, or with a
        dependency's name that no module, `use` item or macro of the crate also binds."""
        first = path[0]
        return first.startswith("::") or (
            len(path) > 1
            and first in self.external
            and first not in self.bound
            and first not in self.macro_bound
        )

    def read_by_name(self, path: list[str]) -> dict[str, set[str]]:
        """The crate's traits the trait `path` may name by its last name alone, with their
        methods returning `impl Trait`, whatever `use` items bring into scope: none for a path into
        another crate ([`Index::names_another_crate`])."""
        if self.names_another_crate(path):
            return {}
        return {path[-1]: self.by_name.get(path[-1], set())}


def find(crate: pathlib.Path, proc_macros: list[pathlib.Path]) -> list[Finding]:
    """The impl methods of `crate`'s own traits that the trait declares returning `impl Trait`,
    in the crate's sources and in the sources of `proc_macros`."""
    index = Index(external_crates(crate))
    parsed = {}
    files: dict[pathlib.Path, tuple[str, ...] | None] = {}
    for path in sorted((crate / "src").rglob("*.rs")):
        parsed[path] = tokens(path.read_text(encoding="utf-8"))
        files[path] = module_of_file(crate, path)
    for directory in proc_macros:
        for path in sorted((directory / "src").rglob("*.rs")):
            parsed[path] = tokens(path.read_text(encoding="utf-8"))
            files[path] = None

    named_in = {path: imports(stream) for path, stream in parsed.items()}
    for path, file in files.items():
        index.add_file(file, parsed[path], named_in[path])
    aliases_of_local_traits(index, named_in)

    skipped = test_util_files(crate, parsed)
    findings = []
    for path, stream in parsed.items():
        if path in skipped:
            continue
        modules = inline_modules(stream)
        spans = gated_spans(stream)
        macros = macro_rules_spans(stream)
        for trait_path, body, end in impls(stream):
            if any(start <= body <= stop for start, stop in spans):
                continue
            name = trait_path[-1]
            if name.startswith(("$", "#")):
                for at, method, returns in methods(stream, body, end):
                    if returns and not test_util_only(attributes(stream, at)):
                        findings.append(Finding(path, stream[at].line, name, method))
                continue
            candidates = traits_an_impl_may_name(
                index, files[path], modules, macros, trait_path, body
            )
            for at, method, _ in methods(stream, body, end):
                if test_util_only(attributes(stream, at)):
                    continue
                for label, declared in candidates.items():
                    if method in declared:
                        findings.append(Finding(path, stream[at].line, label, method))
                        break
    return findings


def traits_an_impl_may_name(
    index: Index,
    file: tuple[str, ...] | None,
    modules: list[tuple[int, int, str, bool]],
    macros: list[tuple[int, int]],
    trait_path: list[str],
    body: int,
) -> dict[str, set[str]]:
    """The crate's own traits that the impl whose trait `trait_path` names, and whose body opens
    at `body` in a file holding module `file`, may implement, with their methods returning
    `impl Trait`: the one trait [`Index::resolve`] finds, by its module path, and otherwise each
    trait of the path's last name ([`Index::read_by_name`]). An impl in a procedural macro's
    source (`file` none), or in a `macro_rules!` body with a path not rooted at `$crate`, is read
    by name."""
    in_macro = any(start < body < stop for start, stop in macros)
    reached = None
    if trait_path[0] == "$crate" or (file is not None and not in_macro):
        module = module_at(modules, body, file) if file is not None else ()
        reached = index.resolve(module, trait_path)
    if reached is not None:
        return {"::".join((*reached[0], reached[1])): index.declared[reached]}
    return index.read_by_name(trait_path)


def aliases_of_local_traits(
    index: Index, named_in: dict[pathlib.Path, dict[str, list[list[str]]]]
) -> None:
    """Adds to the traits of `index` by name each name a `use` item in the crate gives one of its
    own traits, such as a re-export `pub use crate::Walk as Stepping;`, with the trait's methods,
    following chains of such names. A `use` of a path into another crate
    ([`Index::names_another_crate`]) gives none."""
    traits = index.by_name
    grown = True
    while grown:
        grown = False
        for named in named_in.values():
            for alias, paths in named.items():
                if ":" in alias:
                    continue
                for path in paths:
                    if index.names_another_crate(path):
                        continue
                    declared = traits.get(path[-1])
                    if declared and not declared <= traits.get(alias, set()):
                        traits.setdefault(alias, set()).update(declared)
                        grown = True


def check(crate: pathlib.Path) -> list[Finding]:
    """[`find`] for `crate`, with the procedural macro crates of the workspace that holds it."""
    workspace = crate.parent
    proc_macros = [
        workspace / name for name in PROC_MACRO_CRATES if (workspace / name).is_dir()
    ]
    return find(crate, proc_macros)


def main(arguments: list[str]) -> int:
    crates = [(ROOT / name).resolve() for name in (arguments or DEFAULT_CRATES)]
    findings = [finding for crate in crates for finding in check(crate)]
    for finding in findings:
        print(f"{finding.path}:{finding.line}: {finding.trait}::{finding.method}")
    if findings:
        print(
            "An impl of a trait the crate defines implements a method returning `impl Trait`; "
            "see docs/developing/code-standards/async-futures.md, section 1.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
