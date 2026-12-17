# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import functools
import os
import re
import sys

import pytest
from error_types import CaseMismatch, LocalChanges, NotSupportedError
from link_helpers import (
    DEFAULT_LINK_MOUNT,
    DEFAULT_LINKED_CONTENT,
    DEFAULT_LINKED_FILE,
    DEFAULT_PARENT_FILE,
    assert_crr_clean,
    assert_mount_exposes,
    assert_nothing_staged,
    build_nested_link_repos_at,
    make_parent_with_link,
    make_repo,
    remount,
    replace_mount_with_a_file,
)
from lore_parsers import parse_status_json
from lore_server import allocate_free_port, generate_server_config, launch_lore_server
from test_branch_switch_reconnect import _force_kill_server
from test_local_reads_skip_connect import (
    LOCAL_READ_DEADLINE_S,
    _silent_endpoint,
    _timed,
)
from test_utils import (
    commit_unstaged_below_a_staged_deletion,
    get_unstage_counts,
    has_staged_anchor,
    link_entries,
    pins_by_link_path,
    read_text,
    registered_links,
    status_by_path,
    status_paths,
    unstaged_entries,
    working_tree_files,
)

from lore import Lore

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)


@pytest.mark.smoke
def test_link_staging(new_lore_repo):
    """Test comprehensive link staging scenarios including staging from within links,
    move operations within links, and cross-repository moves."""
    repo = make_repo(
        new_lore_repo, {"main-initial.txt": "Initial main repository content\n"}
    )
    link_repo = make_repo(
        new_lore_repo,
        {
            "root-file.txt": "Initial content of root file\n",
            "subdir/nested-file.txt": "Initial content of nested file\n",
            "subdir/another-file.txt": "Initial content of another file\n",
            "deep/path/deep-file.txt": "Initial content of deep file\n",
        },
    )

    # Setup Phase: Add Link to Main Repository
    link_path = "link/here"
    repo.link_add(link_path, link_repo.get_id(), "/")

    # Verify initial linked files are accessible
    linked_root_file = f"{link_path}/root-file.txt"
    linked_nested_file = f"{link_path}/subdir/nested-file.txt"
    linked_another_file = f"{link_path}/subdir/another-file.txt"
    linked_deep_file = f"{link_path}/deep/path/deep-file.txt"

    assert repo.compare_file(repo, linked_root_file), (
        "Root file should be accessible via link"
    )
    assert repo.compare_file(repo, linked_nested_file), (
        "Nested file should be accessible via link"
    )
    assert repo.compare_file(repo, linked_another_file), (
        "Another file should be accessible via link"
    )
    assert repo.compare_file(repo, linked_deep_file), (
        "Deep file should be accessible via link"
    )

    # Commit and push link setup
    repo.commit("Add link setup")
    repo.push()

    # Test Case 1: Stage Single File in Link Root

    # Modify file content
    repo.write_files({linked_root_file: "Modified content of root file\n"})

    # Stage by path
    repo.stage(linked_root_file)

    # Verify status shows file staged for commit
    status_output = repo.status()
    assert "Changes staged for commit" in status_output, (
        "Status should show staged changes"
    )
    assert "M " + linked_root_file in status_output, (
        f"Status should show modified file {linked_root_file}"
    )

    # Verify parent repository shows link as modified
    assert link_path in status_output, "Parent repository should show link as modified"

    # Test Case 2: Stage Single File in Link Subdirectory

    # Modify file content in subdirectory
    repo.write_files({linked_nested_file: "Modified content of nested file\n"})

    # Stage by path
    repo.stage(linked_nested_file)

    # Verify status shows file staged for commit
    status_output_2 = repo.status()
    assert "Changes staged for commit" in status_output_2, (
        "Status should show staged changes"
    )
    assert "M " + linked_nested_file in status_output_2, (
        f"Status should show modified file {linked_nested_file}"
    )

    # Verify parent repository shows link as modified
    assert link_path in status_output_2, (
        "Parent repository should show link as modified"
    )

    # Test Case 3: Stage Multiple Files in Link by Individual Paths

    linked_new_file = f"{link_path}/new-file.txt"
    repo.write_files(
        {
            linked_another_file: "Modified content of another file\n",
            linked_new_file: "Content of new file\n",
            linked_deep_file: "Modified content of deep file\n",
        }
    )

    # Stage files individually and verify progressive changes
    repo.stage(linked_another_file)
    status_after_3a = repo.status()
    assert "M " + linked_another_file in status_after_3a, (
        "Another file should be staged"
    )

    repo.stage(linked_new_file)
    status_after_3b = repo.status()
    assert "A " + linked_new_file in status_after_3b, (
        "New file should be staged as addition"
    )

    repo.stage(linked_deep_file)

    # Verify all files appear as staged in final status
    final_status_3 = repo.status()
    assert "M " + linked_another_file in final_status_3, "Another file should be staged"
    assert "A " + linked_new_file in final_status_3, "New file should be staged"
    assert "M " + linked_deep_file in final_status_3, "Deep file should be staged"

    # Test Case 4: Stage Files with Mixed Operations

    # First, commit current staged changes to reset for mixed operations test
    repo.commit("Commit previous test changes")

    # Perform mixed file operations
    # Modify existing file (root file was already modified in Test Case 1)
    repo.write_files({linked_root_file: "Second modification of root file\n"})

    # Add new file
    linked_added_file = f"{link_path}/subdir/added-file.txt"
    repo.write_files({linked_added_file: "Content of added file\n"})

    # Delete existing file (using the nested file)
    linked_deleted_file = linked_nested_file
    repo.remove_file(linked_deleted_file)

    # Stage each operation by path
    repo.stage(linked_root_file)
    repo.stage(linked_added_file)
    repo.stage(linked_deleted_file)

    # Verify status output shows correct operation flags
    status_mixed = repo.status()
    assert "M " + linked_root_file in status_mixed, (
        "Should show M for modified root file"
    )
    assert "A " + linked_added_file in status_mixed, "Should show A for added file"
    assert "D " + linked_deleted_file in status_mixed, "Should show D for deleted file"

    # Test Case 5: Commit and Verify State Serialization

    repo.commit("Stage files in link by path")

    assert_nothing_staged(repo, "Status should be clean after commit")

    # Push changes before cloning
    repo.push()

    # Test Case 6: Clone and Verify Persistence

    clone_repo = repo.clone()

    # Verify modified files have correct updated content
    clone_root_file = f"{link_path}/root-file.txt"
    assert clone_repo.file_exists(clone_root_file), (
        "Modified root file should exist in clone"
    )
    assert repo.compare_file(clone_repo, clone_root_file), (
        "Modified root file content should match"
    )

    # Verify new files exist with correct content
    clone_added_file = f"{link_path}/subdir/added-file.txt"
    assert clone_repo.file_exists(clone_added_file), "Added file should exist in clone"
    assert repo.compare_file(clone_repo, clone_added_file), (
        "Added file content should match"
    )

    # Verify deleted files are absent
    clone_deleted_file = f"{link_path}/subdir/nested-file.txt"
    assert not clone_repo.file_exists(clone_deleted_file), (
        "Deleted file should not exist in clone"
    )

    # Verify other files still exist and match
    clone_another_file = f"{link_path}/subdir/another-file.txt"
    clone_deep_file = f"{link_path}/deep/path/deep-file.txt"
    clone_new_file = f"{link_path}/new-file.txt"

    assert repo.compare_file(clone_repo, clone_another_file), (
        "Another file should match between repos"
    )
    assert repo.compare_file(clone_repo, clone_deep_file), (
        "Deep file should match between repos"
    )
    assert repo.compare_file(clone_repo, clone_new_file), (
        "New file should match between repos"
    )

    # Test Case 7: Sync and Verify Consistency

    sync_repo = repo.clone()
    sync_repo.sync()

    # Verify synchronized state - all modified files have correct content
    sync_root_file = f"{link_path}/root-file.txt"
    assert sync_repo.compare_file(repo, sync_root_file), (
        "Sync: Modified root file should match"
    )

    # Verify all new files exist
    sync_added_file = f"{link_path}/subdir/added-file.txt"
    sync_new_file = f"{link_path}/new-file.txt"
    assert sync_repo.compare_file(repo, sync_added_file), (
        "Sync: Added file should match"
    )
    assert sync_repo.compare_file(repo, sync_new_file), "Sync: New file should match"

    # Verify deleted files are absent
    sync_deleted_file = f"{link_path}/subdir/nested-file.txt"
    assert not sync_repo.file_exists(sync_deleted_file), (
        "Sync: Deleted file should not exist"
    )

    # Verify link state is consistent between original and sync
    sync_another_file = f"{link_path}/subdir/another-file.txt"
    sync_deep_file = f"{link_path}/deep/path/deep-file.txt"
    assert sync_repo.compare_file(repo, sync_another_file), (
        "Sync: Another file should be consistent"
    )
    assert sync_repo.compare_file(repo, sync_deep_file), (
        "Sync: Deep file should be consistent"
    )

    # Test Case 8: Verify Link Node Updates in Parent

    repo_dump_output = repo.repository_dump()

    # Verify link state - look for link node address hash
    link_repo_id = link_repo.get_id()
    assert link_repo_id in repo_dump_output, (
        "Link repository ID should appear in repository dump"
    )

    # Verify link revision hash reflects changes by checking for valid hash patterns

    link_revision_pattern = r"rev ([0-9a-f]{64})"
    revision_matches = re.findall(link_revision_pattern, repo_dump_output)
    assert revision_matches, "Repository dump should contain link revision hashes"

    # Verify link appears in the dump correctly (no specific staged check needed as we already committed)
    assert "link" in repo_dump_output, "Repository dump should show link information"

    # Test Case 9: Multiple Link Operations

    second_link_repo = make_repo(
        new_lore_repo, {"second-file.txt": "Content from second link repository\n"}
    )

    # Add second link at different path
    second_link_path = "other/link/path"
    repo.link_add(second_link_path, second_link_repo.get_id(), "/")

    # Verify second link files are accessible
    second_linked_file = f"{second_link_path}/second-file.txt"
    assert repo.compare_file(repo, second_linked_file), (
        "Second link file should be accessible"
    )

    repo.commit("Add second link")

    first_link_test_file = f"{link_path}/root-file.txt"
    repo.write_files(
        {
            first_link_test_file: "Final modification for first link\n",
            second_linked_file: "Modified content from second link\n",
        }
    )

    # Stage files in both links
    repo.stage(first_link_test_file)
    repo.stage(second_linked_file)

    # Verify independent state tracking
    final_status = repo.status()
    assert "M " + first_link_test_file in final_status, (
        "First link modification should be staged"
    )
    assert "M " + second_linked_file in final_status, (
        "Second link modification should be staged"
    )

    # Both links should show as modified in parent repository
    assert link_path in final_status, "First link path should show as modified"
    assert second_link_path in final_status, "Second link path should show as modified"

    # Verify repository dump reflects both link updates
    final_dump = repo.repository_dump()
    first_link_id = link_repo.get_id()
    second_link_id = second_link_repo.get_id()
    assert first_link_id in final_dump, "First link should be in repository dump"
    assert second_link_id in final_dump, "Second link should be in repository dump"

    # Commit final changes before verification
    repo.commit("Final link staging changes")
    repo.push()

    # Test Case 10: Verification Phase - Clone and Sync Test

    # Test clone and verify all changes persist correctly
    final_clone_repo = repo.clone()

    # Define expected file paths for verification (files that were staged within the link)
    expected_file_path = linked_root_file  # Root file that was modified and staged
    expected_subdir_file_path = (
        linked_added_file  # Subdirectory file that was added and staged
    )

    # Verify files staged from within link
    assert final_clone_repo.file_exists(expected_file_path), (
        "File staged from within link should persist in clone"
    )
    assert final_clone_repo.file_exists(expected_subdir_file_path), (
        "Subdir file staged from within link should persist in clone"
    )

    # Sync test to verify consistency
    sync_test_repo = repo.clone()
    sync_test_repo.sync()

    # Verify synchronized state matches all operations
    assert sync_test_repo.compare_file(repo, expected_file_path), (
        "Sync: File staged from within link should match"
    )


