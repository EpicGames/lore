"""Future sizes of the lore crates, from a `dev` build with `-Zprint-type-sizes`.

    python3 scripts/type-sizes.py build <label> [-p <package>]...
    python3 scripts/type-sizes.py rebuild <label> [-p <package>]...
    python3 scripts/type-sizes.py compare <base-label> <new-label>
    python3 scripts/type-sizes.py show <label> <regex> [--limit 8]

`build` builds this working tree's workspace on `dev`, non-incrementally, into
`target/type-sizes/build`: every workspace package, or those `-p` names. Cargo compiles the crates
whose sources, features, flags, profile settings, compiler or dependencies changed since it last
compiled them there, and keeps the record of each compilation with it, which `build` reads for
every crate, compiled or not. It writes each future's size and states to
`target/type-sizes/<label>.json`, with the sources that name its async blocks, and copies the
`lore` binary, where the build makes it, to `target/type-sizes/<label>-lore`. The workspace crates
are compiled with `RUSTC_BOOTSTRAP=1`. Linux and macOS.

Cargo finds a changed file by its modification time. `build` also compares the contents of the
sources of the workspace's crates and build scripts. It misses a change of another file that leaves
the file with an earlier time: after one of a file that a build script reads, use `rebuild`, and
after one in `vendor/`, remove `target/type-sizes/build`.

`rebuild` does what `build` does after removing what cargo built of the workspace's packages there,
so it compiles every crate of the workspace that it builds.

`compare` lists the futures whose size differs between two builds, and those in one build only.
An async block is named by its source span; a span in the base is mapped to the lines of the new
source, so that a block whose lines moved is matched with itself. A block that another crate
instantiates is also listed under its def path. A label that contains `/` is the path of a
build's JSON file.

`show` prints the futures whose name matches the regex, largest first: each state's size, the
future it awaits, and the locals and captures it holds.
"""

import argparse
import difflib
import hashlib
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT = ROOT / "target" / "type-sizes"

TYPE = re.compile(r"^print-type-size type: `(.*)`: (\d+) bytes")
STATE = re.compile(r"^print-type-size     variant `(\w+)`: (\d+) bytes")
FIELD = re.compile(
    r"^print-type-size         (upvar|local) `\.?([^`]*)`: (\d+) bytes(?:.*, type: (.*))?$"
)
COROUTINE = ("{async fn body of ", "{async block@", "{async closure body@")
CRATE = re.compile(r"\blore(?:_\w+)?::")
CHECKSUM = re.compile(r"^# checksum:sha256=(\w+) file_len:\d+ (.*)$", re.MULTILINE)
RULE = re.compile(r"^([^#\n].*):$", re.MULTILINE)
SPAN = re.compile(r"(lore[\w-]*/src/[\w/.-]+\.rs):(\d+):(\d+): (\d+):(\d+)")


def is_compilation(arguments):
    """Whether the rustc `arguments` compile a crate, rather than answer one of the queries cargo
    runs to learn the target."""
    return "--crate-name" in arguments and not any(
        argument.startswith("--print") for argument in arguments
    )


def option(arguments, name):
    """The value of the rustc option `name`, the argument after it."""
    return arguments[arguments.index(name) + 1]


def wrap(rustc, arguments):
    """The rustc wrapper: compiles a workspace crate with `-Zprint-type-sizes` and prints what it
    found as one JSON line, `{"type_sizes": {"futures": ..., "sources": ...}}`, on standard error.
    The record of a build script holds its sources and no future.

    Cargo keeps the lines a compilation prints there with that compilation, and prints them again
    whenever it takes the crate as up to date, so a crate's record is always that of the
    compilation cargo uses. Cargo passes only workspace members through `RUSTC_WORKSPACE_WRAPPER`.
    """
    if not is_compilation(arguments):
        os.execvp(rustc, [rustc, *arguments])
    options = ["-Zchecksum-hash-algorithm=sha256"]
    if not option(arguments, "--crate-name").startswith("build_script_"):
        options.append("-Zprint-type-sizes")
    # `close_fds=False` leaves rustc the file descriptors of cargo's jobserver.
    with subprocess.Popen(
        [rustc, *arguments, *options],
        env=dict(os.environ, RUSTC_BOOTSTRAP="1"),
        stdout=subprocess.PIPE,
        close_fds=False,
        text=True,
        errors="replace",
    ) as process:
        futures = parse(process.stdout)
    if process.returncode < 0:
        os.kill(os.getpid(), -process.returncode)
    if process.returncode != 0:
        sys.exit(process.returncode)
    record = {
        "type_sizes": {"futures": futures, "sources": compiled_sources(arguments)}
    }
    print(json.dumps(record), file=sys.stderr)
    sys.exit(0)


