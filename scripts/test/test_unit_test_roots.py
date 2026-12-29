# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Tests for the check of `scripts/unit-test-roots/generate.py`, run against scratch crates, and for
the arguments of `scripts/unit-test-roots/sweep.py`."""

import importlib.util
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

SCRIPTS = Path(__file__).resolve().parents[1] / "unit-test-roots"


def _script(name: str):
    """`scripts/unit-test-roots/<name>.py` as a module, which runs nothing on import."""
    spec = importlib.util.spec_from_file_location(
        f"unit_test_roots_{name}", SCRIPTS / f"{name}.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


GENERATE = _script("generate")
TEST_FILE = "#[test]\nfn passes() {}\n"


def _check(scratch_dir, roots: dict[str, str], files: dict[str, str]) -> int:
    """Runs the check on a scratch crate whose `tests/unit/` holds `files` and the roots `roots`,
    each by its path in `tests/unit/`."""
    crate = scratch_dir("unit-test-roots-crate", create=True)
    unit = crate / "tests" / "unit"
    for name, text in {**files, **roots}.items():
        (unit / name).parent.mkdir(parents=True, exist_ok=True)
        (unit / name).write_text(text)
    table = SimpleNamespace(crate=crate, unit=unit)
    return GENERATE.check_roots(
        table, {str(unit / name): text for name, text in roots.items()}
    )


@pytest.mark.smoke
def test_a_file_declared_once_in_one_root_passes(scratch_dir):
    assert (
        _check(scratch_dir, {"main.rs": "mod child;\n"}, {"child.rs": TEST_FILE}) == 1
    )


@pytest.mark.smoke
def test_a_file_declared_twice_in_one_root_is_refused(scratch_dir):
    with pytest.raises(GENERATE.Refused):
        _check(
            scratch_dir,
            {"main.rs": 'mod child;\n#[path = "child.rs"]\nmod again;\n'},
            {"child.rs": TEST_FILE},
        )


@pytest.mark.smoke
def test_a_file_declared_in_two_roots_is_refused(scratch_dir):
    with pytest.raises(GENERATE.Refused):
        _check(
            scratch_dir,
            {"main.rs": "mod child;\n", "main_other.rs": "mod child;\n"},
            {"child.rs": TEST_FILE},
        )


@pytest.mark.smoke
def test_a_file_declared_in_no_root_is_refused(scratch_dir):
    with pytest.raises(GENERATE.Refused):
        _check(scratch_dir, {"main.rs": ""}, {"child.rs": TEST_FILE})


def _binary(name: str, root: str, modules: list[str]) -> dict:
    return {"name": name, "root": root, "modules": modules}


@pytest.mark.smoke
def test_a_table_whose_binaries_have_distinct_names_and_roots_passes(scratch_dir):
    table = GENERATE.Table(
        scratch_dir("unit-test-roots-table", create=True),
        {"binaries": [_binary("unit", "main.rs", ["a"]), _binary("unit_b", "main_b.rs", ["b"])]},
    )
    table.check_names()


@pytest.mark.smoke
@pytest.mark.parametrize(
    "second",
    [_binary("unit_b", "./main.rs", ["b"]), _binary("unit", "main_b.rs", ["b"])],
    ids=["same-root", "same-name"],
)
def test_a_table_whose_binaries_share_a_root_or_a_name_is_refused(scratch_dir, second):
    table = GENERATE.Table(
        scratch_dir("unit-test-roots-table", create=True),
        {"binaries": [_binary("unit", "main.rs", ["a"]), second]},
    )
    with pytest.raises(GENERATE.Refused):
        table.check_names()


def _manifest(other_targets: str) -> str:
    """A manifest with an entry the script writes, for `tests/unit/main_b.rs`, and the target
    tables `other_targets` after it."""
    return (
        '[package]\nname = "crate"\n\n'
        f'{GENERATE.BEGIN}\n[[test]]\nname = "unit_b"\npath = "tests/unit/main_b.rs"\n\n{GENERATE.END}\n\n'
        f"{other_targets}\n[lints]\n"
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "other_targets",
    [
        '[[test]]\nname = "standalone"\npath = "tests/standalone/main.rs"\n',
        "[[example]]\nname = \"walk\"\npath = 'examples/walk.rs'\n",
    ],
    ids=["test", "example"],
)
def test_targets_outside_tests_unit_pass(other_targets):
    """Targets whose files are outside `tests/unit/` pass, beside the entries the script writes."""
    GENERATE.check_other_targets(_manifest(other_targets))


@pytest.mark.smoke
@pytest.mark.parametrize(
    "other_targets",
    [
        '[[test]]\nname = "unit_b_copy"\npath = "tests/unit/main_b.rs"\n',
        "[[bin]]\nname = \"b\"\npath = './tests/unit/main_b.rs'\n",
    ],
    ids=["test", "bin"],
)
def test_a_target_outside_the_written_entries_that_runs_a_root_is_refused(other_targets):
    """A hand-written target that runs a root of `tests/unit/` again is refused."""
    with pytest.raises(GENERATE.Refused):
        GENERATE.check_other_targets(_manifest(other_targets))


@pytest.mark.smoke
def test_only_a_root_the_script_wrote_is_stale(scratch_dir):
    unit = scratch_dir("unit-test-roots-stale", create=True)
    (unit / "main_old.rs").write_text(f"//! {GENERATE.WRITTEN_BY} from `x.json`.\n")
    (unit / "main_selection.rs").write_text(TEST_FILE)
    (unit / "main_stage.rs").write_text(f"//! {GENERATE.WRITTEN_BY} from `x.json`.\n")
    roots = {str(unit / "main_stage.rs"): ""}
    assert GENERATE.stale_roots(unit, roots) == [unit / "main_old.rs"]


@pytest.mark.smoke
def test_a_sweep_of_a_crate_outside_the_repository_runs_nothing(
    monkeypatch, scratch_dir
):
    """The builds run in the script's repository, so the roots of a crate elsewhere aren't theirs."""
    pytest.importorskip("resource", reason="sweep.py runs on Unix")
    sweep = _script("sweep")
    crate = scratch_dir("unit-test-roots-sweep", create=True)
    started = []
    with monkeypatch.context() as patch:
        patch.setattr(
            subprocess,
            "run",
            lambda command, **_: started.append(command) or sys.exit(0),
        )
        patch.setattr(sys, "argv", ["sweep.py", str(crate), "table.json"])
        with pytest.raises(SystemExit):
            sweep.main()
    assert not started
