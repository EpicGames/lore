# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Tests of `dev.py`, the entry point for building and testing, run against a stand-in for cargo
and the helper scripts: which commands each subcommand runs, in which directory and with which
arguments, which exit status it returns, and how a signal stops it."""

import importlib.util
import json
import os
import signal
import subprocess
import sys
import time
from collections.abc import Sequence
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[2]

# A stand-in for a command. It appends a JSON line to the log, its first argument: its working
# directory, the arguments it was given, and whether it inherited SIGTERM ignored. It then ends as
# the list of statuses, its second argument, gives the invocation of that number, 0 past its end:
# - a number: it exits with that status;
# - `sigterm` or `sigint`: that signal ends it;
# - `block`: it writes its process ID to `<log>.blocking` and waits ten minutes, unless a signal
#   ends it first;
# - `block-sigint`: as `block`, but SIGINT makes it exit with status 1, as a command that handles
#   Ctrl+C does.
STAND_IN = """
import json, os, signal, sys, time
log, statuses = sys.argv[1], json.loads(sys.argv[2])
with open(log, encoding="utf-8") as file:
    count = len(file.readlines())
with open(log, "a", encoding="utf-8") as file:
    ignored = signal.getsignal(signal.SIGTERM) is signal.SIG_IGN
    file.write(json.dumps([os.getcwd(), sys.argv[3:], ignored]) + "\\n")
status = statuses[count] if count < len(statuses) else 0
if status in ("sigterm", "sigint"):
    signum = signal.SIGTERM if status == "sigterm" else signal.SIGINT
    signal.signal(signum, signal.SIG_DFL)
    os.kill(os.getpid(), signum)
    time.sleep(60)
if status == "block-sigint":
    signal.signal(signal.SIGINT, lambda _signum, _frame: sys.exit(1))
    status = "block"
if status == "block":
    with open(log + ".blocking", "w", encoding="utf-8") as file:
        file.write(str(os.getpid()))
    time.sleep(600)
    status = 0
sys.exit(status)
"""

# Runs `dev.py` (its first argument) as its `__main__` runs it, with the arguments after the
# fourth, cargo and the Python that runs the helper scripts replaced by the stand-in (its second
# argument) with the log and the statuses (its third and fourth). Where `DEV_TEST_CARGO` holds a
# JSON list, that list replaces cargo instead. SIGINT, SIGTERM and SIGHUP start ignored where the
# JSON list `DEV_TEST_IGNORED` names their numbers, else at their default, whatever the test process
# inherited, as a CI runner may start it with SIGINT ignored.
DRIVER = """
import importlib.util, json, os, signal, sys
ignored = json.loads(os.environ["DEV_TEST_IGNORED"])
for name in ("SIGINT", "SIGTERM", "SIGHUP"):
    if hasattr(signal, name):
        signum = getattr(signal, name)
        signal.signal(signum, signal.SIG_IGN if signum in ignored else signal.SIG_DFL)
