# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import os

import pytest
from error_types import NotSupportedError
from link_helpers import (
    DEFAULT_LINK_MOUNT,
    DEFAULT_PARENT_FILE,
    LINKS_TO_ONE_REPOSITORY,
    MAX_LINK_DEPTH,
    build_link_chain,
    build_nested_link_repos_at,
    committed_link_pin,
    link_pin,
    links_to_one_repository,
    make_parent_with_link,
    push_revision,
    update_link,
)
from test_utils import (
    has_staged_anchor,
    link_entries,
    pins_by_link_path,
    read_text,
    status_by_path,
)

from lore import Lore

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)


@pytest.mark.smoke
def test_link_dirty_inside_a_link_mounted_from_a_subfolder(new_lore_repo):
    parent_repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_files={
            "mounted/linked.txt": "linked\n",
            "mounted/doomed.txt": "doomed\n",
            "mounted/other.txt": "other\n",
            "mounted/subdir/kept.txt": "kept\n",
            "outside.txt": "outside\n",
        },
        source_path="/mounted",
    )
    modified = f"{DEFAULT_LINK_MOUNT}/linked.txt"
    added = f"{DEFAULT_LINK_MOUNT}/added.txt"
    deleted = f"{DEFAULT_LINK_MOUNT}/doomed.txt"
    recursed = f"{DEFAULT_LINK_MOUNT}/other.txt"
    nested = f"{DEFAULT_LINK_MOUNT}/subdir/nested.txt"
    new_dir = f"{DEFAULT_LINK_MOUNT}/fresh"
    in_new_dir = f"{new_dir}/nested.txt"
    added_paths = {added, nested, new_dir, in_new_dir}

    with pytest.raises(NotSupportedError):
        parent_repo.dirty_move(modified, added)
    with pytest.raises(NotSupportedError):
        parent_repo.dirty_copy(DEFAULT_PARENT_FILE, added)
    with pytest.raises(NotSupportedError):
        parent_repo.dirty_copy(DEFAULT_PARENT_FILE, in_new_dir)

    parent_repo.write_files(
        {modified: "edited through the mount\n"}
        | dict.fromkeys([added, nested, in_new_dir], "added through the mount\n")
    )
    parent_repo.remove_file(deleted)
    parent_repo.dirty([modified, added, nested, in_new_dir, deleted])

    entries = status_by_path(parent_repo)
    assert entries.keys() == {modified, deleted} | added_paths, (
        f"Expected every dirtied path below its own parent without a scan, got: {entries}"
    )
    assert all(entry.get("flagDirty") is True for entry in entries.values())
    assert all(entries[path].get("action") == "add" for path in added_paths)
    assert entries[deleted].get("action") == "delete"

    parent_repo.write_files({recursed: "edited, then the mount dirtied\n"})
    parent_repo.dirty(DEFAULT_LINK_MOUNT)
    assert recursed in status_by_path(parent_repo), (
        "Expected dirtying the mount to recurse into the linked tree"
    )

    parent_repo.stage(DEFAULT_LINK_MOUNT)
    staged = status_by_path(parent_repo)
    assert all(
        staged.get(path, {}).get("flagStaged") is True
        for path in {modified, deleted, recursed} | added_paths
    ), f"Expected staging the mount to pick up the dirty files, got: {staged}"


@pytest.mark.smoke
def test_link_dirty_of_a_removed_file_a_directory_only_rule_names(new_lore_repo):
    """Marking a file below a mount, removed from the working tree, marks its
    removal where a directory-only rule such as `Intermediate/` names it: the path
    is asked about as the file the linked tree holds there.
    """
    parent_repo, _link_repo = make_parent_with_link(
        new_lore_repo, link_files={"src/Intermediate": "file\n"}
    )
    removed = f"{DEFAULT_LINK_MOUNT}/src/Intermediate"
    parent_repo.write_files({parent_repo.ignore_file(): "Intermediate/\n"})
    parent_repo.remove_file(removed)
    parent_repo.dirty(removed)

    entries = status_by_path(parent_repo)
    assert entries.get(removed, {}).get("action") == "delete", (
        f"Expected the removal of {removed} marked, got: {entries}"
    )


@pytest.mark.smoke
def test_link_dirty_inside_the_deepest_nested_link(new_lore_repo):
    parent_repo, deepest_mount = build_link_chain(new_lore_repo, MAX_LINK_DEPTH)
    edited = f"{deepest_mount}/a.txt"
    untouched = f"{deepest_mount}/b.txt"

    parent_repo.write_files(
        {
            edited: "edited through the nested mount\n",
            DEFAULT_PARENT_FILE: "parent edit\n",
        }
    )
    parent_repo.dirty([edited, untouched])
    assert status_by_path(parent_repo, check_dirty=True).keys() == {edited}
    assert status_by_path(parent_repo).keys() == {edited}, (
        "Expected the marker check-dirty cleared in the deepest link to stay cleared"
    )

    parent_repo.stage(DEFAULT_PARENT_FILE)
    parent_repo.commit("Parent edit only")
    parent_repo.push()
    entries = status_by_path(parent_repo)
    assert entries.keys() == {edited}, (
        f"Expected the marker in the deepest link carried across the commit, got: {entries}"
    )
    assert entries[edited].get("flagDirty") is True

    parent_repo.stage("l1")
    assert status_by_path(parent_repo)[edited].get("flagStaged") is True, (
        "Expected staging the outermost mount to reach the deepest link"
    )


