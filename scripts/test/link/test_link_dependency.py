# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import pytest
from error_types import NotSupportedError
from link_helpers import (
    DEFAULT_LINK_MOUNT,
    DEFAULT_LINKED_FILE,
    change_and_delete,
    dependency_listing,
    dependency_parent_files,
    link_added_on_branch_and_main_moved,
    make_parent_with_link,
    merge_main_into_feature,
    update_link,
)
from lore_parsers import parse_jsonl
from test_utils import working_tree_files

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)

LINK_FILES = {f"linked{index}.txt": f"linked {index}\n" for index in range(8)} | {
    "linked.txt": "linked\n"
}


@pytest.mark.smoke
def test_link_dependency_inside_a_link_is_refused(new_lore_repo):
    parent_repo, _link_repo = make_parent_with_link(
        new_lore_repo, parent_files=dependency_parent_files(), link_files=LINK_FILES
    )

    parent_repo.file_dependency_add("a.txt", "b.txt", offline=True)
    parent_repo.file_dependency_add("c.txt", DEFAULT_LINK_MOUNT, offline=True)
    expected = {
        "a.txt": {"b.txt"},
        "b.txt": {"<a.txt"},
        "c.txt": {DEFAULT_LINK_MOUNT},
        "d.txt": set(),
    }
    assert dependency_listing(parent_repo) == expected

    with pytest.raises(NotSupportedError):
        parent_repo.file_dependency_add(DEFAULT_LINKED_FILE, "d.txt", offline=True)
    with pytest.raises(NotSupportedError):
        parent_repo.file_dependency_add(
            "d.txt", ["c.txt", DEFAULT_LINKED_FILE], offline=True
        )
    with pytest.raises(NotSupportedError):
        parent_repo.file_dependency_remove(
            "a.txt", ["b.txt", DEFAULT_LINKED_FILE], offline=True
        )
    with pytest.raises(NotSupportedError):
        parent_repo.file_dependency_list(["a.txt", DEFAULT_LINKED_FILE], offline=True)

    assert dependency_listing(parent_repo) == expected


@pytest.mark.smoke
def test_link_dependency_root_file_inside_a_link_is_skipped(new_lore_repo):
    parent_repo, link_repo = make_parent_with_link(
        new_lore_repo, parent_files=dependency_parent_files(), link_files=LINK_FILES
    )
    parent_repo.file_dependency_add("a.txt", ["b.txt", "c.txt"], offline=True)
    parent_repo.write_commit_push("Add dependencies", {"marker.txt": "marker\n"})
    roots = ["a.txt", DEFAULT_LINKED_FILE]

    assert working_tree_files(parent_repo.clone(root_files=roots)) == [
        "a.txt",
        "b.txt",
        "c.txt",
    ]
    with pytest.raises(NotSupportedError):
        parent_repo.clone(root_files=[DEFAULT_LINKED_FILE])

    clone = parent_repo.clone()
    linked_deleted = [path for index, path in enumerate(LINK_FILES) if index % 2]
    change_and_delete(link_repo, LINK_FILES, linked_deleted)
    update_link(parent_repo, DEFAULT_LINK_MOUNT)
    change_and_delete(parent_repo, dependency_parent_files(), ["c.txt"])
    with pytest.raises(NotSupportedError):
        clone.sync(root_files=[DEFAULT_LINKED_FILE])
    clone.sync(root_files=roots)

    linked = {f"{DEFAULT_LINK_MOUNT}/{path}": text for path, text in LINK_FILES.items()}
    expected = dependency_parent_files() | {"a.txt": "changed\n", "b.txt": "changed\n"}
    del expected["c.txt"]
    assert {
        path: text for path, text in clone.read_files().items() if path != "marker.txt"
    } == expected | linked

    clone.write_files({path: "local\n" for path in [*expected, *linked]})
    clone.sync(root_files=roots, reset=True)
    assert {
        path: text for path, text in clone.read_files().items() if path != "marker.txt"
    } == {path: "local\n" for path in [*expected, *linked]} | {
        "a.txt": "changed\n",
        "b.txt": "changed\n",
    }


@pytest.mark.smoke
@pytest.mark.parametrize("merge_into", [False, True], ids=["merge", "merge into"])
def test_link_dependency_names_the_same_files_after_a_merge(new_lore_repo, merge_into):
    """A merge of a branch that adds a link merges the linked repository into its main branch, and a
    dependency between two files its branch adds names the same files there, though main gave their
    node IDs to files of its own."""
    parent_repo, link_repo = link_added_on_branch_and_main_moved(
        new_lore_repo, DEFAULT_LINK_MOUNT, None, {}, link_files=LINK_FILES
    )
    merge_main_into_feature(parent_repo)
    link_repo.branch_switch("feature-branch")
    link_repo.write_files({"app.txt": "app\n", "lib.txt": "lib\n"})
    link_repo.stage(scan=True)
    link_repo.file_dependency_add("app.txt", "lib.txt", tags=["x"])
    link_repo.commit("Add app and lib")
    link_repo.push()
    update_link(parent_repo, DEFAULT_LINK_MOUNT)
    link_repo.branch_switch("main")
    link_repo.write_commit_push(
        "Add others", {f"other{index}.txt": "other\n" for index in range(3)}
    )

    if merge_into:
        parent_repo.branch_merge_into("main", message="Merge feature")
    else:
        parent_repo.branch_switch("main")
        parent_repo.branch_merge_start("feature-branch", message="Merge feature")
        parent_repo.push()

    link_repo.sync()
    assert link_repo.revision_info().merge, "linked main takes a merge"
    for path, other, reverse in [
        ("app.txt", "lib.txt", False),
        ("lib.txt", "app.txt", True),
    ]:
        output = link_repo.file_dependency_list(path, reverse=reverse, json=True)
        (entry,) = parse_jsonl(output, "fileDependencyListEntry")
        assert (entry["path"], entry["tags"]) == (other, ["x"])