spec = importlib.util.spec_from_file_location("lore_dev", sys.argv[1])
dev = importlib.util.module_from_spec(spec)
spec.loader.exec_module(dev)
stand_in = [sys.executable, *sys.argv[2:5]]
dev.PYTHON = stand_in + ["python"]
dev.CARGO = json.loads(os.environ.get("DEV_TEST_CARGO", "null")) or stand_in + ["cargo"]
sys.argv = ["dev.py", *sys.argv[5:]]
sys.exit(dev.main())
"""

CHECKS = [
    ["cargo", "+nightly", "fmt", "--all", "--", "--check"],
    [
        "python",
        "scripts/lore-crate-flags/cargo.py",
        "clippy",
        "--all-targets",
        "--config",
        'build.warnings="deny"',
        "--",
        "-D",
        "warnings",
        "--no-deps",
    ],
    ["python", "scripts/workspace-hack/generate.py", "--check"],
]
posix_only = pytest.mark.skipif(
    os.name != "posix", reason="sends and checks POSIX signals"
)


def dev_module():
    """`dev.py`, loaded as a module."""
    spec = importlib.util.spec_from_file_location("lore_dev", ROOT / "dev.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def end_group(proc: subprocess.Popen) -> None:
    """Ends every process left in the process group that `proc` leads, and waits for `proc`."""
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    proc.wait()


class Dev:
    """Runs `dev.py` against the stand-in from a scratch directory, and reads the stand-in's
    log."""

    def __init__(self, directory: Path):
        self.directory = directory
        (directory / "stand_in.py").write_text(STAND_IN, encoding="utf-8")
        (directory / "driver.py").write_text(DRIVER, encoding="utf-8")
        self.log = directory / "log"

    def start(
        self,
        args: list[str],
        statuses: Sequence[int | str] = (),
        cargo: list[str] | None = None,
        ignored: Sequence[int] = (),
        **popen,
    ) -> subprocess.Popen:
        """Starts `dev.py` with `args`, the stand-in's invocations ending as `statuses` gives, and
        cargo replaced by `cargo` where given. `dev.py` starts with the signals `ignored` names
        ignored, and SIGINT, SIGTERM and SIGHUP otherwise at their default."""
        self.log.write_text("", encoding="utf-8")
        env = os.environ | {"DEV_TEST_IGNORED": json.dumps([int(s) for s in ignored])}
        if cargo is not None:
            env["DEV_TEST_CARGO"] = json.dumps(cargo)
        return subprocess.Popen(
            [
                sys.executable,
                str(self.directory / "driver.py"),
                str(ROOT / "dev.py"),
                str(self.directory / "stand_in.py"),
                str(self.log),
                json.dumps(list(statuses)),
                *args,
            ],
            cwd=self.directory,
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            **popen,
        )

    def run(
        self,
        args: list[str],
        statuses: Sequence[int | str] = (),
        cargo: list[str] | None = None,
    ) -> tuple[int, list[list[str]]]:
        """The exit status of `dev.py` with `args`, the stand-in's invocations ending as
        `statuses` gives and cargo replaced by `cargo` where given, and the commands it ran, each
        run in the repository's root."""
        code = self.start(args, statuses, cargo).wait(timeout=120)
        return code, self.commands()

    def commands(self) -> list[list[str]]:
        logged = [
            json.loads(line)
            for line in self.log.read_text(encoding="utf-8").splitlines()
        ]
        assert all(Path(cwd) == ROOT for cwd, _, _ in logged)
        return [args for _, args, _ in logged]

    def inherited_sigterm_ignored(self) -> list[bool]:
        """For each command run, whether it inherited SIGTERM ignored."""
        logs = self.log.read_text(encoding="utf-8").splitlines()
        return [json.loads(line)[2] for line in logs]

    def blocking_pid(self) -> int:
        """The process ID of the stand-in that blocks, once it has written it."""
        blocking = Path(f"{self.log}.blocking")
        deadline = time.monotonic() + 60
        while not blocking.exists() or not blocking.read_text(encoding="utf-8"):
            assert time.monotonic() < deadline
            time.sleep(0.05)
        return int(blocking.read_text(encoding="utf-8"))


@pytest.fixture
def dev(scratch_dir):
    return Dev(scratch_dir("dev", create=True))


