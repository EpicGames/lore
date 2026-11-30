# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import pytest
from error_types import NotSupportedError
from link_helpers import (
    DEFAULT_LINK_MOUNT,
    DEFAULT_PARENT_FILE,
    add_a_link,
    make_repo,
)
from test_utils import status_by_path

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)


@pytest.mark.smoke
def test_link_obliterate_inside_a_link_is_refused(new_lore_repo):
    """`nested` links a third repository into the linked one, so a path through it crosses two
    links."""
    parent_repo = make_repo(new_lore_repo, {DEFAULT_PARENT_FILE: "baseline\n"})
    link_repo = make_repo(new_lore_repo, {"linked.txt": "linked content\n"})
    nested_repo = make_repo(new_lore_repo, {"nested.txt": "nested content\n"})
    add_a_link(link_repo, nested_repo, link_path="nested")
    add_a_link(parent_repo, link_repo, link_path=DEFAULT_LINK_MOUNT)
    linked = f"{DEFAULT_LINK_MOUNT}/linked.txt"
    nested = f"{DEFAULT_LINK_MOUNT}/nested/nested.txt"
    files = {
        DEFAULT_PARENT_FILE: "baseline\n",
        linked: "linked content\n",
        nested: "nested content\n",
    }
    status = status_by_path(parent_repo)

    for path in [linked, nested]:
        with pytest.raises(NotSupportedError):
            parent_repo.file_obliterate(path=path)

    assert parent_repo.read_files() == files
    assert status_by_path(parent_repo) == status
    assert parent_repo.clone().read_files() == files