@pytest.mark.smoke
def test_link_dirty_markers_survive_a_commit_and_a_branch_switch(new_lore_repo):
    parent_repo, link_repo = make_parent_with_link(
        new_lore_repo, link_files={"a.txt": "a\n", "b.txt": "b\n"}
    )
    committed_pin = link_pin(parent_repo, link_repo.get_id())
    linked_files = [f"{DEFAULT_LINK_MOUNT}/a.txt", f"{DEFAULT_LINK_MOUNT}/b.txt"]

    parent_repo.write_files(
        dict.fromkeys(linked_files, "edited through the mount\n")
        | {DEFAULT_PARENT_FILE: "parent edit\n"}
    )
    parent_repo.dirty(linked_files)
    parent_repo.stage(DEFAULT_PARENT_FILE)
    parent_repo.commit("Parent edit only")
    parent_repo.push()

    assert committed_link_pin(parent_repo, link_repo.get_id()) == committed_pin, (
        "A commit must leave the pin of a link holding only dirty markers at "
        "its committed revision"
    )
    assert sorted(status_by_path(parent_repo)) == linked_files, (
        "Expected the dirty markers inside the link carried across the commit"
    )

    parent_repo.branch_create("feature")
    parent_repo.branch_switch("main")
    entries = status_by_path(parent_repo)
    assert sorted(entries) == linked_files, (
        f"Expected the dirty markers carried across a branch switch, got: {entries}"
    )
    assert all(entry.get("flagDirty") is True for entry in entries.values())

    parent_repo.stage(DEFAULT_LINK_MOUNT.split("/")[0])
    staged = status_by_path(parent_repo)
    assert all(staged[path].get("flagStaged") is True for path in linked_files), (
        f"Expected staging the directory above the mount to stage them, got: {staged}"
    )


@pytest.mark.smoke
@pytest.mark.parametrize("nested", [False, True])
def test_link_commit_of_a_directory_replacing_a_file_marked_deleted(new_lore_repo, nested):
    """A file in a link, or in a link inside a link, replaced by a directory, marked dirty and the
    directory staged, commits as the directory alone, after which status is clean: the linked
    repository's revision holds one node at the name, which an instance of that repository syncs
    as a directory."""
    if nested:
        parent_repo, _, linked_repo, _, mount = build_nested_link_repos_at(
            new_lore_repo, "vendor/b", "inner/c"
        )
        name = "c-data/inner.txt"
    else:
        parent_repo, linked_repo = make_parent_with_link(
            new_lore_repo, link_files={"replaced.txt": "file\n"}
        )
        mount, name = DEFAULT_LINK_MOUNT, "replaced.txt"
    replaced = f"{mount}/{name}"

    parent_repo.remove_file(replaced)
    parent_repo.make_dirs(replaced)
    parent_repo.write_files({f"{replaced}/x.txt": b"below\n"})
    parent_repo.dirty(replaced)
    parent_repo.stage(replaced)
    parent_repo.commit("Replaced by a directory", non_interactive=True)
    parent_repo.push()
    status = status_by_path(parent_repo)
    assert status == {}, f"status is clean after the commit, got {status}"

    linked_repo.sync()
    assert os.path.isdir(os.path.join(linked_repo.path, name))
    with open(os.path.join(linked_repo.path, name, "x.txt"), "rb") as held:
        assert held.read() == b"below\n"


@pytest.mark.smoke
@pytest.mark.parametrize("staged_link_change", ["add", "pin update"])
def test_link_commit_of_a_staged_link_pins_its_staged_revision_past_dirty_markers(
    new_lore_repo, staged_link_change
):
    parent_repo, link_repo = make_parent_with_link(
        new_lore_repo, link_files={"a.txt": "a\n"}, commit=False
    )
    linked_file = f"{DEFAULT_LINK_MOUNT}/a.txt"
    if staged_link_change == "pin update":
        parent_repo.commit("Add link")
        pin = push_revision(link_repo, "v2", {"b.txt": "b\n"})
        parent_repo.link_update(DEFAULT_LINK_MOUNT, pin=pin)
    staged_pin = link_repo.branch_info().local_latest

    parent_repo.write_files({linked_file: "edited through the mount\n"})
    parent_repo.dirty(linked_file)
    parent_repo.commit("Commit the staged link")
    parent_repo.push()

    assert committed_link_pin(parent_repo, link_repo.get_id()) == staged_pin
    entries = status_by_path(parent_repo)
    assert entries.keys() == {linked_file}, (
        f"Expected the unstaged linked edit to remain, got: {entries}"
    )
    assert entries[linked_file].get("flagDirty") is True
    assert entries[linked_file].get("flagStaged") is False