@pytest.mark.smoke
def test_link_unstage_of_an_added_link_keeps_a_dirty_sibling_dirty(new_lore_repo):
    """Unstaging an added link beside a dirtied file keeps the file dirty: the directories above
    the link keep their dirty flag while the file below them holds one, so neither the flag nor
    the staged state holding it is dropped."""
    kept = "vendor/kept.txt"
    link_path = "vendor/lib"
    parent_repo = make_repo(
        new_lore_repo, {kept: "kept\n", DEFAULT_PARENT_FILE: "baseline\n"}, "Baseline"
    )
    link_repo = make_repo(
        new_lore_repo, {"linked.txt": "linked content\n"}, "Initial linked content"
    )
    parent_repo.write_files({kept: "edited\n"})
    parent_repo.dirty([kept])
    parent_repo.link_add(link_path, link_repo.get_id(), "/")

    parent_repo.unstage(link_path)

    entries = status_by_path(parent_repo)
    assert entries.get(kept, {}).get("flagDirty") is True, (
        f"Expected {kept} to stay dirty after the link's unstage, got: {entries}"
    )


@pytest.mark.smoke
def test_link_unstage_of_an_added_link_dirtied_through_its_mount_leaves_nothing(
    new_lore_repo,
):
    """Unstaging an added link that an edit through its mount dirtied takes the link's dirty
    flag with its staged ones: no directory above it stays dirty, so no staged state is left.

    Unstaging an added link deletes the link's files from the mount, and refuses to delete one
    that differs from the linked revision unless forced. `linked.txt` holds the edit, so the
    unstage is forced to delete it with its local change."""
    link_path = "vendor/lib"
    parent_repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        parent_files={"vendor/kept.txt": "kept\n", DEFAULT_PARENT_FILE: "baseline\n"},
        commit=False,
    )
    linked_file = f"{link_path}/linked.txt"
    parent_repo.write_files({linked_file: "edited through the mount\n"})
    parent_repo.dirty([linked_file])

    # Forced: the unstage deletes the link's files, and `linked.txt` holds a local change.
    parent_repo.unstage(link_path, force=True)

    entries = status_by_path(parent_repo)
    assert entries == {}, f"Expected nothing staged or dirty, got: {entries}"
    assert not has_staged_anchor(parent_repo), (
        "Expected the unstage to leave no staged state"
    )


