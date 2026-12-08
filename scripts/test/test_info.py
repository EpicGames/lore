# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import logging
import os

import pytest

from lore import Lore
from lore_parsers import parse_jsonl

logger = logging.getLogger(__name__)


@pytest.mark.smoke
def test_info(new_lore_repo):
    repo: Lore = new_lore_repo("Info")

    # Generate some files
    text_file = "path/to/file.txt"
    another_file = "another/path.txt"

    repo.make_dirs(os.path.dirname(text_file))
    with repo.open_file(text_file, "w+b") as output_file:
        output_file.write(os.urandom(1000))

    repo.make_dirs(os.path.dirname(another_file))
    with repo.open_file(another_file, "w+") as output_file:
        output_file.writelines(["One line\n", "Another line\n", "Third line\n"])

    # Stage the files
    repo.stage([text_file, another_file], offline=True)
    repo.commit(offline=True)

    # Describe
    files = repo.file_info([text_file, another_file], offline=True)

    file_paths = [file.path for file in files]

    assert text_file in file_paths, "Missing file in info output"
    assert another_file in file_paths, "Missing file in info output"

    with repo.open_file(text_file, "w+b") as output_file:
        output_file.write(os.urandom(1000))

    repo.remove_file(another_file)

    # Describe
    files = repo.file_info([text_file, another_file], offline=True, local=True)

    assert len(files) == 2, "Unexpected number of files in output"

    file = [file for file in files if text_file in file.path][0]
    assert file.status == "Modified", "Missing file status in info output"

    file = [file for file in files if another_file in file.path][0]
    assert file.status == "Deleted", "Missing file status in info output"


@pytest.mark.smoke
def test_info_local_size_counts_the_whole_working_tree_below_a_directory(new_lore_repo):
    """The local size of a directory is what the working tree holds under it, down every
    subdirectory and including a file the revision does not track."""
    repo: Lore = new_lore_repo("InfoLocalSize")

    repo.write_files(
        {"tree/tracked.txt": "a" * 100, "tree/inner/tracked.txt": "b" * 50},
    )
    repo.stage(scan=True, offline=True)
    repo.commit("Add the tree", offline=True)
    repo.write_files({"tree/untracked.txt": "c" * 25})

    output = repo.file_info("tree", local=True, json=True, offline=True)
    described = [
        event for event in parse_jsonl(output, "fileInfo") if event["path"] == "tree"
    ]

    assert len(described) == 1, f"Expected one entry for the directory, got {described}"
    assert described[0]["localSize"] == 175, described[0]


@pytest.mark.smoke
def test_revision_info_delta_move_carries_the_source_path(new_lore_repo):
    """The delta entry for a moved file must name the path it moved from. The
    entry reports the node at its new path, so without the source path a
    consumer reads the move as an add."""
    repo: Lore = new_lore_repo("InfoMove")

    original_path = "original-file.txt"
    moved_path = "renamed-file.txt"

    with repo.open_file(original_path, "w+") as output_file:
        output_file.write("Initial content\n")
    repo.stage(scan=True, offline=True)
    repo.commit("Add the file", offline=True)

    repo.move(original_path, moved_path)
    repo.file_stage_move(original_path, moved_path, offline=True)
    repo.commit("Move the file", offline=True)

    output = repo.revision_info(delta=True, json=True, offline=True)
    deltas = parse_jsonl(output, "revisionInfoDelta")
    moved = [delta for delta in deltas if delta["path"] == moved_path]

    assert len(moved) == 1, f"Expected exactly one delta at {moved_path}, got {deltas}"
    assert moved[0]["action"] == "move", (
        f"The delta at {moved_path} should be a move, got {moved[0]}"
    )
    assert moved[0]["fromPath"] == original_path, (
        f"The move should report fromPath={original_path!r}, got {moved[0]}"
    )

    # Called through `run` because `revision_info` parses its output
    # into a RevisionInfo, which drops the delta lines.
    output = repo.run(["revision", "info", "--delta"], offline=True)
    lines = [" ".join(line.split()) for line in output.splitlines()]
    assert f"V {original_path} -> {moved_path}" in lines, (
        f"Revision info did not print the move source path, got:\n{output}"
    )


@pytest.mark.own_vfs("links a repository, which a virtual clone does not hold")
@pytest.mark.smoke
def test_revision_info_reads_another_repository_by_its_id(new_lore_repo):
    """`--repository-id` reads a revision of a linked repository through the
    instance that links it. With no revision it reads the latest revision of
    that repository's default branch, a number naming no branch is taken on
    that branch, and delta paths print as that repository holds them, not
    against the working directory."""
    outer: Lore = new_lore_repo("InfoRepositoryOuter")
    linked: Lore = new_lore_repo("InfoRepositoryLinked")

    source = "shared/one.txt"
    linked.write_commit_push("First", {source: ["alpha\n"]})
    first = linked.revision_info().signature
    linked.write_commit_push("Second", {source: ["bravo\n"]})
    second = linked.revision_info().signature

    outer.link_add("vendor", linked.get_id(), "shared")
    outer.commit("Link the shared repository")
    outer.push()

    in_mount = os.path.join(outer.path, "vendor")
    reported = parse_jsonl(
        outer.run(
            ["revision", "info", "--repository-id", linked.get_id()],
            cwd=in_mount,
            json=True,
        ),
        "revisionInfo",
    )
    assert [(entry["repository"], entry["revision"]) for entry in reported] == [
        (linked.get_id(), second)
    ], f"no revision reads the default branch latest: {reported}"

    reported = parse_jsonl(
        outer.run(
            ["revision", "info", "@1", "--repository-id", linked.get_id()],
            json=True,
        ),
        "revisionInfo",
    )
    assert [entry["revision"] for entry in reported] == [first], reported

    default_branch = linked.revision_info().branch
    reported = parse_jsonl(
        outer.run(
            [
                "revision",
                "info",
                f"{default_branch}@2",
                "--repository-id",
                linked.get_id(),
            ],
            json=True,
        ),
        "revisionInfo",
    )
    assert [entry["revision"] for entry in reported] == [second], (
        f"a branch named in the linked repository resolves there: {reported}"
    )

    output = outer.run(
        ["revision", "info", "--delta", "--repository-id", linked.get_id()],
        cwd=in_mount,
    )
    lines = [" ".join(line.split()) for line in output.splitlines()]
    assert f"M {source}" in lines, (
        f"the delta path prints as the linked repository holds it:\n{output}"
    )
