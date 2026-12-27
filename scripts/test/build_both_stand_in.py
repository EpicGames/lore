# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Runs `scripts/build-both.py` against stand-ins for cargo and the smoke suite, so that
`test_build_both.py` can send it a signal at a known point, with no build.

    python build_both_stand_in.py <dir> <blocks> <on-signal> <grace> <sigint> <fails>
        <interrupted-start> <interrupted-alone> <options>

runs the script with its options `<options>` and `GRACE_SECONDS` set to `<grace>`, with SIGINT as
a terminal gives a command, or with `<sigint>` `ignored`, ignored as a shell gives a command it
starts in the background, and with:

- a cargo that runs each command as a process that writes its process ID to `<dir>/<step>-started`
  and ends at once, `metadata` answering with the target directory `<dir>/target` and every other
  step writing its cargo arguments to `<dir>/<step>-arguments`, and the variables of
  `BUILD_VARIABLES` it was given to `<dir>/<step>-environment`, as JSON, first, and the line
  `<step> ends` to its output as it ends. The steps are `metadata`, `test-build` (`test
  --no-run`), `binary-build` (`smoke-binaries`) and `unit-suite` (`unit`), and any other command
  fails. A `binary-build` that ends with exit status 0 writes the binaries and `liblore` the
  script checks into `<dir>/target/debug` and their files in `deps` (`write_artifacts`). The
  steps `<blocks>` names, a list `<step>,...` that may be empty, instead wait to be ended once
  they have written their files: by the signal, or with `<on-signal>` `ignores`, which ignores
  Ctrl+C, Ctrl+Break and SIGTERM, by a kill alone, or with `<on-signal>` `cleans-up` ending on
  SIGTERM once it has written its process ID to `<dir>/<step>-cleaned-up`.
  Each ends itself after ten minutes, so that a test that fails leaves no process behind for
  longer;
- a smoke suite that writes the variables of `SMOKE_VARIABLES`, and `EXPECTS_TEST_UTIL`, it was given to
  `<dir>/smoke-suite-environment`, as JSON, then writes `<dir>/smoke-suite-started` the same way
  and ends. Where `<dir>/<REPLACED_BEFORE_THE_SUITE>` exists, it first writes each artifact that
  file names, a line each, into `<dir>/target/debug` without the mark of `test-util`, as a build in
  another terminal would, then runs a session of the smoke suite (`run_session`), with
  `<dir>/target` its target directory, in place of the step, and ends with its exit status: it
  writes no `<dir>/smoke-suite-started` and takes no status from `<fails>`.

Each step, the smoke suite among them, appends the lines `<step> started` and `<step> ended` to
`<dir>/steps` as it starts and ends, so that a test can read the order the steps ran in.

A step ends with exit status 0, or with the status `<fails>` gives it, a list
`<step>=<status>,...` that may be empty. The status `unstartable` makes the script fail to start
the step instead, once the steps `<blocks>` names have written their files, as a system that can
start no more processes fails: with the error of a process that can't start, and from then on
with that of a thread that can't start.