def _repository_of_empty_folders(new_lore_repo) -> Lore:
    """A repository whose revision holds only the empty folders `A/x` and `B`."""
    repo: Lore = new_lore_repo()
    repo.make_dirs("A/x")
    repo.make_dirs("B")
    repo.stage(["A/x", "B"], scan=True)
    repo.commit("Folders")
    repo.push()
    return repo


def _parent_adding_links(
    new_lore_repo, mounts: dict[str, str], baseline: bool = True
) -> tuple[Lore, Lore]:
    """A parent holding `DEFAULT_PARENT_FILE`, or no revision unless `baseline`, with a link added
    at each of `mounts` to a repository of empty folders, from the source path each names, and the
    linked repository."""
    linked = _repository_of_empty_folders(new_lore_repo)
    if baseline:
        parent = make_repo(new_lore_repo, {DEFAULT_PARENT_FILE: "baseline\n"}, "Baseline")
    else:
        parent = new_lore_repo()
    for mount, source in mounts.items():
        parent.link_add(mount, linked.get_id(), source)
    return parent, linked


@pytest.mark.smoke
@pytest.mark.parametrize(
    "unstaged, baseline",
    [(".", True), ("Mnt", True), (".", False)],
    ids=["all", "folder", "all-at-revision-0"],
)
def test_link_unstage_of_a_folder_link_add_created_discards_each_mount(
    new_lore_repo, unstaged, baseline
):
    """Unstaging `.`, or the folder `link add` created for two mounts of one repository, discards
    both links and the folder, and the links can be added again."""
    parent, linked = _parent_adding_links(
        new_lore_repo, {"Mnt/A": "A/x", "Mnt/B": "B"}, baseline
    )

    counts = get_unstage_counts(parent.unstage(unstaged, json=True))

    assert (counts["fileDiscardedCount"], counts["directoryDiscardedCount"]) == (2, 1), counts
    assert status_by_path(parent, scan=True) == {}
    assert working_tree_files(parent, directories=True) == (
        [DEFAULT_PARENT_FILE] if baseline else []
    )
    parent.link_add("Mnt/A", linked.get_id(), "A/x")
    assert registered_links(parent) == {"Mnt/A": linked.get_id()}


@pytest.mark.smoke
def test_link_unstage_of_a_link_add_beside_a_staged_edit_commits_no_folder(new_lore_repo):
    """With an edit staged beside it, unstaging a link add leaves the folder `link add` created
    out of the next commit."""
    parent, _linked = _parent_adding_links(new_lore_repo, {"Mnt/A": "A/x"})
    parent.write_files({DEFAULT_PARENT_FILE: "edited\n"})
    parent.stage(DEFAULT_PARENT_FILE)

    parent.unstage("Mnt/A")
    parent.commit("Edit")
    parent.push()

    assert status_by_path(parent, scan=True) == {}
    clone = parent.clone()
    assert working_tree_files(clone, directories=True) == [DEFAULT_PARENT_FILE]
    assert read_text(clone, DEFAULT_PARENT_FILE) == "edited\n"
    assert registered_links(clone) == {}