@pytest.mark.smoke
def test_link_check_dirty_persists_verified_markers_inside_a_link(new_lore_repo):
    parent_repo, link_repo = make_parent_with_link(
        new_lore_repo, link_files={"a.txt": "a\n", "b.txt": "b\n"}
    )
    committed_pin = link_pin(parent_repo, link_repo.get_id())
    edited = f"{DEFAULT_LINK_MOUNT}/a.txt"
    untouched = f"{DEFAULT_LINK_MOUNT}/b.txt"

    parent_repo.write_files({edited: "edited through the mount\n"})
    parent_repo.dirty([edited, untouched])

    assert status_by_path(parent_repo, check_dirty=True).keys() == {edited}
    assert status_by_path(parent_repo).keys() == {edited}, (
        "Expected the marker check-dirty cleared inside the link to stay cleared"
    )

    parent_repo.write_files({edited: "a\n"})
    parent_repo.status(json=True, check_dirty=True)

    assert link_pin(parent_repo, link_repo.get_id()) == committed_pin, (
        "Expected the link pin restored to the committed revision once no marker remains"
    )
    assert status_by_path(parent_repo) == {}


@pytest.mark.smoke
def test_link_dirty_check_dirty_clears_matching_markers_and_then_restores_the_pin(
    new_lore_repo,
):
    """`dirty --check-dirty` of a linked file matching its modified-time record clears its
    mark: the link stays pinned apart while another marker remains, and with the last marker
    gone, the committed pin is restored."""
    parent_repo, link_repo = make_parent_with_link(
        new_lore_repo, link_files={"a.txt": "a\n", "b.txt": "b\n"}
    )
    committed_pin = link_pin(parent_repo, link_repo.get_id())
    first, second = f"{DEFAULT_LINK_MOUNT}/a.txt", f"{DEFAULT_LINK_MOUNT}/b.txt"
    parent_repo.dirty([first, second])
    assert status_by_path(parent_repo).keys() == {first, second}

    parent_repo.check_dirty(first)
    assert link_pin(parent_repo, link_repo.get_id()) != committed_pin, (
        "Expected the link pinned apart while a marker remains"
    )
    assert status_by_path(parent_repo).keys() == {second}

    parent_repo.check_dirty(second)
    assert link_pin(parent_repo, link_repo.get_id()) == committed_pin, (
        "Expected the link pin restored to the committed revision once no marker remains"
    )
    assert status_by_path(parent_repo) == {}


@pytest.mark.smoke
def test_link_switch_drops_the_dirty_marker_of_a_linked_file_it_restores(
    new_lore_repo,
):
    """A switch to a branch pinning the link elsewhere restores a linked file
    marked as deleted, and leaves no marker on it."""
    parent_repo, link_repo = make_parent_with_link(
        new_lore_repo, link_files={"a.txt": "a\n"}
    )
    linked_file = f"{DEFAULT_LINK_MOUNT}/a.txt"
    parent_repo.branch_create("feature")
    pin = push_revision(link_repo, "v2", {"a.txt": "a2\n"})
    update_link(parent_repo, DEFAULT_LINK_MOUNT, pin=pin)
    parent_repo.branch_switch("main")

    parent_repo.remove_file(linked_file)
    parent_repo.dirty(linked_file)
    assert status_by_path(parent_repo).keys() == {linked_file}, (
        "setup: the deleted linked file must be marked"
    )

    parent_repo.branch_switch("feature")

    assert read_text(parent_repo, linked_file) == "a2\n", (
        "the switch must restore the linked file"
    )
    assert status_by_path(parent_repo) == {}, (
        "the restored linked file must stay unmarked"
    )


def files_inside_links(new_lore_repo, layout: str) -> tuple[Lore, list[str], str]:
    """A parent linking a repository, a link inside it where `layout` is "nested", or one
    repository at two mounts nested in two others where it is "one-repository". Returns the
    parent, a committed file inside each innermost link, or two inside the one link, and a
    committed file of the parent."""
    if layout == "nested":
        repo, _, _, outer, inner = build_nested_link_repos_at(
            new_lore_repo, "dir/outer", "inner"
        )
        return repo, [f"{inner}/c-data/inner.txt", f"{outer}/b-root.txt"], "a-root.txt"
    if layout == "one-repository":
        repo, _, _ = links_to_one_repository(new_lore_repo, "nested")
        return (
            repo,
            [f"{mount}/d.txt" for mount in LINKS_TO_ONE_REPOSITORY["nested"]],
            "a.txt",
        )
    repo, _ = make_parent_with_link(
        new_lore_repo, "dir/linked", {"file1.txt": "one\n", "file2.txt": "two\n"}
    )
    return repo, ["dir/linked/file1.txt", "dir/linked/file2.txt"], DEFAULT_PARENT_FILE