# Each subcommand runs its documented command in the repository's root with the arguments after it
# passed on, a leading `--` before the smoke suite's options dropped.
@pytest.mark.smoke
@pytest.mark.parametrize(
    "args, expected",
    [
        (
            ["build", "-p", "lore-io", "--timings"],
            [
                "python",
                "scripts/lore-crate-flags/cargo.py",
                "build",
                "-p",
                "lore-io",
                "--timings",
            ],
        ),
        (
            ["unit", "-p", "lore-io", "--", "name", "--exact"],
            [
                "python",
                "scripts/lore-crate-flags/cargo.py",
                "unit",
                "-p",
                "lore-io",
                "--",
                "name",
                "--exact",
            ],
        ),
        (
            ["smoke", "-n", "4", "-k", "commit"],
            [
                "python",
                "scripts/build-both.py",
                "--smoke",
                "--",
                "-n",
                "4",
                "-k",
                "commit",
            ],
        ),
        (
            ["smoke", "--", "-n", "4"],
            ["python", "scripts/build-both.py", "--smoke", "--", "-n", "4"],
        ),
        (
            ["test", "--", "-n", "16"],
            ["python", "scripts/build-both.py", "--unit", "--smoke", "--", "-n", "16"],
        ),
        (["test"], ["python", "scripts/build-both.py", "--unit", "--smoke", "--"]),
        (
            ["clippy", "-p", "lore", "--test", "unit_check_sweep", "--", "-D", "warnings"],
            [
                "python",
                "scripts/lore-crate-flags/cargo.py",
                "clippy",
                "-p",
                "lore",
                "--test",
                "unit_check_sweep",
                "--",
                "-D",
                "warnings",
            ],
        ),
        (
            ["cargo-check", "-p", "lore-io"],
            ["python", "scripts/lore-crate-flags/cargo.py", "check", "-p", "lore-io"],
        ),
        (["fmt"], ["cargo", "+nightly", "fmt", "--all"]),
        (
            ["fmt", "--", "--check"],
            ["cargo", "+nightly", "fmt", "--all", "--", "--check"],
        ),
    ],
)
def test_a_subcommand_runs_its_command_with_the_arguments_passed_on(
    dev, args, expected
):
    assert dev.run(args) == (0, [expected])


# A subcommand returns the exit status of the command it ran.
@pytest.mark.smoke
@pytest.mark.parametrize(
    "subcommand", ["build", "unit", "smoke", "test", "clippy", "cargo-check", "fmt"]
)
def test_a_subcommand_returns_the_exit_status_of_its_command(dev, subcommand):
    code, commands = dev.run([subcommand], [3])
    assert code == 3
    assert len(commands) == 1


# A subcommand whose command a signal ended ends as that signal ends it.
@pytest.mark.smoke
@posix_only
@pytest.mark.parametrize(
    "subcommand", ["build", "unit", "smoke", "test", "clippy", "cargo-check", "fmt"]
)
def test_a_subcommand_whose_command_a_signal_ended_ends_by_that_signal(dev, subcommand):
    code, commands = dev.run([subcommand], ["sigterm"])
    assert code == -signal.SIGTERM
    assert len(commands) == 1


# `check` runs the format, lint and feature-section checks, each whether or not one before it
# failed, and returns the status of the first that failed, else 0.
@pytest.mark.smoke
@pytest.mark.parametrize(
    "statuses, expected",
    [([], 0), ([1, 0, 0], 1), ([0, 101, 0], 101), ([0, 0, 2], 2), ([1, 101, 2], 1)],
)
def test_check_runs_every_check_and_fails_where_one_fails(dev, statuses, expected):
    assert dev.run(["check"], statuses) == (expected, CHECKS)


# `check` counts a check that SIGTERM ended, which reached it alone, as a failure, 128 plus the
# signal, and runs the checks after it.
@pytest.mark.smoke
@posix_only
def test_check_counts_a_check_a_signal_ended_as_a_failure(dev):
    assert dev.run(["check"], ["sigterm"]) == (128 + signal.SIGTERM, CHECKS)


# `check` counts a check that SIGINT ended, which reached that check alone, as a failure, and runs
# the checks after it.
@pytest.mark.smoke
@posix_only
def test_check_goes_on_after_a_check_that_sigint_alone_ended(dev):
    assert dev.run(["check"], ["sigint"]) == (128 + signal.SIGINT, CHECKS)


# A Ctrl+C at the terminal, which reaches `dev.py` and the check it runs, stops `check` once that
# check has ended, whatever its exit status, and `dev.py` ends by SIGINT.
@pytest.mark.smoke
@posix_only
def test_ctrl_c_stops_check_after_the_running_check(dev):
    proc = dev.start(["check"], ["block-sigint"], start_new_session=True)
    try:
        dev.blocking_pid()
        os.killpg(proc.pid, signal.SIGINT)
        assert proc.wait(timeout=60) == -signal.SIGINT
    finally:
        end_group(proc)
    assert dev.commands() == CHECKS[:1]


