# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import re

import pytest
from link_helpers import (
    DEFAULT_LINK_MOUNT,
    DEFAULT_PARENT_FILE,
    linked_from,
    make_parent_with_link,
)
from lore_parsers import parse_jsonl
from test_utils import current_revision

from lore import Lore

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)


@pytest.mark.smoke
def test_file_info_measures_a_tracked_file_the_ignore_file_names_below_a_link(
    new_lore_repo,
):
    """`lore file info --local` of a directory holding a link mount measures a
    file the linked revision holds that the parent's `.loreignore` names, and
    leaves out an untracked file beside it that the rule names.
    """
    parent_repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path="vendor/lib",
        link_files={"debug.log": "x" * 100, "keep.txt": "y" * 10},
    )
    parent_repo.write_commit_push("Ignore logs", {".loreignore": "*.log\n"})
    parent_repo.write_files({"vendor/lib/new.log": "z" * 1000})

    output = parent_repo.run(["file", "info", "vendor", "--local"])

    assert re.search(r"Local size: +110\n", output), output


LINKED_FILE = f"{DEFAULT_LINK_MOUNT}/linked.txt"


COMPARED = ("isFile", "size", "mode", "context", "hash", "flagModified")


@pytest.mark.smoke
def test_file_info_of_a_linked_file_reports_the_linked_node_and_link(new_lore_repo):
    """`lore file info` of a file inside a link reports the linked file, its
    metadata rather than the parent's, and the link it comes from.
    """
    link_repo: Lore = new_lore_repo()
    link_repo.write_files({"linked.txt": "linked content, longer than the parent's\n"})
    link_repo.stage("linked.txt")
    link_repo.file_metadata_set("linked.txt", ["owner", "link"])
    link_repo.commit("Linked file")
    link_repo.push()
    parent_repo: Lore = new_lore_repo()
    parent_repo.write_files({DEFAULT_PARENT_FILE: "baseline\n"})
    parent_repo.stage(DEFAULT_PARENT_FILE)
    parent_repo.file_metadata_set(DEFAULT_PARENT_FILE, ["owner", "parent"])
    parent_repo.link_add(DEFAULT_LINK_MOUNT, link_repo.get_id(), "/")
    parent_repo.commit("Parent file and link")
    parent_repo.push()
    [expected] = parse_jsonl(link_repo.file_info("linked.txt", json=True), "fileInfo")

    text = parent_repo.run(["file", "info", LINKED_FILE])
    output = parent_repo.file_info(LINKED_FILE, json=True)

    assert f"Linked from: {linked_from(link_repo)}\n" in text, text
    [info] = parse_jsonl(output, "fileInfo")
    assert info["path"] == LINKED_FILE
    assert {key: info[key] for key in COMPARED} == {
        key: expected[key] for key in COMPARED
    }
    assert (info["linkPath"], info["linkRepository"], info["linkRevision"]) == (
        DEFAULT_LINK_MOUNT,
        link_repo.get_id(),
        current_revision(link_repo),
    )
    metadata = parse_jsonl(output, "metadata")
    assert {event["key"]: event["value"]["data"] for event in metadata} == {
        "owner": "link"
    }
