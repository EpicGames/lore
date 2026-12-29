#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Run a cargo command with the workspace's own crates compiled through `lore-crate-flags.rs`.

    python3 scripts/lore-crate-flags/cargo.py <cargo arguments>

such as `build`, `unit`, `smoke-binaries` or `test -p lore-io`, runs `cargo <cargo arguments>` in
the repository's root with the compiler wrapper `lore-crate-flags.rs` beside this script as both
`RUSTC_WRAPPER` and `RUSTC_WORKSPACE_WRAPPER`, and `LORE_CRATE_FLAGS_ROOT` set to the root. The
wrapper's doc comment lists the options it gives the workspace's crates, and why. It exits with
cargo's exit status.

The script compiles the wrapper, with `rustc -O --edition 2021` (`RUSTC`, else `rustc`, through
`rustup run <toolchain>` where the command selects one with `+<toolchain>`), once for each content
of its source, to `lore-crate-flags/<digest of the source>/` in the target directory
`cargo metadata` reports for the command. Cargo hashes the workspace wrapper's path into each workspace member's
`-C metadata`, so the members built through it are kept apart from those a plain cargo command
builds, but for the files in `deps` of a cdylib, and of an executable on Windows, which keep one
name, and a change to the wrapper's source builds them again. The dependencies are shared with
the plain builds.

`cargo clippy` names its driver as the workspace wrapper in place of the wrapper, which as
`RUSTC_WRAPPER` then runs the driver for each member's compile with the wrapper's options for the
member. Cargo hashes no `RUSTC_WRAPPER` into a unit, so a `clippy` through the script and a plain
one share every unit, the members' included.

The compiler wrapper cargo would otherwise use, `RUSTC_WRAPPER`, else `build.rustc-wrapper` in a
`--config` option of the command that cargo keeps, else `CARGO_BUILD_RUSTC_WRAPPER`, else
`build.rustc-wrapper` in a cargo configuration file or a file it includes, becomes the wrapper's
inner wrapper (`LORE_CRATE_FLAGS_INNER_WRAPPER`).
Where that is sccache, the wrapper takes the file name `sccache`, so that the `cc` crate also runs
its C and assembly compiles through it, which the wrapper hands on to sccache. A workspace wrapper
the command already has, which `RUSTC_WORKSPACE_WRAPPER`, `CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER` or
`build.rustc-workspace-wrapper` names, ends the script with an error that names it, since the
wrapper would replace it, but for `clippy`, whose driver replaces it either way.
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import tomllib
from collections.abc import Callable
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
SOURCE = Path(__file__).resolve().parent / "lore-crate-flags.rs"
EXE = ".exe" if sys.platform == "win32" else ""
NAME = "lore-crate-flags"
CACHE_NAME = "sccache"
WRAPPER_VARIABLES = ("RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER")
ROOT_VARIABLE = "LORE_CRATE_FLAGS_ROOT"
INNER_WRAPPER_VARIABLE = "LORE_CRATE_FLAGS_INNER_WRAPPER"
# The options cargo takes before its subcommand whose value is the next argument.
VALUE_OPTIONS = ("--config", "--color", "-C", "-Z", "--explain")


def configured(key: str) -> tuple[object, Path] | None:
    """`build.<key>` in the cargo configuration files that cargo reads in the repository's root,
    and the files they include, with the directory a path in it is relative to, or None where none
    sets it. Cargo reads `.cargo/config` (else `.cargo/config.toml`) in the root and in each
    directory above it, the nearest first, then `config` (else `config.toml`) in `CARGO_HOME`,
    which, where it is a relative path, is one from the root, where cargo runs. A file that is not
    TOML ends the script with an error that names it."""
    cargo_home = os.environ.get("CARGO_HOME")
    home = ROOT / cargo_home if cargo_home else Path.home() / ".cargo"
    directories = [directory / ".cargo" for directory in (ROOT, *ROOT.parents)]
    for directory in directories + ([] if home in directories else [home]):
        config = directory / "config"
        if not config.is_file():
            config = directory / "config.toml"
        setting = file_setting(config, key, set())
        if setting is not None:
            return setting
    return None


def build_entry(table: dict[str, object], key: str) -> object | None:
    """`build.<key>` of the configuration `table`, or None where it doesn't set it."""
    build = table.get("build")
    return build.get(key) if isinstance(build, dict) else None