# On Windows a console's Ctrl+C can end the command before `dev.py`'s handler runs, which the
# command's exit status shows: `check` then starts no other check and returns 130.
@pytest.mark.smoke
def test_check_stops_after_a_check_a_console_ctrl_c_ended(monkeypatch):
    module = dev_module()
    started = []

    class Ended:
        """A process that a console's Ctrl+C ended."""

        def __init__(self, command, **_kwargs):
            started.append(command)

        def __enter__(self):
            return self

        def __exit__(self, *_exc):
            return False

        def wait(self):
            return module.STATUS_CONTROL_C_EXIT

    monkeypatch.setattr(module.subprocess, "Popen", Ended)
    assert module.run_in_turn([["fmt"], ["clippy"]]) == 130
    assert started == [["fmt"]]


# A SIGTERM that `dev.py` inherits ignored, as a shell starts a command in the background, stays
# ignored for the commands it runs.
@pytest.mark.smoke
@posix_only
@pytest.mark.parametrize("subcommand", ["build", "check"])
def test_an_inherited_ignored_sigterm_stays_ignored_for_the_command(dev, subcommand):
    proc = dev.start([subcommand], ignored=[signal.SIGTERM])
    assert proc.wait(timeout=120) == 0
    ignored = dev.inherited_sigterm_ignored()
    assert ignored and all(ignored)


# SIGTERM sent to `dev.py` ends the command it runs, and `dev.py` then starts no other and ends by
# SIGTERM.
@pytest.mark.smoke
@posix_only
@pytest.mark.parametrize("subcommand", ["build", "check"])
def test_sigterm_sent_to_the_script_ends_its_command(dev, subcommand):
    proc = dev.start([subcommand], ["block"], start_new_session=True)
    try:
        pid = dev.blocking_pid()
        proc.send_signal(signal.SIGTERM)
        assert proc.wait(timeout=60) == -signal.SIGTERM
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
    finally:
        end_group(proc)
    assert len(dev.commands()) == 1


# A command that can't start, because it doesn't exist or isn't executable, fails with the status a
# POSIX shell gives it, 127 or 126: `check` still runs the checks after it, and a subcommand with
# one command ends with that status.
@pytest.mark.smoke
@pytest.mark.parametrize(
    "unstartable, expected",
    [
        ("missing", 127),
        pytest.param(
            "not_executable",
            126,
            marks=pytest.mark.skipif(os.name != "posix", reason="POSIX file modes"),
        ),
    ],
)
@pytest.mark.parametrize("subcommand, ran", [("check", CHECKS[1:]), ("fmt", [])])
def test_a_command_that_cannot_start_fails(dev, unstartable, expected, subcommand, ran):
    cargo = dev.directory / unstartable
    if unstartable == "not_executable":
        cargo.write_text("", encoding="utf-8")
        cargo.chmod(0o644)
    assert dev.run([subcommand], cargo=[str(cargo)]) == (expected, ran)


# Without a subcommand, with `--help`, with an unknown subcommand, or with arguments to `check`,
# the script runs nothing; it fails only for the last two.
@pytest.mark.smoke
@pytest.mark.parametrize(
    "args, expected",
    [([], 0), (["--help"], 0), (["-h"], 0), (["bench"], 2), (["check", "-v"], 2)],
)
def test_the_script_runs_nothing_without_a_known_subcommand(dev, args, expected):
    assert dev.run(args) == (expected, [])


# The pre-commit hook runs the lint that `check` runs, through the compiler wrapper's script, with
# the Python that runs the hook, in the repository's root, and exits with its status.
@pytest.mark.smoke
def test_the_pre_commit_hook_runs_the_lint_that_check_runs(monkeypatch):
    module = dev_module()
    ran = []

    def record(command, **kwargs):
        ran.append((command, kwargs))
        return subprocess.CompletedProcess(command, 5)

    monkeypatch.setattr(subprocess, "run", record)
    monkeypatch.setitem(sys.modules, "dev", module)
    # On Windows the hook rewrites `PATH`, which the test restores.
    monkeypatch.setenv("PATH", os.environ["PATH"])
    with pytest.raises(SystemExit) as exited:
        exec(compile((ROOT / ".pre-commit-clippy.py").read_text(), "hook", "exec"), {})
    assert exited.value.code == 5
    assert ran == [([sys.executable, *module.LINT], {"cwd": ROOT})]
    assert module.PYTHON + module.LINT in module.check([])
