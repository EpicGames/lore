# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Runs `scripts/build-both.py` against stand-ins for cargo and the smoke suite, so that
`test_build_both.py` can send it a signal at a known point, with no build.

    python build_both_stand_in.py <dir> <blocks> <on-signal> <grace> <output-wait> <sigint>
        <fails> <interrupted-start> <interrupted-alone> <options>

runs the script with its options `<options>`, `GRACE_SECONDS` set to `<grace>` and
`OUTPUT_WAIT_SECONDS` to `<output-wait>`, with SIGINT as a terminal gives a command, or with
`<sigint>` `ignored`, ignored as a shell gives a command it starts in the background, and with:

- a cargo that runs each command as a process that writes its process ID to `<dir>/<step>-started`
  and ends at once, `metadata` answering with the target directory `<dir>/target` and every other
  step writing the variables of the script's `JOBSERVER_VARIABLES` it was given to
  `<dir>/<step>-environment`, and those of `CRATE_FLAGS_VARIABLES` to
  `<dir>/<step>-crate-flags-environment`, as JSON, first, and the line `<step> ends` to its output as it
  ends. The steps are `metadata`, `smoke-build` (`build`), `test-build` (`test --no-run`) and
  `unit-suite` (`unit`), and any other command fails. The steps `<blocks>` names, a list
  `<step>,...`, instead wait to be ended once they have written their files: by the signal, or
  with `<on-signal>` `ignores`, which ignores Ctrl+C, Ctrl+Break and SIGTERM, by a kill alone,
  or with `<on-signal>` `cleans-up` ending on SIGTERM once it has written its process ID to
  `<dir>/<step>-cleaned-up`.
  Each ends itself after ten minutes, so that a test that fails leaves no process behind for
  longer. With `<blocks>` `output-held`, the smoke build starts such a process, which holds the
  build's output open, and ends; the process writes its file a second after the build has ended;
- a smoke suite that writes the variables of the script's `BINARY_VARIABLES` it was given to
  `<dir>/smoke-suite-environment`, as JSON, then writes `<dir>/smoke-suite-started` the same way
  and ends.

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

BUILD_BOTH = Path(__file__).resolve().parent.parent / "build-both.py"
SIGNALS_TO_IGNORE = ("SIGINT", "SIGBREAK", "SIGTERM")
CRATE_FLAGS_VARIABLES = (
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "LORE_CRATE_FLAGS_ROOT",
)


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
    mark(directory / f"{name}-started")
    if blocking:
        time.sleep(600)
    statuses = dict(item.split("=") for item in fails.split(",") if item)
    return int(statuses.get(name, 0))


def clean_up(directory: Path, name: str, signum: int) -> None:
    """Marks `<directory>/<name>-cleaned-up` and ends the step as SIGTERM's default would."""
    mark(directory / f"{name}-cleaned-up")
    raise SystemExit(128 + signum)


def hold_output(directory: Path, build: int) -> int:
    """Waits for the build `build` to end, then marks and waits as a step that blocks."""
    while os.getppid() == build:
        time.sleep(0.05)
    time.sleep(1)
    return step(directory, "output-held", "ends", "", "output-held")


def cannot_start_thread(thread: threading.Thread) -> None:
    """`threading.Thread.start` where the system can start no more threads."""
    raise RuntimeError("can't start new thread")


def step_name(args: list[str]) -> str | None:
    """The step the cargo command `args` stands for, or None where it stands for none."""
    if args[0] == "metadata":
        return "metadata"
    if args[0] == "build":
        return "smoke-build"
    if args[0] == "test" and "--no-run" in args:
        return "test-build"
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
    if name == "smoke-build" and blocks == "output-held":
        subprocess.Popen(
            [sys.executable, __file__, "hold", str(directory), str(os.getpid())]
        )
    record_environment(directory, name, build_both_module().JOBSERVER_VARIABLES)
    record_environment(directory, f"{name}-crate-flags", CRATE_FLAGS_VARIABLES)
    code = step(directory, blocks, on_signal, fails, name)
    print(f"{name} ends", flush=True)
    return code


def smoke_suite(directory: Path, fails: str) -> int:
    record_environment(directory, "smoke-suite", build_both_module().BINARY_VARIABLES)
    return step(directory, "", "", fails, "smoke-suite")


def wait_until_started(directory: Path, steps: str) -> None:
    """Waits, for at most a minute, until each step of the list `steps` (`<step>,...`) has
    written its file `<directory>/<step>-started`."""
    started = [directory / f"{name}-started" for name in steps.split(",")]
    deadline = time.monotonic() + 60
    while not all(path.exists() for path in started) and time.monotonic() < deadline:
        time.sleep(0.05)


def run_build_both(
    directory: str,
    blocks: str,
    on_signal: str,
    grace: str,
    output_wait: str,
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
    build_both.OUTPUT_WAIT_SECONDS = float(output_wait)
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
    if sys.argv[1] == "hold":
        sys.exit(hold_output(Path(sys.argv[2]), int(sys.argv[3])))
    sys.exit(run_build_both(*sys.argv[1:10], sys.argv[10:]))