def file_setting(config: Path, key: str, seen: set[Path]) -> tuple[object, Path] | None:
    """`build.<key>` as the configuration file `config` and the files it includes set it, with
    the directory two levels above the file that sets it, which a path in it is relative to, or
    None where none sets it. As cargo merges them, the file's own value wins over its includes',
    and a later include's over an earlier one's. An include is relative to the file that names it;
    one that is missing, or already in `seen`, the files this read is inside, sets nothing, as
    cargo reports it when it runs. A file that is not TOML ends the script with an error that names
    it."""
    try:
        with config.open("rb") as file:
            table = tomllib.load(file)
    except OSError:
        return None
    except tomllib.TOMLDecodeError as error:
        raise SystemExit(f"{Path(sys.argv[0]).name}: {config} is not TOML: {error}")
    value = build_entry(table, key)
    if value is not None:
        return value, config.parent.parent
    includes = table.get("include")
    if not isinstance(includes, list):
        return None
    seen = seen | {config.resolve()}
    for include in reversed(includes):
        path = include.get("path") if isinstance(include, dict) else include
        if not isinstance(path, str):
            continue
        included = config.parent / path
        if included.resolve() in seen:
            continue
        setting = file_setting(included, key, seen)
        if setting is not None:
            return setting
    return None


def config_options(arguments: list[str]) -> list[str]:
    """The values of the `--config` options among the cargo `arguments` before `--` that cargo
    keeps: given them both before and after the subcommand, cargo keeps only those after it."""
    before: list[str] = []
    after: list[str] = []
    group = before
    options = iter(arguments)
    for argument in options:
        if argument == "--":
            break
        if argument == "--config":
            group.append(next(options, ""))
        elif argument.startswith("--config="):
            group.append(argument.removeprefix("--config="))
        elif group is before and argument in VALUE_OPTIONS:
            next(options, None)
        elif group is before and not argument.startswith(("-", "+")):
            group = after
    return after or before


def command_line_setting(arguments: list[str], key: str) -> tuple[object, Path] | None:
    """`build.<key>` as the `--config` options among the cargo `arguments` that cargo keeps
    (`config_options`) set it, the last that sets it winning, with the directory a path in it is
    relative to, or None where none sets it. Cargo runs in the repository's root, so an option that
    names a file there holds a configuration file, read with the files it includes as
    `file_setting` reads them, and any other option is `KEY=VALUE` in TOML, whose paths are
    relative to the root. As for cargo, an option that no file can be found by, such as one too
    long for a file name, is not a file. A file that is not TOML ends the script with an error that
    names it; an option that is not TOML sets nothing."""
    found = None
    for option in config_options(arguments):
        if not option:
            continue
        file = ROOT / option
        if os.path.exists(file):
            setting = file_setting(file, key, set())
            if setting is not None:
                found = setting
            continue
        try:
            table = tomllib.loads(option)
        except tomllib.TOMLDecodeError:
            continue
        value = build_entry(table, key)
        if value is not None:
            found = (value, ROOT)
    return found


def configured_program(
    environment: dict[str, str], arguments: list[str], variable: str, key: str
) -> tuple[str, Path] | None:
    """The program, a compiler or a compiler wrapper, cargo would take, without the script, for
    the variable `variable` and the setting `build.<key>` to run the cargo `arguments`:
    `variable`, else `build.<key>` in a `--config` option among them that cargo keeps
    (`config_options`), else `CARGO_BUILD_<KEY>`, else `build.<key>` in a configuration file,
    with the directory a path in it is relative to: the repository's root, where cargo runs, for
    one from the environment. None where none names one, an empty name included, which turns a
    wrapper off."""
    named = environment.get(variable)
    if named is not None:
        setting: tuple[object, Path] | None = (named, ROOT)
    else:
        setting = command_line_setting(arguments, key)
        if setting is None:
            named = environment.get("CARGO_BUILD_" + key.upper().replace("-", "_"))
            setting = (named, ROOT) if named is not None else configured(key)
    if setting is None or not isinstance(setting[0], str) or not setting[0]:
        return None
    return setting[0], setting[1]


def _in_wrappers(program: str, base: Path, wrappers: Path) -> bool:
    """Whether `program`, a path from `base`, is in `wrappers`, where the script compiles the
    wrapper."""
    return (base / program).resolve().is_relative_to(wrappers.resolve())


def inner_wrapper(
    environment: dict[str, str], wrappers: Path, arguments: list[str]
) -> str | None:
    """The compiler wrapper cargo would use without the script to run the cargo `arguments`
    (`configured_program` of `RUSTC_WRAPPER` and `build.rustc-wrapper`), or None where none names
    one. A path with a separator is made absolute, since cargo runs the wrapper in each package's
    directory: one from the environment against the repository's root, where cargo runs, and a
    configured one against the directory cargo reads it from. A name without a separator becomes
    the absolute path `PATH` gives it, where it finds one, a relative entry of `PATH` being a
    directory from the root: on Windows the wrapper, named `sccache.exe` beside its inner
    wrapper's name, would otherwise find itself first. A wrapper in `wrappers`, where the script
    compiles the wrapper, as in an environment the script set up, leaves the inner wrapper that
    environment gives."""
    setting = configured_program(
        environment, arguments, "RUSTC_WRAPPER", "rustc-wrapper"
    )
    if setting is None:
        return None
    value, base = setting
    if _in_wrappers(value, base, wrappers):
        return environment.get(INNER_WRAPPER_VARIABLE) or None
    return _absolute(value, base, environment)


