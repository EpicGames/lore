# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""`lore file unmergeable set|clear|auto|show` through the CLI."""

import os
import pytest
from error_types import INVALID_ARGUMENTS, ImproperArgumentsError
from lore_parsers import parse_jsonl, parse_status_json

from lore import Lore


def _reported(output: str) -> dict[str, tuple[bool, str]]:
    """Each file a `lore file unmergeable` command's JSON output reports, with whether it is
    unmergeable and what decided it."""
    return {
        entry["path"]: (entry["unmergeable"], entry["source"])
        for entry in parse_jsonl(output, "fileUnmergeable")
    }


def _shown(repo: Lore, paths: list[str], **kwargs) -> dict[str, tuple[bool, str]]:
    """Each file `show` reports for `paths`."""
    return _reported(repo.file_unmergeable("show", paths, json=True, **kwargs))


def _decided(repo: Lore, verb: str, paths: list[str], **kwargs) -> dict[str, tuple[bool, str]]:
    """Each file `verb` gives a decision for `paths`, with the state it leaves."""
    return _reported(repo.file_unmergeable(verb, paths, json=True, **kwargs))


@pytest.mark.smoke
def test_decisions_stage_commit_and_show_in_another_instance(new_lore_repo):
    """`set` stages each file below a directory with its decision, which commits, pushes and shows
    in another instance as the file's own; `clear` and `auto` change it again, each verb reports the
    state it leaves, and `show` reports the extension list for a file left on auto."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push(
        "Initial commit",
        {"art/a.psd": "a\n", "docs/b.txt": "b\n", "docs/c.txt": "c\n"},
    )
    repo.repository_metadata_set(["unmergeable", "psd"])

    assert _shown(repo, ["art", "docs"]) == {
        "art/a.psd": (True, "extensionList"),
        "docs/b.txt": (False, "neither"),
        "docs/c.txt": (False, "neither"),
    }

    assert _decided(repo, "set", ["docs"], offline=True) == {
        "docs/b.txt": (True, "file"),
        "docs/c.txt": (True, "file"),
    }
    assert _decided(repo, "set", ["docs/b.txt"], offline=True) == {"docs/b.txt": (True, "file")}
    listed = {
        entry["path"]: (entry["action"], entry.get("flagStaged"))
        for entry in parse_status_json(repo.status(json=True, offline=True))
    }
    assert {path: listed.get(path) for path in ("docs/b.txt", "docs/c.txt")} == {
        "docs/b.txt": ("keep", True),
        "docs/c.txt": ("keep", True),
    }

    repo.commit("Decide", offline=True)
    repo.push()

    other = repo.clone()
    assert _shown(other, ["docs"]) == {
        "docs/b.txt": (True, "file"),
        "docs/c.txt": (True, "file"),
    }

    assert _decided(other, "clear", ["art/a.psd"], offline=True) == {"art/a.psd": (False, "file")}
    assert _shown(other, ["art/a.psd"]) == {"art/a.psd": (False, "file")}
    assert _decided(other, "auto", ["art/a.psd"]) == {"art/a.psd": (True, "extensionList")}
    assert _shown(other, ["art/a.psd"]) == {"art/a.psd": (True, "extensionList")}


@pytest.mark.smoke
def test_the_output_names_the_source_in_words(new_lore_repo):
    """The plain output of `set` and of `show` names the file's own decision as its source."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Initial commit", {"a.txt": "a\n"})
    for verb in ("set", "show"):
        output = repo.file_unmergeable(verb, ["a.txt"], offline=True)
        assert "a.txt: unmergeable, by the file's own decision" in output, verb


@pytest.mark.smoke
def test_a_targets_file_names_the_paths(new_lore_repo, scratch_dir):
    """`set` and `show` take their paths from a targets file, and leave the files it doesn't list
    as they are."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Initial commit", {"a.txt": "a\n", "b.txt": "b\n", "c.txt": "c\n"})
    targets = scratch_dir("targets", create=True) / "paths.txt"
    targets.write_text("\n".join(os.path.relpath(os.path.join(repo.path, name), targets.parent) for name in ("a.txt", "b.txt")) + "\n")

    for verb in ("set", "show"):
        output = repo.file_unmergeable(verb, targets=str(targets), json=True, offline=True)
        assert _reported(output) == {"a.txt": (True, "file"), "b.txt": (True, "file")}, verb
    assert _shown(repo, ["c.txt"], offline=True) == {"c.txt": (False, "neither")}


@pytest.mark.smoke
def test_a_path_the_staged_revision_lacks_is_refused(new_lore_repo):
    """A path the staged revision doesn't hold fails with invalid arguments and stages nothing, even
    beside one it holds."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Initial commit", {"a.txt": "a\n"})
    with pytest.raises(ImproperArgumentsError) as refused:
        repo.file_unmergeable("set", ["a.txt", "missing.txt"], offline=True)
    assert refused.value.returncode == INVALID_ARGUMENTS
    assert _shown(repo, ["a.txt"], offline=True) == {"a.txt": (False, "neither")}