@pytest.mark.smoke
def test_link_unstage_of_a_folder_holding_a_link_add_and_an_added_file_keeps_the_file(
    new_lore_repo,
):
    """Unstaging the folder `link add` created, holding a file staged as an add beside the
    mount, discards the link and keeps the file and its folder as dirty adds."""
    parent, _linked = _parent_adding_links(new_lore_repo, {"Mnt/A": "A/x"})
    parent.write_files({"Mnt/notes.txt": "notes\n"})
    parent.stage("Mnt/notes.txt")

    parent.unstage("Mnt")

    assert registered_links(parent) == {}
    assert working_tree_files(parent, directories=True) == [
        "Mnt",
        "Mnt/notes.txt",
        DEFAULT_PARENT_FILE,
    ]
    entries = status_by_path(parent)
    assert entries["Mnt/notes.txt"]["flagDirty"] is True, entries
    assert entries["Mnt/notes.txt"]["flagStaged"] is False, entries
    assert read_text(parent, "Mnt/notes.txt") == "notes\n"


@pytest.mark.smoke
def test_link_unstage_of_a_nested_link_add_leaves_none_of_its_files(new_lore_repo):
    """Unstaging `.` over a link added in a new folder inside a committed link removes its
    files, so a later scan stages nothing into the outer repository."""
    inner = make_repo(new_lore_repo, {"B/b.txt": "b\n"}, "Inner")
    parent, _outer = make_parent_with_link(new_lore_repo, "vendor/outer")
    committed = link_entries(parent)
    outer_files = working_tree_files(parent, "vendor/outer", directories=True)
    parent.link_add("vendor/outer/new/inner", inner.get_id(), "B")

    parent.unstage(".")

    assert link_entries(parent) == committed
    assert working_tree_files(parent, "vendor/outer", directories=True) == outer_files
    assert status_by_path(parent, scan=True) == {}


@pytest.mark.smoke
def test_link_unstage(new_lore_repo):
    """Test selective unstaging of individual files within linked repositories."""
    repo = make_repo(
        new_lore_repo,
        {
            "source-file.txt": "source repository content\n",
        },
    )

    link_file1 = "file1.txt"
    link_file2 = "file2.txt"
    link_subdir_file = "subdir/file3.txt"
    link_repo = make_repo(
        new_lore_repo,
        {
            link_file1: "link file 1 content\n",
            link_file2: "link file 2 content\n",
            link_subdir_file: "link subdir file content\n",
        },
    )

    link_path = "linked"
    repo.link_add(link_path, link_repo.get_id(), "/")

    expected_file1 = f"{link_path}/{link_file1}"
    expected_file2 = f"{link_path}/{link_file2}"
    expected_subdir_file = f"{link_path}/{link_subdir_file}"

    # Verify link files exist
    assert repo.compare_file(repo, expected_file1)
    assert repo.compare_file(repo, expected_file2)
    assert repo.compare_file(repo, expected_subdir_file)

    repo.commit()
    repo.push()

    new_link_file = f"{link_path}/new-file.txt"
    repo.write_files(
        {
            expected_file1: "MODIFIED file 1 content\n",
            expected_file2: "MODIFIED file 2 content\n",
            expected_subdir_file: "MODIFIED subdir file content\n",
            new_link_file: "NEW file content\n",
        }
    )

    # Stage all changes
    output = repo.stage(scan=True)
    assert "4 files" in output, "4 files should be staged (3 modified + 1 added)"

    # Verify all files are staged using JSON status checks
    staged_status_output = repo.status(json=True)
    staged_status_entries = parse_status_json(staged_status_output)
    staged_files = [entry["path"] for entry in staged_status_entries]

    assert expected_file1 in staged_files, f"File {expected_file1} should be staged"
    assert expected_file2 in staged_files, f"File {expected_file2} should be staged"
    assert expected_subdir_file in staged_files, (
        f"File {expected_subdir_file} should be staged"
    )
    assert new_link_file in staged_files, f"File {new_link_file} should be staged"

    # Test 1: Unstage only one specific file within the link
    repo.unstage(expected_file1)

    # Verify status after partial unstage
    partial_staged_output = repo.status(json=True)
    partial_staged_entries = parse_status_json(partial_staged_output)
    staged_files_after = [entry["path"] for entry in partial_staged_entries]

    partial_unstaged_output = repo.status(json=True, unstaged=True)
    partial_unstaged_entries = parse_status_json(partial_unstaged_output)
    unstaged_files_after = [entry["path"] for entry in partial_unstaged_entries]

    # File1 should now be unstaged
    assert expected_file1 in unstaged_files_after, (
        f"File {expected_file1} should be unstaged"
    )

    # Other files should remain staged
    assert expected_file2 in staged_files_after, (
        f"File {expected_file2} should remain staged"
    )
    assert expected_subdir_file in staged_files_after, (
        f"File {expected_subdir_file} should remain staged"
    )
    assert new_link_file in staged_files_after, (
        f"File {new_link_file} should remain staged"
    )

    # Test 2: Unstage an entire subdirectory within the link
    repo.unstage(f"{link_path}/subdir")

    # Verify subdirectory unstaging
    subdir_staged_output = repo.status(json=True)
    subdir_staged_entries = parse_status_json(subdir_staged_output)
    subdir_staged_files = [entry["path"] for entry in subdir_staged_entries]

    subdir_unstaged_output = repo.status(json=True, unstaged=True)
    subdir_unstaged_entries = parse_status_json(subdir_unstaged_output)
    subdir_unstaged_files = [entry["path"] for entry in subdir_unstaged_entries]

    # Subdir file should now be unstaged
    assert expected_subdir_file in subdir_unstaged_files, (
        f"File {expected_subdir_file} should be unstaged"
    )

    # File1 should still be unstaged, file2 and new file should remain staged
    assert expected_file1 in subdir_unstaged_files, (
        f"File {expected_file1} should remain unstaged"
    )
    assert expected_file2 in subdir_staged_files, (
        f"File {expected_file2} should remain staged"
    )
    assert new_link_file in subdir_staged_files, (
        f"File {new_link_file} should remain staged"
    )

    # Test 3: Unstage the entire link directory
    repo.unstage(link_path)

    # Verify all link files are now unstaged
    final_staged_files = [
        entry["path"]
        for entry in parse_status_json(repo.status(json=True))
        if entry["flagStaged"]
    ]

    final_unstaged_output = repo.status(json=True, unstaged=True)
    final_unstaged_entries = parse_status_json(final_unstaged_output)
    final_unstaged_files = [entry["path"] for entry in final_unstaged_entries]

    # All link files should be unstaged (appear in unstaged status)
    assert expected_file1 in final_unstaged_files, (
        f"File {expected_file1} should be unstaged"
    )
    assert expected_file2 in final_unstaged_files, (
        f"File {expected_file2} should be unstaged"
    )
    assert expected_subdir_file in final_unstaged_files, (
        f"File {expected_subdir_file} should be unstaged"
    )
    assert new_link_file in final_unstaged_files, (
        f"File {new_link_file} should be unstaged"
    )

    # No link files should remain staged
    link_staged_files = [f for f in final_staged_files if f.startswith(link_path)]
    assert len(link_staged_files) == 0, (
        f"No link files should remain staged, but found: {link_staged_files}"
    )