def _absolute(program: str, base: Path, environment: dict[str, str]) -> str:
    """`program` as a path from `base` where it has a separator, else as the `PATH` of
    `environment` (else of this process) finds it, a relative entry of which is a directory from
    the repository's root, where cargo runs, else as it is."""
    if "/" in program or "\\" in program:
        return str(base / program)
    entries = environment.get("PATH", os.environ.get("PATH", os.defpath))
    found = _on_path(program, [ROOT / entry for entry in entries.split(os.pathsep)])
    return str(found) if found else program


def _on_path(program: str, directories: list[Path]) -> Path | None:
    """The first executable file `program` names in `directories`, searched in turn, or None:
    on Windows `program` as it is where it ends in an extension of `PATHEXT`, else with each of
    them, and elsewhere `program`, executable. Unlike `shutil.which`, it searches no other
    directory, the working directory on Windows included, as a cargo running in another
    directory wouldn't."""
    if sys.platform == "win32":
        extensions = [
            extension.lower()
            for extension in os.environ.get("PATHEXT", ".COM;.EXE;.BAT;.CMD").split(";")
            if extension
        ]
        names = (
            [program]
            if Path(program).suffix.lower() in extensions
            else [program + extension for extension in extensions]
        )
    else:
        names = [program]
    for directory in directories:
        for name in names:
            candidate = directory / name
            if candidate.is_file() and os.access(candidate, os.X_OK):
                return candidate.absolute()
    return None


def program(name: str) -> str:
    """The program `name`, such as `cargo`, as the script starts it: the absolute path `PATH`
    gives it, a relative entry of `PATH` being a directory from the repository's root, where the
    script runs it, since Windows looks a program up from the working directory of the process
    that starts it, else `name` (`_absolute`)."""
    return _absolute(name, ROOT, dict(os.environ))


def toolchain(arguments: list[str]) -> list[str]:
    """The rustup toolchain the cargo `arguments` select, `+<toolchain>` as their first argument,
    as a list of that one argument, or an empty list where they select none."""
    return arguments[:1] if arguments and arguments[0].startswith("+") else []


def option_value(arguments: list[str], option: str) -> str | None:
    """The value of the last `option`, as `<option> <value>` or `<option>=<value>`, among the
    cargo `arguments` before `--`, or None where they give none."""
    found = None
    values = iter(arguments)
    for argument in values:
        if argument == "--":
            break
        if argument == option:
            found = next(values, None)
        elif argument.startswith(f"{option}="):
            found = argument.removeprefix(f"{option}=")
    return found


def subcommand(arguments: list[str]) -> str | None:
    """The cargo subcommand among the cargo `arguments`: the first before `--` that is neither an
    option nor the value of one, or None where they name none."""
    options = iter(arguments)
    for argument in options:
        if argument == "--":
            return None
        if argument in VALUE_OPTIONS:
            next(options, None)
        elif not argument.startswith(("-", "+")):
            return argument
    return None


def target_dir(arguments: list[str]) -> Path:
    """The target directory cargo uses for the cargo `arguments`, as `cargo metadata` reports it
    run in the repository's root with their toolchain (`toolchain`), the `--config` options cargo
    keeps of them (`config_options`), their `--manifest-path` and their `--target-dir`."""
    environment = dict(os.environ)
    given = option_value(arguments, "--target-dir")
    if given is not None:
        environment["CARGO_TARGET_DIR"] = given
    manifest = option_value(arguments, "--manifest-path")
    metadata = subprocess.run(
        [
            program("cargo"),
            *toolchain(arguments),
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            *(f"--config={option}" for option in config_options(arguments)),
            *(["--manifest-path", manifest] if manifest is not None else []),
        ],
        cwd=ROOT,
        env=environment,
        stdout=subprocess.PIPE,
        check=True,
    ).stdout
    return Path(json.loads(metadata)["target_directory"])


def wrapper_path(wrappers: Path, inner: str | None) -> Path:
    """Where the wrapper compiled from the current source goes in `wrappers`: named `sccache`
    where the inner wrapper `inner` is sccache, else `lore-crate-flags`."""
    digest = hashlib.sha256(SOURCE.read_bytes()).hexdigest()[:16]
    is_cache = inner is not None and Path(inner).stem.lower() == CACHE_NAME
    return wrappers / digest / f"{CACHE_NAME if is_cache else NAME}{EXE}"


