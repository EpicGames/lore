# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""What runs at once by default: the xdist workers of `-n auto` and the processes of the stress
runners, with `RUST_TEST_THREADS` set, unset and not a positive number, and the build jobs of
`contrib/bazel/lore-rbe`, with `CARGO_BUILD_JOBS` set and unset."""

import os
import subprocess
import sys
from pathlib import Path

import pytest
from xdist.plugin import pytest_xdist_auto_num_workers as xdist_answer

pytestmark = pytest.mark.smoke

ROOT = Path(__file__).resolve().parents[2]

linux_only = pytest.mark.skipif(
    sys.platform != "linux", reason="the script runs on Linux"
)

# The values of `RUST_TEST_THREADS` that set no limit, `None` for unset.
NO_LIMIT = [None, "", "0", "-8", "many"]

# Prints the `--jobs` the stress runner its first argument names takes with no option, on a host of
# 192 CPUs of which the process may use as many as its second argument says.
DRIVER = """
import importlib.util, os, sys
cpus = set(range(int(sys.argv[2])))
os.cpu_count = lambda: 192
os.sched_getaffinity = lambda _pid: cpus
spec = importlib.util.spec_from_file_location("stress", sys.argv[1])
stress = importlib.util.module_from_spec(spec)
spec.loader.exec_module(stress)
stress.build = lambda args: print(args.jobs)
sys.argv = ["stress.py", "build"]
sys.exit(stress.main())
"""


def _auto_workers(config, monkeypatch, threads, xdist_workers=None):
    """The workers `-n auto` starts with `RUST_TEST_THREADS` and `PYTEST_XDIST_AUTO_NUM_WORKERS` set
    to `threads` and `xdist_workers`, or unset where `None`."""
    for name, value in (
        ("RUST_TEST_THREADS", threads),
        ("PYTEST_XDIST_AUTO_NUM_WORKERS", xdist_workers),
    ):
        if value is None:
            monkeypatch.delenv(name, raising=False)
        else:
            monkeypatch.setenv(name, value)
    return config.hook.pytest_xdist_auto_num_workers(config=config)


def test_auto_starts_as_many_workers_as_rust_test_threads(pytestconfig, monkeypatch):
    more_than_the_cpus = (os.cpu_count() or 1) + 1
    assert (
        _auto_workers(pytestconfig, monkeypatch, str(more_than_the_cpus))
        == more_than_the_cpus
    )


@pytest.mark.parametrize("threads", NO_LIMIT)
def test_auto_keeps_xdists_answer_without_a_limit(pytestconfig, monkeypatch, threads):
    workers = _auto_workers(pytestconfig, monkeypatch, threads)
    assert workers == xdist_answer(pytestconfig)


def test_auto_prefers_xdists_own_variable(pytestconfig, monkeypatch):
    assert _auto_workers(pytestconfig, monkeypatch, "3", xdist_workers="5") == 5


@linux_only
@pytest.mark.parametrize("runner", ["state-stress", "renumber-stress"])
@pytest.mark.parametrize(
    ("threads", "cpus", "jobs"),
    [
        ("44", 16, 5),
        ("7", 16, 1),
        (None, 4, 1),
        *((value, 16, 2) for value in NO_LIMIT),
    ],
)
def test_a_stress_runner_starts_an_eighth_of_the_limit(runner, threads, cpus, jobs):
    env = {k: v for k, v in os.environ.items() if k != "RUST_TEST_THREADS"}
    if threads is not None:
        env["RUST_TEST_THREADS"] = threads
    script = ROOT / "scripts" / runner / "stress.py"
    printed = subprocess.run(
        [sys.executable, "-c", DRIVER, str(script), str(cpus)],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    assert int(printed) == jobs


@linux_only
@pytest.mark.parametrize(
    ("variables", "option"),
    [
        ({"CARGO_BUILD_JOBS": "3"}, "-j3"),
        ({"CARGO_BUILD_JOBS": "3", "JOBS": "2"}, "-j2"),
        ({}, "-j6"),
    ],
    ids=["build-jobs", "own-variable", "unset"],
)
def test_lore_rbe_builds_with_the_build_jobs(scratch_dir, variables, option):
    stand_in = scratch_dir("lore-rbe-cargo", create=True) / "cargo"
    stand_in.write_text('#!/bin/sh\necho "$@"\n')
    stand_in.chmod(0o755)
    env = {k: v for k, v in os.environ.items() if k not in ("CARGO_BUILD_JOBS", "JOBS")}
    env |= {"PATH": f"{stand_in.parent}{os.pathsep}{env['PATH']}"} | variables
    builds = subprocess.run(
        ["bash", str(ROOT / "contrib" / "bazel" / "lore-rbe"), "build"],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    ).stdout.splitlines()
    assert len(builds) == 2 and all(option in build.split() for build in builds)
