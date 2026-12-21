# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""The order in which a run on xdist workers starts its units, `conftest._start_order`, on
stand-ins for collected tests, and that a worker of a run under `--dist loadgroup` applies it."""

import shlex
import tomllib
from pathlib import Path

import conftest
import pytest

pytestmark = pytest.mark.smoke


class _Test:
    """Stands in for a collected test: its node ID and the marks on it."""

    def __init__(self, nodeid: str, *marks: pytest.MarkDecorator):
        self.nodeid = nodeid
        self.marks = [mark.mark for mark in marks]

    def iter_markers(self, name: str):
        return (mark for mark in self.marks if mark.name == name)

    def get_closest_marker(self, name: str):
        return next(self.iter_markers(name), None)


def _start_order(*tests: _Test) -> list[str]:
    return [test.nodeid for test in conftest._start_order(list(tests))]


def test_slow_tests_and_the_groups_that_hold_one_start_first():
    """A slow test in no group, and a group holding a slow test, start before a group with more
    tests and before the tests in no group. The larger of the two slow units starts first, and
    every group's tests start together, in the order they were collected."""
    assert _start_order(
        _Test("plain-1"),
        _Test("big-1", pytest.mark.xdist_group("big")),
        _Test("slow-alone", pytest.mark.slow),
        _Test("big-2", pytest.mark.xdist_group("big")),
        _Test("holds-slow-1", pytest.mark.xdist_group("holds-slow")),
        _Test("big-3", pytest.mark.xdist_group("big")),
        _Test("holds-slow-2", pytest.mark.xdist_group("holds-slow"), pytest.mark.slow),
        _Test("plain-2"),
    ) == [
        "holds-slow-1",
        "holds-slow-2",
        "slow-alone",
        "big-1",
        "big-2",
        "big-3",
        "plain-1",
        "plain-2",
    ]


def test_without_slow_tests_the_units_with_the_most_tests_start_first():
    """Without a slow test, the units start by their count of tests, as xdist's own reorder would
    start them: units of one count in the order they first appear, a group of one test among the
    tests in no group."""
    assert _start_order(
        _Test("plain-1"),
        _Test("pair-1", pytest.mark.xdist_group("pair")),
        _Test("trio-1", pytest.mark.xdist_group("trio")),
        _Test("pair-2", pytest.mark.xdist_group("pair")),
        _Test("trio-2", pytest.mark.xdist_group("trio")),
        _Test("one-1", pytest.mark.xdist_group("one")),
        _Test("trio-3", pytest.mark.xdist_group("trio")),
        _Test("plain-2"),
    ) == [
        "trio-1",
        "trio-2",
        "trio-3",
        "pair-1",
        "pair-2",
        "plain-1",
        "one-1",
        "plain-2",
    ]


def test_a_worker_of_a_loadgroup_run_starts_slow_tests_first(request):
    """On an xdist worker of a run under `--dist loadgroup`, the worker puts its collection in
    `_start_order`, and the `addopts` of the repository's `pyproject.toml` has xdist hand out the
    units in that order instead of sorting them by their count of tests."""
    config = request.config
    if (
        not hasattr(config, "workerinput")
        or config.known_args_namespace.dist != "loadgroup"
    ):
        pytest.skip("checks an xdist worker of a run under --dist loadgroup")
    assert config.pluginmanager.has_plugin("lore_slow_tests_first")
    with (Path(__file__).resolve().parents[2] / "pyproject.toml").open("rb") as file:
        addopts = tomllib.load(file)["tool"]["pytest"]["ini_options"]["addopts"]
    assert "--no-loadscope-reorder" in shlex.split(addopts)