def run_in_root(command: list[str]) -> None:
    """Runs `command` in the repository's root, where cargo runs, and raises
    `subprocess.CalledProcessError` where it fails."""
    subprocess.run(command, cwd=ROOT, check=True)


def compile_wrapper(
    path: Path,
    run_compiler: Callable[[list[str]], None],
    environment: dict[str, str],
    arguments: list[str],
) -> None:
    """Compiles the wrapper to `path` unless it is there, in a directory of this process's own
    from which it then moves the executable, so that a command running at the same time finds the
    whole file or none. `run_compiler` runs the compiler's command in the repository's root and
    raises `subprocess.CalledProcessError` where it fails, as `run_in_root` does. The compiler is
    the one cargo would run for the cargo `arguments` in `environment` (`configured_program` of
    `RUSTC` and `build.rustc`), else `rustc`: a path with a separator from the directory it is
    relative to, since on Windows a relative program is found from the working directory of the
    process that starts it, and a name without one as `PATH` finds it, a relative entry of `PATH`
    being a directory from the root. Where the arguments select a toolchain (`toolchain`), the
    compiler runs through `rustup run <toolchain>`, as cargo runs it with that toolchain."""
    if path.is_file():
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(dir=path.parent))
    try:
        compiler = configured_program(environment, arguments, "RUSTC", "rustc")
        rustc = _absolute(*(compiler or ("rustc", ROOT)), environment)
        selected = toolchain(arguments)
        rustup = (
            [program("rustup"), "run", selected[0].removeprefix("+")]
            if selected
            else []
        )
        run_compiler(
            [
                *rustup,
                rustc,
                "-O",
                "--edition",
                "2021",
                str(SOURCE),
                "-o",
                str(scratch / path.name),
            ]
        )
        try:
            os.replace(scratch / path.name, path)
        except OSError:
            if not path.is_file():
                raise
    finally:
        shutil.rmtree(scratch, ignore_errors=True)


def wrapped_environment(
    environment: dict[str, str],
    wrappers: Path,
    arguments: list[str],
    run_compiler: Callable[[list[str]], None],
) -> dict[str, str]:
    """`environment` with the variables that compile the workspace's crates through the wrapper
    in `wrappers`, which it compiles where needed with `run_compiler` (`compile_wrapper`), for the
    cargo `arguments`. The wrapper runs as the workspace wrapper, so a workspace wrapper the
    command already has (`configured_program` of `RUSTC_WORKSPACE_WRAPPER` and
    `build.rustc-workspace-wrapper`), other than the script's own, ends the script with an error
    that names it rather than being dropped. `cargo clippy` names its driver as the workspace
    wrapper in place of any other, so for `clippy` the one the command has is dropped as without
    the script."""
    workspace = configured_program(
        environment, arguments, "RUSTC_WORKSPACE_WRAPPER", "rustc-workspace-wrapper"
    )
    if (
        workspace is not None
        and not _in_wrappers(*workspace, wrappers)
        and subcommand(arguments) != "clippy"
    ):
        raise SystemExit(
            f"{Path(sys.argv[0]).name}: the command already has the workspace wrapper "
            f"{workspace[0]}, which this script's wrapper would replace"
        )
    inner = inner_wrapper(environment, wrappers, arguments)
    path = wrapper_path(wrappers, inner)
    compile_wrapper(path, run_compiler, environment, arguments)
    wrapped = dict(environment)
    for variable in WRAPPER_VARIABLES:
        wrapped[variable] = str(path)
    wrapped[ROOT_VARIABLE] = str(ROOT)
    if inner is None:
        wrapped.pop(INNER_WRAPPER_VARIABLE, None)
    else:
        wrapped[INNER_WRAPPER_VARIABLE] = inner
    return wrapped


def run(command: list[str], environment: dict[str, str]) -> int:
    """Runs `command` in the repository's root and returns its exit status. On Unix the script
    becomes the command; elsewhere it waits for it, leaving Ctrl+C and Ctrl+Break, which reach the
    command from the console, to the command."""
    if os.name == "posix":
        os.chdir(ROOT)
        os.execvpe(command[0], command, environment)
    for name in ("SIGINT", "SIGBREAK"):
        if hasattr(signal, name):
            signal.signal(getattr(signal, name), lambda _signum, _frame: None)
    with subprocess.Popen(command, cwd=ROOT, env=environment) as process:
        return process.wait()


def main() -> int:
    arguments = sys.argv[1:]
    wrappers = target_dir(arguments) / NAME
    environment = wrapped_environment(
        dict(os.environ), wrappers, arguments, run_in_root
    )
    return run([program("cargo"), *arguments], environment)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except subprocess.CalledProcessError as error:
        sys.exit(error.returncode)