def mark_edited(repo: Lore, paths: list[str]) -> dict[str, str]:
    """Edits each of `paths` and marks it dirty, and returns the edits."""
    edits = {path: f"{path} edit\n" for path in paths}
    repo.write_files(edits)
    repo.dirty(paths)
    return edits


def covers(path: str, file: str) -> bool:
    return path == "." or file.startswith(f"{path}/")


def assert_links_settled(repo: Lore, committed: dict[str, str], kept: set[str]):
    """Every link holding none of the files `kept` marked pins its committed revision."""
    pins = pins_by_link_path(repo)
    settled = {
        link
        for link in committed
        if not any(file.startswith(f"{link}/") for file in kept)
    }
    assert {link: pins[link] for link in settled} == {
        link: committed[link] for link in settled
    }


@pytest.mark.smoke
@pytest.mark.parametrize("layout", ["nested", "one-repository"])
def test_link_reset_clears_the_dirty_marker_of_a_file_inside_a_link(
    new_lore_repo, layout
):
    """`reset` of a file marked dirty inside a link restores it and drops its marker, keeping the
    marker of the other file, in a link inside a link and in another mount exposing the same
    folder of the repository, and `reset` of the root then restores that one too, returning every
    link to its committed pin and leaving no staged state."""
    repo, (first, second), _ = files_inside_links(new_lore_repo, layout)
    committed = pins_by_link_path(repo)
    files = repo.read_files()
    edits = mark_edited(repo, [first, second])

    repo.reset(first)

    assert repo.read_files() == {**files, second: edits[second]}
    status = status_by_path(repo)
    assert status.keys() == {second}
    assert status[second]["flagDirty"] and not status[second]["flagStaged"]
    assert_links_settled(repo, committed, {second})

    repo.reset(".")

    assert repo.read_files() == files
    assert status_by_path(repo) == {}
    assert pins_by_link_path(repo) == committed
    assert not has_staged_anchor(repo)


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("layout", "path"),
    [
        ("link", "dir"),
        ("nested", "dir/outer"),
        ("one-repository", "vendor"),
    ],
)
def test_link_reset_of_a_directory_clears_the_dirty_markers_inside_links(
    new_lore_repo, layout, path
):
    """A dry run of `reset` of a mount or of a directory above it changes no file, marker or pin;
    the reset restores the files marked dirty below it inside links and drops their markers,
    returning each link left with none to its committed pin, and keeps the markers outside it, in
    the parent too."""
    repo, inside, parent_file = files_inside_links(new_lore_repo, layout)
    committed = pins_by_link_path(repo)
    files = repo.read_files()
    edits = mark_edited(repo, [*inside, parent_file])
    marked = (repo.read_files(), status_by_path(repo), link_entries(repo))

    repo.reset(path, dry_run=True)

    assert (repo.read_files(), status_by_path(repo), link_entries(repo)) == marked

    repo.reset(path)

    kept = {file for file in edits if not covers(path, file)}
    assert repo.read_files() == {**files, **{file: edits[file] for file in kept}}
    assert status_by_path(repo).keys() == kept
    assert_links_settled(repo, committed, kept)
    assert has_staged_anchor(repo) == bool(kept)


@pytest.mark.smoke
def test_link_reset_last_merged_clears_the_dirty_markers_inside_a_link(new_lore_repo):
    """`reset --last-merged-from` of a directory holding a mount restores the files marked dirty
    inside the link and returns the link to its pin, keeping a marker outside the path."""
    repo, _ = make_parent_with_link(
        new_lore_repo,
        "dir/linked",
        {"file1.txt": "one\n"},
        {"parent.txt": "parent\n", "other.txt": "other\n"},
    )
    repo.branch_create("feature")
    repo.write_commit_push("Edit on feature", {"parent.txt": "feature\n"})
    repo.branch_switch("main")
    repo.write_commit_push("Edit on main", {"other.txt": "main\n"})
    repo.branch_switch("feature")
    repo.branch_merge("main")
    committed = pins_by_link_path(repo)
    files = repo.read_files()
    mark_edited(repo, ["dir/linked/file1.txt", "parent.txt"])

    repo.reset("dir", last_merged_from="main")

    assert repo.read_files() == {**files, "parent.txt": "parent.txt edit\n"}
    assert status_by_path(repo).keys() == {"parent.txt"}
    assert pins_by_link_path(repo) == committed
