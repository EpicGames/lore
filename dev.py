#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""The entry point for building and testing Lore: each subcommand runs the command of the
development workflow that `docs/developing/code-standards/running-tests.md` documents.

    python3 dev.py <subcommand> [arguments]

Each subcommand prints its command and runs it in the repository's root, whatever the working
directory, with the arguments after the subcommand passed on (`check` takes none), and exits with
its exit status. A command that can't start fails with the status a POSIX shell gives it: 127
where it isn't found, else 126. The helper scripts run with the Python that runs this script.

A subcommand with one command, on Linux and macOS, replaces the script with it, so that the
command gets every signal sent to the script and ends as a signal ends it, as when it runs
directly. `check`, and a subcommand on Windows, runs its commands in turn, each whether or not
one before it failed, names those that failed, and exits with the status of the first that
failed, else 0. Ctrl+C and Ctrl+Break reach the running command from the console, and once one
of them has come, the script starts no other command and exits as SIGINT ends a process on Linux
and macOS, and with 130 on Windows. On Linux and macOS a SIGTERM or SIGHUP the script gets goes
on to the running command, and the script starts no other and ends by that signal.
"""

from __future__ import annotations

import os
import shlex
import signal
import subprocess
import sys
from collections.abc import Callable
from pathlib import Path

ROOT = Path(__file__).resolve().parent
# How the script starts a helper script and cargo.
PYTHON = [sys.executable]
CARGO = ["cargo"]
CRATE_FLAGS = "scripts/lore-crate-flags/cargo.py"
BUILD_BOTH = "scripts/build-both.py"
WORKSPACE_HACK = "scripts/workspace-hack/generate.py"
# The workspace's lint, which `check` and the pre-commit hook `.pre-commit-clippy.py` run, so that
# a run of either leaves the other nothing to lint again. `-D warnings` denies rustc's and clippy's
# warnings in the workspace's members. `build.warnings` denies every lint warning, cargo's own lints
# such as `unused_dependencies` among them, of every package built from a path: the members and the
# crates under `vendor/`.
LINT = [
    CRATE_FLAGS,
    "clippy",
    "--all-targets",
    "--config",
    'build.warnings="deny"',
    "--",
    "-D",
    "warnings",
    "--no-deps",
]
INTERRUPTS = tuple(
    getattr(signal, name) for name in ("SIGINT", "SIGBREAK") if hasattr(signal, name)
)
STOP_SIGNALS = INTERRUPTS + tuple(
    getattr(signal, name) for name in ("SIGTERM", "SIGHUP") if hasattr(signal, name)
)
# The exit status of a Windows process that a console's Ctrl+C or Ctrl+Break ended.
STATUS_CONTROL_C_EXIT = 0xC000013A

# The command that runs, and the first signal that stopped the script, once one has.
RUNNING: subprocess.Popen | None = None
STOPPED_BY: int | None = None


def build(args: list[str]) -> list[list[str]]:
    return [PYTHON + [CRATE_FLAGS, "build", *args]]


def unit(args: list[str]) -> list[list[str]]:
    return [PYTHON + [CRATE_FLAGS, "unit", *args]]


def smoke(args: list[str]) -> list[list[str]]:
    return [PYTHON + [BUILD_BOTH, "--smoke", "--", *pytest_args(args)]]


def test(args: list[str]) -> list[list[str]]:
    return [PYTHON + [BUILD_BOTH, "--unit", "--smoke", "--", *pytest_args(args)]]


def clippy(args: list[str]) -> list[list[str]]:
    return [PYTHON + [CRATE_FLAGS, "clippy", *args]]


def cargo_check(args: list[str]) -> list[list[str]]:
    return [PYTHON + [CRATE_FLAGS, "check", *args]]


def check(_args: list[str]) -> list[list[str]]:
    return [
        CARGO + ["+nightly", "fmt", "--all", "--", "--check"],
        PYTHON + LINT,
        PYTHON + [WORKSPACE_HACK, "--check"],
    ]


def fmt(args: list[str]) -> list[list[str]]:
    return [CARGO + ["+nightly", "fmt", "--all", *args]]


# Each subcommand: the function that gives its commands for its arguments, what it takes, and
# what it runs.
SUBCOMMANDS: dict[str, tuple[Callable[[list[str]], list[list[str]]], str, str]] = {
    "build": (build, "[cargo args]", f"the dev build: {CRATE_FLAGS} build"),
    "unit": (unit, "[cargo args]", f"the unit suite: {CRATE_FLAGS} unit"),
    "smoke": (smoke, "[pytest args]", f"the smoke suite: {BUILD_BOTH} --smoke --"),
    "test": (test, "[pytest args]", f"both suites: {BUILD_BOTH} --unit --smoke --"),
    "clippy": (clippy, "[cargo args]", f"a lint: {CRATE_FLAGS} clippy"),
    "cargo-check": (cargo_check, "[cargo args]", f"a type check: {CRATE_FLAGS} check"),
    "check": (check, "", "the format, lint and feature-section checks"),
    "fmt": (fmt, "[cargo fmt args]", "the formatting: cargo +nightly fmt --all"),
}


def pytest_args(args: list[str]) -> list[str]:
    """`args` without a leading `--`, so that `smoke -- <pytest args>` and `smoke <pytest args>`
    pass the same options to the smoke suite."""
    return args[1:] if args[:1] == ["--"] else args


def usage() -> str:
    lines = ["usage: python3 dev.py <subcommand> [arguments]", "", "subcommands:"]
    lines += [
        f"  {f'{name} {takes}':26} {does}"
        for name, (_, takes, does) in SUBCOMMANDS.items()
    ]
    return "\n".join(lines)


def show(command: list[str]) -> str:
    """`command` quoted as the POSIX shell, or on Windows the C runtime, splits a command line."""
    return subprocess.list2cmdline(command) if os.name == "nt" else shlex.join(command)


def announce(command: list[str]) -> None:
    """Prints `command` before it runs."""
    print(f"dev.py: {show(command)}", flush=True)


def report_start_failure(command: list[str], error: OSError) -> int:
    """Reports that `command` can't start, with `error`, and returns the exit status a POSIX shell
    gives such a command: 127 where it isn't found, else 126."""
    print(f"dev.py: cannot start {show(command)}: {error}", file=sys.stderr, flush=True)
    return 127 if isinstance(error, FileNotFoundError) else 126