@pytest.mark.smoke
def test_link_remount_unstaged_restores_the_committed_mount(new_lore_repo):
    """Unstaging a remount returns the link to the subtree the current revision mounts.

    A remount keeps the pin, so it has to count as a staged link update on its own.
    """
    link_path = "linked/repo"
    repo, source_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"first/a.txt": "a\n", "second/b.txt": "b\n"},
        {"main-file.txt": "initial content\n"},
        source_path="first",
    )

    remount(repo, link_path, source_repo.get_id(), "second", message=None)
    assert_mount_exposes(repo, link_path, "second", ["b.txt"])

    repo.unstage(link_path)

    assert_mount_exposes(repo, link_path, "first", ["a.txt"])
    assert_crr_clean(
        repo,
        expected_files_present=[f"{link_path}/a.txt"],
        expected_files_absent=[f"{link_path}/b.txt"],
        expected_links={link_path: source_repo.get_id()},
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "change", ["inner-link-removed", "inner-link-added-back", "file-beside"]
)
def test_link_unstage_keeps_the_committed_pins(new_lore_repo, change):
    """An unstage that leaves nothing staged in a link unstages the link and every link around
    it, at its committed pin: an inner link removed, or removed and added back, then unstaged, and
    a link a forced unstage walks while a file outside it stays staged."""
    if change.startswith("inner-link"):
        parent, _, inner_repo, _, unstaged = build_nested_link_repos_at(
            new_lore_repo, "linked", "inner"
        )
    else:
        unstaged = "linked/repo"
        parent, _ = make_parent_with_link(new_lore_repo, unstaged)
    committed = link_entries(parent)
    expected_status = {}
    if change == "inner-link-removed":
        parent.link_remove(unstaged)
    elif change == "inner-link-added-back":
        remount(parent, unstaged, inner_repo.get_id(), "/", None)
    else:
        parent.write_files({"other.txt": "other\n"})
        parent.stage("other.txt", scan=True)
        expected_status = {"other.txt": True}

    parent.unstage(unstaged, force=change == "file-beside")

    statuses = {path: e["flagStaged"] for path, e in status_by_path(parent).items()}
    assert statuses == expected_status
    assert link_entries(parent) == committed


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("edited", "force"),
    [(False, False), (False, True), (True, False)],
    ids=["taken-back-plain", "taken-back-forced", "edited"],
)
def test_link_unstage_of_the_only_file_staged_inside_a_link_unstages_the_link(
    new_lore_repo, edited, force
):
    """Unstaging the only file staged inside a link unstages the link too. Where the file holds
    the committed content again, the link goes back to its committed pin and `link update` then
    moves it; where it keeps its edit, the edit stays marked dirty on a staged revision of the
    link, which `link update` refuses to overwrite, and `reset` of the file then restores it and
    the committed pin, leaving no staged state."""
    repo, link_repo = make_parent_with_link(new_lore_repo, link_files={"a.txt": "a\n"})
    committed = pins_by_link_path(repo)
    files = repo.read_files()
    staged = f"{DEFAULT_LINK_MOUNT}/a.txt"
    repo.write_files({staged: "edit\n"})
    repo.stage(staged)
    if not edited:
        repo.write_files({staged: "a\n"})
    link_repo.write_commit_push("Move the linked repository on", {"a.txt": "a2\n"})

    repo.unstage(staged, force=force)

    status = status_by_path(repo)
    assert not any(entry["flagStaged"] for entry in status.values()), status
    if edited:
        assert status.keys() == {staged} and status[staged]["flagDirty"], status
        pins = pins_by_link_path(repo)
        with pytest.raises(LocalChanges):
            repo.link_update(DEFAULT_LINK_MOUNT)
        assert read_text(repo, staged) == "edit\n"
        assert pins_by_link_path(repo) == pins

        repo.reset(staged)

        assert repo.read_files() == files
        assert status_by_path(repo) == {}
        assert pins_by_link_path(repo) == committed
        assert not has_staged_anchor(repo)
    else:
        assert status == {}
        assert pins_by_link_path(repo) == committed
        repo.link_update(DEFAULT_LINK_MOUNT)
        assert read_text(repo, staged) == "a2\n"