def compiled_sources(arguments):
    """The files a finished compilation read, each with the SHA-256 digest of the contents rustc
    read, from its dep-info file. Rustc gives no digest of an included file whose path holds a
    space: that file has the digest of its present contents."""
    suffix = next(
        (
            argument.removeprefix("extra-filename=")
            for argument in arguments
            if argument.startswith("extra-filename=")
        ),
        "",
    )
    name = option(arguments, "--crate-name") + suffix + ".d"
    info = (pathlib.Path(option(arguments, "--out-dir")) / name).read_text()
    read = {unescaped(path): found for found, path in CHECKSUM.findall(info)}
    # Each file is also the target of a rule without dependencies.
    paths = [unescaped(path) for path in RULE.findall(info)]
    return {path: read.get(path) or digest(path) for path in paths}


def unescaped(path):
    """The file a path in a dep-info file names."""
    return path.replace("\\ ", " ")


def digest(path):
    """The SHA-256 digest of the file at `path`, from the repository's root, or None without one."""
    try:
        return hashlib.sha256((ROOT / path).read_bytes()).hexdigest()
    except OSError:
        return None


def parse(lines):
    """The futures in one compilation's type-size output, each at its largest size."""
    futures = {}
    future = None
    for line in lines:
        if line.startswith("print-type-size type:"):
            future = None
            match = TYPE.match(line)
            if match and match.group(1).startswith(COROUTINE):
                name, size = CRATE.sub("", match.group(1)), int(match.group(2))
                if name not in futures or futures[name]["size"] < size:
                    future = futures[name] = {"size": size, "states": []}
            continue
        if future is None:
            continue
        match = STATE.match(line)
        if match:
            future["states"].append(
                {
                    "name": match.group(1),
                    "size": int(match.group(2)),
                    "awaitee": None,
                    "held": [],
                }
            )
            continue
        match = FIELD.match(line)
        if match and future["states"]:
            kind, name, size, awaitee = match.groups()
            state = future["states"][-1]
            if name == "__awaitee":
                state["awaitee"] = [int(size), CRATE.sub("", awaitee or "?")]
            else:
                state["held"].append([kind, name, int(size)])
    return futures


def merge(records):
    """The futures of every record, each at its largest size across crates, from the first record
    that has it at that size."""
    merged = {}
    for record in records:
        for name, future in record["futures"].items():
            if name not in merged or merged[name]["size"] < future["size"]:
                merged[name] = future
    return merged


def build_environment():
    """The environment of the build in `target/type-sizes/build`.

    The wrapper's file name holds the digest of this script. Cargo compiles a crate again under
    another wrapper path, so no record comes from another version of the script. Debug information
    stays in the binary: the next label's build rewrites the `.dwo` files a kept binary would read.
    """
    OUT.mkdir(parents=True, exist_ok=True)
    script = pathlib.Path(__file__).resolve()
    wrapper = OUT / f"rustc-wrapper-{digest(script)[:16]}"
    wrapper.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" wrap "$@"\n')
    wrapper.chmod(0o755)
    return dict(
        os.environ,
        CARGO_TARGET_DIR=str(OUT / "build"),
        CARGO_INCREMENTAL="0",
        CARGO_PROFILE_DEV_SPLIT_DEBUGINFO="off",
        RUSTC_WORKSPACE_WRAPPER=str(wrapper),
    )