def on_stop_signal(signum: int, _frame) -> None:
    """Records the first signal that stops the script, and sends a signal other than Ctrl+C and
    Ctrl+Break, which reach the command from the console, on to the running command."""
    global STOPPED_BY
    if STOPPED_BY is None:
        STOPPED_BY = signum
    if signum not in INTERRUPTS and RUNNING is not None:
        RUNNING.send_signal(signum)


def run(command: list[str]) -> int | None:
    """Prints `command`, runs it in the repository's root and returns its exit status, 128 plus
    the signal where a signal ended it, `report_start_failure`'s where it can't start, or None
    where a signal stopped the script before it started. A signal that comes while it starts,
    which the command may miss, goes on to it on Linux and macOS, and on Windows ends it."""
    global RUNNING, STOPPED_BY
    announce(command)
    if STOPPED_BY is not None:
        return None
    try:
        proc = subprocess.Popen(command, cwd=ROOT)
    except OSError as error:
        return report_start_failure(command, error)
    with proc:
        RUNNING = proc
        if STOPPED_BY is not None:
            if os.name == "posix":
                proc.send_signal(STOPPED_BY)
            else:
                proc.kill()
        code = proc.wait()
        RUNNING = None
    # A console's Ctrl+C or Ctrl+Break can end the command before the script's handler runs.
    if STOPPED_BY is None and code == STATUS_CONTROL_C_EXIT:
        STOPPED_BY = signal.SIGINT
    return 128 - code if code < 0 else code


def run_in_turn(commands: list[list[str]]) -> int:
    """Runs `commands` in turn (`run`) until a signal stops the script, then names those that
    failed, and returns the exit status of the first that failed, else 0: 130 where Ctrl+C or
    Ctrl+Break stopped the script, and 128 plus the signal where another did."""
    failed: list[tuple[int, list[str]]] = []
    for command in commands:
        code = run(command)
        if code:
            failed.append((code, command))
        if STOPPED_BY is not None:
            break
    for code, command in failed:
        print(
            f"dev.py: exit status {code}: {show(command)}", file=sys.stderr, flush=True
        )
    if STOPPED_BY is not None:
        return 130 if STOPPED_BY in INTERRUPTS else 128 + STOPPED_BY
    return failed[0][0] if failed else 0


def commands_for(argv: list[str]) -> list[list[str]] | int:
    """The commands the arguments `argv` run, or the script's exit status where they run none."""
    if not argv or argv[0] in ("-h", "--help"):
        print(usage())
        return 0
    if argv[0] not in SUBCOMMANDS:
        print(f"dev.py: unknown subcommand {argv[0]}\n\n{usage()}", file=sys.stderr)
        return 2
    commands, takes, _ = SUBCOMMANDS[argv[0]]
    if not takes and argv[1:]:
        print(f"dev.py: {argv[0]} takes no arguments\n\n{usage()}", file=sys.stderr)
        return 2
    return commands(argv[1:])


def main() -> int:
    """Runs the script's subcommand. One command, on Linux and macOS, replaces the script, before
    the script handles any signal, or fails as `report_start_failure` says where it can't start.
    Otherwise the commands run in turn (`run_in_turn`) with the stop signals handled
    (`on_stop_signal`), and on Linux and macOS the script then ends by the signal that stopped it,
    if one did, so that the shell that started it sees the signal. A signal the script inherits
    ignored, as a shell starts a command in the background, stays ignored, for the commands too."""
    commands = commands_for(sys.argv[1:])
    if isinstance(commands, int):
        return commands
    if len(commands) == 1 and os.name == "posix":
        announce(commands[0])
        os.chdir(ROOT)
        try:
            os.execvp(commands[0][0], commands[0])
        except OSError as error:
            return report_start_failure(commands[0], error)
    for signum in STOP_SIGNALS:
        if signal.getsignal(signum) is not signal.SIG_IGN:
            signal.signal(signum, on_stop_signal)
    code = run_in_turn(commands)
    if STOPPED_BY is not None and os.name == "posix":
        signal.signal(STOPPED_BY, signal.SIG_DFL)
        os.kill(os.getpid(), STOPPED_BY)
    return code


if __name__ == "__main__":
    sys.exit(main())