@pytest.mark.smoke
def test_link_unstage_honours_a_rule_naming_the_mount(new_lore_repo):
    """The filter matches link content by its mount path, not its source path.

    A link mounted at `linked` onto `/sub` reaches `sub/inside.txt` in the source
    repository for a file the flattened tree spells `linked/inside.txt`. Rules are
    written against the flattened tree, so unstage has to match the mount path or
    it unstages content the filter excludes.

    Both crossings are covered: unstaging the repository root reaches the link
    node itself, and unstaging a path inside the link resolves through it to a
    directory in the source repository. The rules are view rules, since an ignore
    rule does not keep staged content from being unstaged.
    """
    outside_file = "outside.txt"
    link_path = "linked"
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "sub/inside.txt": "inside original\n",
            "sub/nested/deep.txt": "deep original\n",
        },
        {outside_file: "outside original\n"},
        source_path="/sub",
    )

    mounted_file = f"{link_path}/inside.txt"
    deep_file = f"{link_path}/nested/deep.txt"
    assert repo.file_exists(mounted_file), f"{mounted_file} should be materialized"
    assert repo.file_exists(deep_file), f"{deep_file} should be materialized"

    def restage_everything():
        repo.write_files(
            {
                mounted_file: "inside modified\n",
                deep_file: "deep modified\n",
                outside_file: "outside modified\n",
            }
        )
        repo.stage(scan=True)

    restage_everything()

    staged = status_paths(repo, "flagStaged")
    assert mounted_file in staged, f"{mounted_file} should be staged"
    assert outside_file in staged, f"{outside_file} should be staged"

    # Names the file below the mount rather than the mount, so the walk descends
    # and the verdict is reached inside the link. It matches the flattened
    # `linked/inside.txt` and cannot match the source path `sub/inside.txt`.
    view_file = os.path.join(repo.dot_path(), "view")
    with open(view_file, "w+") as view:
        view.write(f"/{link_path}/inside.txt\n")

    repo.unstage(".")

    # Dropped so the status below reports the mounted file either way.
    os.remove(view_file)

    staged = status_paths(repo, "flagStaged")
    assert outside_file not in staged, (
        "Unstage should unstage a file the filter does not exclude"
    )
    assert mounted_file in staged, (
        "Unstage should skip link content the filter excludes"
    )

    # The same verdict, reached the other way: `linked/nested` resolves through
    # the link to a directory in the source repository, which is the crossing
    # the root walk above does not take.
    restage_everything()
    with open(view_file, "w+") as view:
        view.write(f"/{link_path}/nested/deep.txt\n")

    repo.unstage(f"{link_path}/nested")

    os.remove(view_file)

    staged = status_paths(repo, "flagStaged")
    assert deep_file in staged, (
        "Unstage should skip content the filter excludes below a resolved link"
    )


_LINK_MOUNT_TREE = [DEFAULT_PARENT_FILE, "libs/shared/inner.txt"]


@pytest.mark.smoke
def test_link_scan_keeps_a_mount_missing_from_the_working_tree(new_lore_repo):
    """A scan reports the work it was given and leaves the link mounted."""
    link_path = "libs/shared"
    sibling = "libs/notes.txt"
    parent_repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"inner.txt": "linked content\n"},
        {DEFAULT_PARENT_FILE: "baseline\n", sibling: "sibling\n"},
    )
    clone = parent_repo.clone()
    assert clone.file_exists(f"{link_path}/inner.txt"), (
        "Setup: the clone realizes the mount"
    )

    clone.rmtree(link_path)
    clone.remove_file(sibling)
    clone.write_files({DEFAULT_PARENT_FILE: "edited\n"})

    clone.status(scan=True)
    scanned = [entry["path"] for entry in unstaged_entries(clone)]
    assert scanned == [DEFAULT_PARENT_FILE, sibling], (
        f"A scan reports the edit and the deletion, got {scanned}"
    )

    clone.stage(scan=True)
    assert status_paths(clone, "flagStaged") == [DEFAULT_PARENT_FILE, sibling], (
        f"A scan stages the edit and the deletion, got {status_paths(clone, 'flagStaged')}"
    )

    clone.commit("Edit one file and delete another")
    clone.push()

    verify = parent_repo.clone()
    assert working_tree_files(verify) == _LINK_MOUNT_TREE, (
        f"The branch keeps the link mounted, got {working_tree_files(verify)}"
    )


@pytest.mark.smoke
def test_link_scan_keeps_a_mount_whose_parent_directory_is_missing(new_lore_repo):
    """A directory holding only a mount survives a scan that cannot see it."""
    link_path = "libs/shared"
    parent_repo, _link_repo = make_parent_with_link(
        new_lore_repo, link_path, {"inner.txt": "linked content\n"}
    )
    clone = parent_repo.clone()

    clone.rmtree("libs")
    clone.write_files({DEFAULT_PARENT_FILE: "edited\n"})

    clone.stage(scan=True)
    assert status_paths(clone, "flagStaged") == [DEFAULT_PARENT_FILE], (
        f"A scan stages the edited file alone, got {status_paths(clone, 'flagStaged')}"
    )

    clone.commit("Edit the parent file")
    clone.push()

    verify = parent_repo.clone()
    assert working_tree_files(verify) == _LINK_MOUNT_TREE, (
        f"The branch keeps the link mounted, got {working_tree_files(verify)}"
    )


@pytest.mark.smoke
def test_link_scan_scoped_to_a_missing_directory_keeps_the_mount(new_lore_repo):
    """A scan given a path the tree no longer holds records what was below it.

    Node lookup is case-insensitive, so the path answers for the mount however
    the caller spelled it.
    """
    link_path = "libs/shared"
    sibling = "libs/notes.txt"
    parent_repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"inner.txt": "linked content\n"},
        {DEFAULT_PARENT_FILE: "baseline\n", sibling: "sibling\n"},
    )
    clone = parent_repo.clone()

    clone.rmtree("libs")

    scanned = [
        (entry["path"], entry["action"])
        for entry in parse_status_json(clone.status("LIBS", scan=True, json=True))
    ]
    assert scanned == [("LIBS/notes.txt", "delete")], (
        f"A scan of a case variant reports the deletion below it, got {scanned}"
    )

    clone.stage("libs", scan=True)
    assert status_paths(clone, "flagStaged") == [sibling], (
        f"A scan of the missing path stages the deletion below it, got "
        f"{status_paths(clone, 'flagStaged')}"
    )

    clone.commit("Delete the sibling file")
    clone.push()

    verify = parent_repo.clone()
    assert working_tree_files(verify) == _LINK_MOUNT_TREE, (
        f"The branch keeps the link mounted, got {working_tree_files(verify)}"
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "bare,force", [(True, True), (False, False)], ids=["bare_forced", "mount_removed"]
)
def test_link_stage_of_files_below_a_missing_mount_stages_each_deletion(
    new_lore_repo, bare, force
):
    """Several files named below a mount the working tree lacks are each deleted from the
    linked repository, which keeps the rest."""
    link_path = "libs/shared"
    parent_repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"a.txt": "a\n", "sub/b.txt": "b\n", "kept.txt": "kept\n"},
    )
    clone = parent_repo.clone(bare=bare)
    if not bare:
        clone.rmtree(link_path)
    deleted = [f"{link_path}/a.txt", f"{link_path}/sub/b.txt"]

    clone.stage(deleted, scan=True, force=force)
    assert status_paths(clone, "flagStaged") == deleted, (
        f"Each named file is staged for deletion, got {status_paths(clone, 'flagStaged')}"
    )

    clone.commit("Delete two linked files")
    clone.push()

    verify = parent_repo.clone()
    assert working_tree_files(verify) == [DEFAULT_PARENT_FILE, f"{link_path}/kept.txt"], (
        f"The mount keeps the file left alone, got {working_tree_files(verify)}"
    )