The step `<interrupted-start>` names, where it names one, starts only once a signal has stopped
the script: once the script has looked for a stop before starting it, the stand-in writes
`<dir>/<step>-starting` and waits for the signal, then lets the script start the step, and writes
the ID of the process it started to `<dir>/<step>-process`; with `<on-signal>` `cleans-up` it
then waits for the step to write `<dir>/<step>-started`, so that the step is ready for SIGTERM
before the script goes on. Where `<interrupted-alone>` names
steps, a list `<step>,...`, the stand-in sends SIGINT to the script's process alone once they have
written their files, as a Ctrl+C that reaches no step.
"""

import errno
import importlib.util
import json
import os
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

from artifact_variant import EXPECTS_TEST_UTIL, STAMP_MARKER, TEST_UTIL_BUILD_MARK

BUILD_BOTH = Path(__file__).resolve().parent.parent / "build-both.py"
SIGNALS_TO_IGNORE = ("SIGINT", "SIGBREAK", "SIGTERM")
# The variables of a build's environment that name the compiler wrapper and the target directory.
BUILD_VARIABLES = (
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "LORE_CRATE_FLAGS_ROOT",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
)
# The variables that name the binaries the smoke suite runs and the `liblore` its tests use. The
# list is kept apart from `build-both.py`'s `BINARY_VARIABLES`, so that a test checks the script's.
SMOKE_VARIABLES = (
    "LORE_EXECUTABLE_PATH",
    "LORE_SERVER_EXECUTABLE_PATH",
    "LORE_LIBRARY_PATH",
)


# The file of `<dir>` that names, a line each, the artifacts the binaries' build writes without the
# mark of `test-util` whatever `deps` holds.
WITHOUT_TEST_UTIL = "writes-without-test-util"
# The file of `<dir>` that names, a line each, the artifacts the smoke suite writes again without
# the mark of `test-util` before it runs a session of the smoke suite.
REPLACED_BEFORE_THE_SUITE = "replaced-before-the-suite"
# The contents `write_artifacts` gives an artifact built with `test-util`, and one built without it.
BUILT_WITH_TEST_UTIL = STAMP_MARKER + b"\0" + TEST_UTIL_BUILD_MARK + bytes(79)
BUILT_WITHOUT_TEST_UTIL = STAMP_MARKER + bytes(96)


def write_artifacts(directory: Path) -> None:
    """Writes each artifact of `build-both.py`'s `SMOKE_ARTIFACTS` into `<directory>/target/debug`
    and its file in `deps`, as a binaries' build with `test-util` writes them, with the mark of
    `test-util` in the version slot, but as a build that keeps a file it takes as fresh would:
    where the file in `deps` exists, it copies that file. Where `<directory>/<WITHOUT_TEST_UTIL>` names the artifact,
    it writes it without the mark."""
    without = directory / WITHOUT_TEST_UTIL
    plain = set(without.read_text().split()) if without.exists() else set()
    debug = directory / "target" / "debug"
    (debug / "deps").mkdir(parents=True, exist_ok=True)
    for name in build_both_module().SMOKE_ARTIFACTS:
        deps = debug / "deps" / name
        if name in plain:
            deps.write_bytes(BUILT_WITHOUT_TEST_UTIL)
        elif not deps.exists():
            deps.write_bytes(BUILT_WITH_TEST_UTIL)
        (debug / name).write_bytes(deps.read_bytes())


def build_both_module():
    """`scripts/build-both.py` as a module, which runs nothing on import."""
    spec = importlib.util.spec_from_file_location("build_both", BUILD_BOTH)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def record_environment(directory: Path, name: str, variables: tuple[str, ...]) -> None:
    """Writes the variables of `variables` this process was given to
    `<directory>/<name>-environment`, as JSON."""
    given = {v: os.environ[v] for v in variables if v in os.environ}
    (directory / f"{name}-environment").write_text(json.dumps(given))


def log_step(directory: Path, name: str, event: str) -> None:
    """Appends the line `<name> <event>` to `<directory>/steps`."""
    with (directory / "steps").open("a") as steps:
        steps.write(f"{name} {event}\n")


def mark(path: Path) -> None:
    """Writes this process's ID to `path`, whole before the path appears."""
    partial = path.with_name(path.name + ".partial")
    partial.write_text(str(os.getpid()))
    os.replace(partial, path)


def step(directory: Path, blocks: str, on_signal: str, fails: str, name: str) -> int:
    blocking = name in blocks.split(",")
    if blocking:
        for signal_name in SIGNALS_TO_IGNORE:
            if hasattr(signal, signal_name):
                signal.signal(
                    getattr(signal, signal_name),
                    signal.SIG_IGN if on_signal == "ignores" else signal.SIG_DFL,
                )
        if on_signal == "cleans-up":
            signal.signal(
                signal.SIGTERM,
                lambda signum, _frame: clean_up(directory, name, signum),
            )
    log_step(directory, name, "started")
    mark(directory / f"{name}-started")
    if blocking:
        time.sleep(600)
    statuses = dict(item.split("=") for item in fails.split(",") if item)
    log_step(directory, name, "ended")
    return int(statuses.get(name, 0))


def clean_up(directory: Path, name: str, signum: int) -> None:
    """Marks `<directory>/<name>-cleaned-up` and ends the step as SIGTERM's default would."""
    mark(directory / f"{name}-cleaned-up")
    raise SystemExit(128 + signum)


def cannot_start_thread(thread: threading.Thread) -> None:
    """`threading.Thread.start` where the system can start no more threads."""
    raise RuntimeError("can't start new thread")


def step_name(args: list[str]) -> str | None:
    """The step the cargo command `args` stands for, or None where it stands for none."""
    if args[0] == "metadata":
        return "metadata"
    if args[0] == "test" and "--no-run" in args:
        return "test-build"
    if args[0] == "smoke-binaries":
        return "binary-build"
    if args[0] == "unit":
        return "unit-suite"
    return None


def cargo(
    directory: Path, blocks: str, on_signal: str, fails: str, args: list[str]
) -> int:
    name = step_name(args)
    if name is None:
        raise SystemExit(f"build_both_stand_in.py: no step for cargo {' '.join(args)}")
    if name == "metadata":
        code = step(directory, blocks, on_signal, fails, "metadata")
        print(json.dumps({"target_directory": str(directory / "target")}))
        return code
    (directory / f"{name}-arguments").write_text(json.dumps(args))
    record_environment(directory, name, BUILD_VARIABLES)
    code = step(directory, blocks, on_signal, fails, name)
    if name == "binary-build" and code == 0:
        write_artifacts(directory)
    print(f"{name} ends", flush=True)
    return code