def clean(selection, environment):
    """Removes what cargo built of the packages that cargo's options `selection` name, so that the
    next build compiles them again."""
    command = ["cargo", "clean", *selection]
    if subprocess.run(command, cwd=ROOT, env=environment, check=False).returncode != 0:
        sys.exit("cargo clean failed")


def cargo_build(packages, environment):
    """Builds `packages`, or the workspace without any. Returns whether that worked, the record of
    each workspace crate built, after the ID of its package, and the path of the `lore` binary,
    where the build makes it. Prints the compiler's other messages and output. The records are in
    the order of their crates' names, then of their contents, whatever the order of the
    compilations."""
    ansi = "json-diagnostic-rendered-ansi" if sys.stderr.isatty() else "json"
    selected = [f"--package={package}" for package in packages] or ["--workspace"]
    found, binary = {}, None
    with subprocess.Popen(
        ["cargo", "build", f"--message-format={ansi}", *selected],
        cwd=ROOT,
        env=environment,
        stdout=subprocess.PIPE,
        text=True,
    ) as process:
        for line in process.stdout:
            if not line.startswith("{"):
                sys.stderr.write(line)
                continue
            message = json.loads(line)
            if message["reason"] == "compiler-message":
                if "type_sizes" in message["message"]:
                    crate = message["target"]["name"].replace("-", "_")
                    record = message["message"]["type_sizes"]
                    found[crate, line] = (message["package_id"], record)
                else:
                    sys.stderr.write(message["message"].get("rendered") or "")
            elif (
                message["reason"] == "compiler-artifact"
                and message["target"]["name"] == "lore"
                and message["executable"]
            ):
                binary = message["executable"]
    records = [found[key] for key in sorted(found)]
    return process.returncode == 0, records, binary


def outdated(records):
    """The IDs of the packages of which a compilation in `records` read a source file that has
    other contents. Cargo compares modification times, so it takes a crate as up to date after a
    file gets earlier contents back with their earlier time, as when a copy is moved over it. A
    file can also change after the compiler read it."""
    current = {
        path: digest(path) for _, record in records for path in record["sources"]
    }
    return {
        package
        for package, record in records
        if any(current[path] != found for path, found in record["sources"].items())
    }


def label(text):
    """The build label `text`, which names files."""
    if not re.fullmatch(r"[\w.-]+", text):
        raise argparse.ArgumentTypeError(f"a label is a file name: {text}")
    return text


def build(args):
    """Builds, compiling the crates cargo finds changed, and writes the files of the label. An
    outdated crate can also fail the build, where a crate that depends on it doesn't compile
    against it, so `build` compiles those again before it gives up."""
    environment = build_environment()
    packages = args.package or []
    built, records, binary = cargo_build(packages, environment)
    if changed := outdated(records):
        clean([f"--package={package}" for package in changed], environment)
        built, records, binary = cargo_build(packages, environment)
        if outdated(records):
            sys.exit("a source file changed during the build")
    if not built:
        sys.exit("cargo build failed")
    futures = merge(record for _, record in records)
    files = {span.group(1) for name in futures for span in SPAN.finditer(name)}
    sources = {
        file: (ROOT / file).read_text()
        for file in sorted(files)
        if (ROOT / file).is_file()
    }
    model = OUT / f"{args.label}.json"
    model.write_text(json.dumps({"futures": futures, "sources": sources}))
    kept_binary = OUT / f"{args.label}-lore"
    if binary:
        shutil.copy2(binary, kept_binary)
    else:
        kept_binary.unlink(missing_ok=True)
    print(f"{len(futures)} futures in {model}")


def rebuild(args):
    """Builds as `build` does, after removing what cargo built of every workspace package."""
    clean(["--workspace"], build_environment())
    build(args)


def load(label):
    path = pathlib.Path(label) if "/" in label else OUT / f"{label}.json"
    return json.loads(path.read_text())