@pytest.mark.smoke
def test_link_scan_removes_the_directory_a_removed_link_emptied(new_lore_repo):
    """A link on its way out keeps nothing: the scan finishes what `link remove` started."""
    link_path = "libs/shared"
    parent_repo, _link_repo = make_parent_with_link(
        new_lore_repo, link_path, {"inner.txt": "linked content\n"}
    )
    clone = parent_repo.clone()

    clone.link_remove(link_path)
    clone.rmtree("libs")

    clone.stage(scan=True)
    assert status_paths(clone, "flagStaged") == ["libs"], (
        f"A scan stages the emptied directory, got {status_paths(clone, 'flagStaged')}"
    )

    clone.commit("Remove the link")
    clone.push()

    verify = parent_repo.clone()
    assert working_tree_files(verify) == [DEFAULT_PARENT_FILE], (
        f"The branch holds the parent's own file alone, got {working_tree_files(verify)}"
    )


@pytest.mark.smoke
def test_link_status_lists_staged_changes_below_an_ignored_mount(new_lore_repo):
    """Status lists a change staged with `--force` in a link mounted below a directory
    the ignore file names."""
    parent, _ = make_parent_with_link(new_lore_repo, link_path="vendor/lib")
    with parent.open_file(parent.ignore_file(), "w+") as f:
        f.write("vendor/\n")
    parent.stage(parent.ignore_file())
    parent.commit("Ignore vendor/")
    parent.write_files({"vendor/lib/linked.txt": "edited\n"})
    parent.stage("vendor/lib/linked.txt", force=True)

    entries = status_by_path(parent)
    assert entries.get("vendor/lib/linked.txt", {}).get("flagStaged") is True, (
        f"status lists {entries}"
    )


@pytest.mark.smoke
def test_link_stage_a_file_written_over_the_mount_replaces_the_link(new_lore_repo):
    """Staging a plain file where the mount was replaces the link with it, and a clone holds the
    file and no link."""
    parent, _ = replace_mount_with_a_file(new_lore_repo)
    parent.commit("Replace the link with a file")
    parent.push()

    clone = parent.clone()
    assert read_text(clone, "shared") == "file\n", (
        "shared must hold the replacement file"
    )
    assert registered_links(clone) == {}


_MOVED_FILE = "docs/a.txt"
_PARENT_FILES = {DEFAULT_PARENT_FILE: "baseline\n", _MOVED_FILE: "moved\n"}


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("from_path", "to_path"),
    [
        pytest.param(_MOVED_FILE, f"{DEFAULT_LINK_MOUNT}/a.txt", id="into"),
        pytest.param(_MOVED_FILE, DEFAULT_LINKED_FILE, id="onto"),
        pytest.param(DEFAULT_LINKED_FILE, "docs/linked.txt", id="out-of"),
        pytest.param(
            DEFAULT_LINKED_FILE, f"{DEFAULT_LINK_MOUNT}/renamed.txt", id="within"
        ),
        pytest.param(DEFAULT_LINK_MOUNT, "vendor/moved", id="mount"),
    ],
)
def test_link_stage_move_across_a_link_is_not_supported(
    new_lore_repo, from_path, to_path
):
    parent, _ = make_parent_with_link(new_lore_repo, parent_files=_PARENT_FILES)
    parent.make_dirs(os.path.dirname(to_path))
    parent.move(from_path, to_path)
    before = status_by_path(parent)

    with pytest.raises(NotSupportedError):
        parent.stage_move(from_path, to_path)

    assert status_by_path(parent) == before


@pytest.mark.smoke
def test_link_stage_move_outside_links(new_lore_repo):
    parent, _ = make_parent_with_link(new_lore_repo, parent_files=_PARENT_FILES)
    to_path = "vendor/a.txt"
    parent.move(_MOVED_FILE, to_path)

    parent.stage_move(_MOVED_FILE, to_path)

    staged = {
        path: (entry.get("action"), entry.get("fromPath"), entry.get("flagStaged"))
        for path, entry in status_by_path(parent).items()
    }
    assert staged == {to_path: ("move", _MOVED_FILE, True)}


@pytest.mark.smoke
def test_link_add_in_a_dirty_moved_directory_stages_its_whole_move(new_lore_repo):
    """A link added inside a directory `lore file dirty move` moved stages the directory's whole
    move, as staging inside it does: each file that moved with it takes a staged move, and the
    commit takes them all.
    """
    link_repo = make_repo(new_lore_repo, {"linked.txt": "linked content\n"})
    parent = make_repo(
        new_lore_repo,
        {"a/f.txt": "f\n", "a/sub/g.txt": "g\n", "other.txt": "other\n"},
    )
    os.rename(os.path.join(parent.path, "a"), os.path.join(parent.path, "b"))
    parent.dirty_move("a", "b", offline=True)

    parent.link_add("b/lib", link_repo.get_id(), "/")

    entries = status_by_path(parent, offline=True)
    moved = entries.get("b")
    assert moved is not None, f"b is not in the status: {sorted(entries)}"
    assert moved["action"] == "move" and moved.get("fromPath") == "a", (
        f"b must be a move from a: {moved}"
    )
    assert moved["flagStaged"] is True and moved["flagDirty"] is False, (
        f"b's whole move must be staged, nothing below it left marked: {moved}"
    )
    marked = sorted(path for path in entries if path.startswith("b/"))
    assert marked == [], (
        f"the files that moved with b must take staged moves: {entries}"
    )

    parent.commit("Add a link in the moved directory")
    left = status_by_path(parent, offline=True)
    assert not any(entry.get("flagStaged") for entry in left.values()), (
        f"the commit takes every staged move: {left}"
    )