def run_session(options: list[str], env: dict[str, str], basetemp: Path) -> int:
    """Runs a session of the smoke suite, with `options` and the environment `env`, that collects
    the tests of `test_artifact_variant.py` and runs none, so that it starts no server, with
    `basetemp` its base temporary directory, and returns its exit status."""
    return subprocess.run(
        [sys.executable, "-m", "pytest", "--collect-only", "-q", "-p"]
        + ["no:cacheprovider", f"--basetemp={basetemp}"]
        + ["scripts/test/test_artifact_variant.py", *options],
        check=False,
        cwd=BUILD_BOTH.parent.parent,
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    ).returncode


def smoke_suite(directory: Path, fails: str) -> int:
    record_environment(directory, "smoke-suite", (*SMOKE_VARIABLES, EXPECTS_TEST_UTIL))
    replaced = directory / REPLACED_BEFORE_THE_SUITE
    if not replaced.exists():
        return step(directory, "", "", fails, "smoke-suite")
    for name in replaced.read_text().split():
        (directory / "target" / "debug" / name).write_bytes(BUILT_WITHOUT_TEST_UTIL)
    env = dict(os.environ, CARGO_TARGET_DIR=str(directory / "target"))
    log_step(directory, "smoke-suite", "started")
    code = run_session([], env, directory / "basetemp")
    log_step(directory, "smoke-suite", "ended")
    return code


def wait_until_started(directory: Path, steps: str) -> None:
    """Waits, for at most a minute, until each step of the list `steps` (`<step>,...`, which may
    be empty) has written its file `<directory>/<step>-started`."""
    started = [directory / f"{name}-started" for name in steps.split(",") if name]
    deadline = time.monotonic() + 60
    while not all(path.exists() for path in started) and time.monotonic() < deadline:
        time.sleep(0.05)


def run_build_both(
    directory: str,
    blocks: str,
    on_signal: str,
    grace: str,
    sigint: str,
    fails: str,
    interrupted_start: str,
    interrupted_alone: str,
    options: list[str],
) -> int:
    build_both = build_both_module()
    stand_in = [sys.executable, __file__]
    build_both.CARGO = stand_in + ["cargo", directory, blocks, on_signal, fails]
    build_both.SMOKE_SUITE = stand_in + ["smoke", directory, fails]
    build_both.GRACE_SECONDS = float(grace)
    unstartable = {
        item.split("=")[0] for item in fails.split(",") if item.endswith("=unstartable")
    }
    start = build_both.start
    popen = subprocess.Popen

    def cargo_step(cmd: list[str]) -> str | None:
        if cmd[: len(build_both.CARGO)] != build_both.CARGO:
            return None
        return step_name(cmd[len(build_both.CARGO) :])

    def start_unless_unstartable(cmd: list[str], **kwargs) -> subprocess.Popen:
        if cargo_step(cmd) in unstartable:
            wait_until_started(Path(directory), blocks)
            threading.Thread.start = cannot_start_thread
            raise OSError(errno.EAGAIN, "no process can start")
        return start(cmd, **kwargs)

    def popen_once_stopped(cmd: list[str], **kwargs) -> subprocess.Popen:
        name = cargo_step(cmd)
        if name != interrupted_start:
            return popen(cmd, **kwargs)
        mark(Path(directory) / f"{name}-starting")
        deadline = time.monotonic() + 60
        while build_both.STOPPED_BY is None and time.monotonic() < deadline:
            time.sleep(0.05)
        proc = popen(cmd, **kwargs)
        (Path(directory) / f"{name}-process").write_text(str(proc.pid))
        if on_signal == "cleans-up":
            wait_until_started(Path(directory), name)
        return proc

    def interrupt_once_started() -> None:
        wait_until_started(Path(directory), interrupted_alone)
        signal.raise_signal(signal.SIGINT)

    build_both.start = start_unless_unstartable
    if interrupted_start:
        subprocess.Popen = popen_once_stopped
    if interrupted_alone:
        threading.Thread(target=interrupt_once_started, daemon=True).start()
    # The script keeps ignoring a signal it inherits ignored, and a test runner can itself be
    # started with SIGINT ignored: start from the dispositions asked for.
    signal.signal(
        signal.SIGINT,
        signal.SIG_IGN if sigint == "ignored" else signal.default_int_handler,
    )
    signal.signal(signal.SIGTERM, signal.SIG_DFL)
    sys.argv = [str(BUILD_BOTH), *options]
    return build_both.run()


if __name__ == "__main__":
    if sys.argv[1] == "cargo":
        directory, blocks, on_signal, fails, *args = sys.argv[2:]
        sys.exit(cargo(Path(directory), blocks, on_signal, fails, args))
    if sys.argv[1] == "smoke":
        sys.exit(smoke_suite(Path(sys.argv[2]), sys.argv[3]))
    sys.exit(run_build_both(*sys.argv[1:9], sys.argv[9:]))