def remapper(base, new):
    """Maps the spans in a base future's name to the lines of the new source."""
    maps = {}

    def line_map(file):
        if file not in maps:
            if base.get(file) == new.get(file):
                maps[file] = None
            elif file in base and file in new:
                old_lines, new_lines = base[file].splitlines(), new[file].splitlines()
                maps[file] = {}
                matcher = difflib.SequenceMatcher(
                    None, old_lines, new_lines, autojunk=False
                )
                for block in matcher.get_matching_blocks():
                    for offset in range(block.size):
                        maps[file][block.a + offset + 1] = block.b + offset + 1
            else:
                maps[file] = {}
        return maps[file]

    def span(match):
        lines = line_map(match.group(1))
        if lines is None:
            return match.group(0)
        start, end = lines.get(int(match.group(2))), lines.get(int(match.group(4)))
        if start is None or end is None:
            return match.group(0) + " (changed)"
        return f"{match.group(1)}:{start}:{match.group(3)}: {end}:{match.group(5)}"

    return lambda name: SPAN.sub(span, name)


def compare(args):
    base, new = load(args.base), load(args.new)
    remap = remapper(base["sources"], new["sources"])
    before = {}
    for name, future in base["futures"].items():
        name = remap(name)
        before[name] = max(before.get(name, 0), future["size"])
    after = {name: future["size"] for name, future in new["futures"].items()}
    common = before.keys() & after.keys()
    changed = [
        (after[name] - before[name], name)
        for name in common
        if after[name] != before[name]
    ]
    smaller = sorted(change for change in changed if change[0] < 0)
    larger = sorted((change for change in changed if change[0] > 0), reverse=True)
    print(
        f"{len(common)} futures in both builds: {len(smaller)} smaller, {len(larger)} larger"
    )
    for title, rows in (("Smaller", smaller), ("Larger", larger)):
        if rows:
            print(f"{title}:")
        for delta, name in rows:
            print(f"  {before[name]:>7} -> {after[name]:>7} {delta:>+7}  {name}")
    for title, names, sizes in (
        (args.base, before.keys() - after.keys(), before),
        (args.new, after.keys() - before.keys(), after),
    ):
        if names:
            print(f"Only in {title}:")
        for name in sorted(names, key=lambda name: -sizes[name]):
            print(f"  {sizes[name]:>7}  {name}")


def show(args):
    futures = load(args.label)["futures"]
    pattern = re.compile(args.regex)
    matches = sorted(
        (
            (future["size"], name)
            for name, future in futures.items()
            if pattern.search(name)
        ),
        reverse=True,
    )
    for size, name in matches[: args.limit]:
        print(f"{size:>7}  {name}")
        for state in futures[name]["states"]:
            if state["name"] in ("Returned", "Panicked"):
                continue
            awaitee = (
                f"  awaits {state['awaitee'][0]}: {state['awaitee'][1]}"
                if state["awaitee"]
                else ""
            )
            print(f"    {state['name']} {state['size']}{awaitee}")
            for kind, title in (("local", "locals"), ("upvar", "captures")):
                held = sorted(
                    (field for field in state["held"] if field[0] == kind and field[2]),
                    key=lambda field: -field[2],
                )
                if held:
                    print(
                        f"      {title}: "
                        + ", ".join(f"{field[1]} {field[2]}" for field in held)
                    )
    if len(matches) > args.limit:
        print(f"{len(matches) - args.limit} more; raise --limit")


def main():
    if len(sys.argv) > 2 and sys.argv[1] == "wrap":
        wrap(sys.argv[2], sys.argv[3:])
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    commands = parser.add_subparsers(required=True)
    for name, run in (("build", build), ("rebuild", rebuild)):
        command = commands.add_parser(name)
        command.add_argument("label", type=label)
        command.add_argument("-p", "--package", action="append")
        command.set_defaults(run=run)
    command = commands.add_parser("compare")
    command.add_argument("base")
    command.add_argument("new")
    command.set_defaults(run=compare)
    command = commands.add_parser("show")
    command.add_argument("label")
    command.add_argument("regex")
    command.add_argument("--limit", type=int, default=8)
    command.set_defaults(run=show)
    args = parser.parse_args()
    args.run(args)


if __name__ == "__main__":
    main()