@pytest.mark.smoke
def test_link_unstage_below_a_staged_deletion_keeps_the_path(new_lore_repo):
    """Unstaging a path below a directory of a link's repository staged for deletion
    keeps the path and each directory above it in the linked revision, as in the
    parent's own tree."""
    parent_repo, _ = make_parent_with_link(
        new_lore_repo,
        link_files={"r/a/y": b"y\n", "r/a/z": b"z\n", "r/keep": b"keep\n"},
    )

    commit_unstaged_below_a_staged_deletion(parent_repo, f"{DEFAULT_LINK_MOUNT}/r")


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform != "linux", reason="Requires case-sensitive filesystem"
)
@pytest.mark.parametrize("case", ["keep", "rename", "error"])
def test_link_stage_of_files_below_another_spelling_above_the_mount(
    new_lore_repo, case
):
    """Two linked files given as targets, held only below another spelling of a directory of the
    parent repository above the mount: `keep` merges the other spelling into the repository's,
    which moves the files back below the mount, and stages their change there; `rename` cannot
    rename a directory above the linked repository's root and fails, as `error` does, staging
    nothing."""
    linked = ["Dir/a.txt", "Dir/b.txt"]
    parent_repo, _ = make_parent_with_link(
        new_lore_repo, link_files={name: f"{name}\n" for name in linked}
    )
    parent = parent_repo.path
    targets = [f"{DEFAULT_LINK_MOUNT}/{name}" for name in linked]
    other = os.path.join(parent, "Vendor", "lib", "Dir")
    os.makedirs(other)
    for target in targets:
        moved = os.path.join(other, os.path.basename(target))
        os.rename(os.path.join(parent, target), moved)
        with open(moved, "w") as changed:
            changed.write("changed\n")

    if case == "keep":
        parent_repo.stage(targets, case=case)
        entries = status_by_path(parent_repo)
        for target in targets:
            assert read_text(parent_repo, target) == "changed\n"
            assert entries[target]["flagStaged"] is True
            assert entries[target]["action"] != "delete"
        assert not os.path.exists(os.path.join(parent, "Vendor"))
    else:
        with pytest.raises(CaseMismatch):
            parent_repo.stage(targets, case=case)
        assert not any(
            entry.get("flagStaged") for entry in status_by_path(parent_repo).values()
        )


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform != "linux", reason="Requires case-sensitive filesystem"
)
def test_link_stage_error_case_of_targets_spelling_a_link_two_ways_fails(new_lore_repo):
    """Targets that spell a link's directory two ways, where the working tree holds another
    spelling of it beside the link: `error` fails, forced or not, staging and moving nothing."""
    parent_repo, _ = make_parent_with_link(new_lore_repo)
    parent = parent_repo.path
    other = os.path.join(parent, "vendor", "LIB")
    os.makedirs(other)
    with open(os.path.join(other, "new.txt"), "w") as new:
        new.write("new\n")
    targets = [DEFAULT_LINKED_FILE, "vendor/LIB/new.txt"]
    for force in [False, True]:
        with pytest.raises(CaseMismatch):
            parent_repo.stage(targets, case="error", force=force)
        assert not any(
            entry.get("flagStaged") for entry in status_by_path(parent_repo).values()
        )
        assert read_text(parent_repo, "vendor/LIB/new.txt") == "new\n"
        assert read_text(parent_repo, DEFAULT_LINKED_FILE) == DEFAULT_LINKED_CONTENT


@pytest.mark.smoke
def test_link_stage_does_not_wait_on_the_remote(
    request, tmp_path_factory, lore_server_executable_path, new_lore_repo
):
    """Against a remote that holds its port and never answers, a stage inside a link returns
    within the deadline only if it never awaits the connect."""
    port = allocate_free_port()
    server_root, server_env = generate_server_config(
        request,
        tmp_path_factory,
        {
            "quic": port,
            "grpc": port,
            "http": allocate_free_port(),
            "internal": allocate_free_port(),
        },
    )
    server_proc, _server_log_path, server_log_fd = launch_lore_server(
        server_root, server_env, lore_server_executable_path
    )
    try:
        parent, _ = make_parent_with_link(
            functools.partial(new_lore_repo, remote_url=f"lore://127.0.0.1:{port}/")
        )
    finally:
        _force_kill_server(server_proc, server_log_fd)
    files = {f"{DEFAULT_LINK_MOUNT}/file_{i}.txt": f"content {i}\n" for i in range(10)}
    parent.write_files(files)

    with _silent_endpoint(port):
        _timed(
            "stage inside a link",
            LOCAL_READ_DEADLINE_S,
            lambda: parent.stage(list(files)),
        )

    assert status_paths(parent, "flagStaged", offline=True) == sorted(files)


@pytest.mark.smoke
def test_a_folder_holding_a_link_replaced_by_a_file_commits_without_the_link(new_lore_repo):
    """Replacing a folder that holds a link with a file, staged and committed, takes the link out
    of the link registry with its node, so the commit lands the file and no link."""
    parent, _ = make_parent_with_link(new_lore_repo, "vendor/one")
    parent.rmtree("vendor")
    parent.write_files({"vendor": "now a file\n"})

    parent.stage("vendor", scan=True)
    parent.commit("Replace vendor with a file")
    parent.push()

    fresh = parent.clone()
    assert registered_links(fresh) == {}
    assert fresh.read_files() == {DEFAULT_PARENT_FILE: "baseline\n", "vendor": "now a file\n"}
