# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import logging
import os
import re
import shutil
import stat
import sys

import pytest
from error_types import (
    INVALID_ARGUMENTS,
    INVALID_PATH,
    LOCAL_MODIFICATIONS,
    NO_REMOTE,
    FileNotFound,
    ImproperArgumentsError,
    LocalChanges,
    LoreException,
    PathExistChildrenLinkError,
    PathExistLinkError,
    RevisionNotFound,
)
from link_helpers import (
    DEFAULT_LINK_MOUNT,
    DEFAULT_LINKED_FILE,
    DEFAULT_PARENT_FILE,
    MAPPED_BAR,
    MAPPED_FOO,
    SAME_SIZE_LINK_FILES,
    add_a_link,
    assert_mount_exposes,
    assert_nothing_staged,
    assert_refused_as_not_linked,
    assert_scan_matches_linked_files_by_time,
    commit_through_mount,
    delete_commit_push,
    error_line,
    files_and_links,
    link_entry,
    link_pin,
    link_pin_at,
    link_pins,
    make_mapped_parent,
    make_parent_with_link,
    make_parent_with_links,
    make_parent_with_pin_move,
    make_parent_with_remount,
    make_repo,
    make_repo_renumbering_folder,
    mount_listing,
    push_revision,
    remote_branch_entries,
    remote_branches_by_name,
    stage_a_parent_edit,
    update_link,
    with_another_scheme,
)
from lore_parsers import parse_jsonl, parse_status_json
from test_utils import (
    get_unstage_counts,
    has_staged_anchor,
    link_entries,
    read_text,
    registered_links,
    status_by_path,
    unstaged_entries,
)

from lore import Lore

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)

logger = logging.getLogger(__name__)


@pytest.mark.smoke
def test_link(new_lore_repo):
    text_file = "text-File.txt"
    subpath_file = "path/to/some/file.uasset"
    repo = make_repo(
        new_lore_repo,
        {
            text_file: "source repository text file\n",
            subpath_file: "something something in the source repository\n",
        },
    )

    link_repo = make_repo(
        new_lore_repo,
        {
            "text-File.txt": "link repository text file\n",
            "another/path/with/a/file.uasset": "something something in the link repository\n",
            "another/path/with/extra.file": "an extra file in the link repository\n",
        },
    )

    sync_repo = repo.clone()

    # Create directory to link into
    link_relative_path = "link/insert/here"
    link_relative_path_file = os.path.join(link_relative_path, "blocking.txt")
    repo.make_dirs(link_relative_path)

    repo.write_files(
        {link_relative_path_file: "this file is supposed to block adding the link"}
    )

    # Link repository in subpath, expected to fail because of the blocking file
    try:
        link_add_output = repo.link_add(
            link_relative_path,
            link_repo.get_id(),
            "another/path",
        )
    except PathExistChildrenLinkError:
        pass
    else:
        assert "Failed to add link" in link_add_output, (
            "Link should not have been added to directory with children"
        )

    repo.remove_file(link_relative_path_file)

    # Try to add link again
    repo.link_add(link_relative_path, link_repo.get_id(), "another/path")

    expect_subpath_file = "link/insert/here/with/a/file.uasset"
    expect_extra_file = "link/insert/here/with/extra.file"

    # Verify files
    assert repo.compare_file(repo, expect_subpath_file)
    assert repo.compare_file(repo, expect_extra_file)

    repo.commit()
    repo.push()

    # Verify added link syncs
    sync_repo.sync()

    assert sync_repo.compare_file(repo, expect_subpath_file), "Subpath file missing"
    assert sync_repo.compare_file(repo, expect_extra_file), "Extra file missing"

    # Clone and verify link repositories
    clone = repo.clone()

    clone.repository_dump()

    # Verify files
    assert repo.compare_file(clone, text_file)
    assert repo.compare_file(clone, subpath_file)
    assert repo.compare_file(clone, expect_subpath_file)
    assert repo.compare_file(clone, expect_extra_file)

    # Create new branch
    clone.branch_create("another-feature")
    clone.push()
    sync_repo.branch_switch("another-feature")

    linked_branch_list = link_repo.branch_list(remote=True)
    assert "another-feature" in linked_branch_list.remote_branches, (
        "Branch for linked repository was not created"
    )

    linked_branch_info = link_repo.branch_info("another-feature")
    linked_branch_id = linked_branch_info.id

    # List links and verify branch name is resolved
    output = clone.link_list()
    assert linked_branch_id in output, "Branch ID not shown in link list"
    assert "another-feature" in output, "Branch name not resolved in link list"

    # Create and stage files in link repository
    link_added_file = "link/insert/here/addedfile.file"
    link_modified_file = expect_extra_file
    link_deleted_file = expect_subpath_file
    some_file = "path/to/some/file.uasset"

    clone.write_files(
        {
            link_added_file: "AAAbbbCCCddd\n",
            link_modified_file: "modified file content\n",
            some_file: "MODIFIED.\n",
        }
    )

    # Delete a file
    clone.remove_file(link_deleted_file)

    # Check file system changes
    output = clone.status(unstaged=True)

    assert "Changes not staged" in output, "No unstaged changes found before staging"
    assert "Untracked files" in output, "No untracked files found before staging"

    # Check 4 files were staged
    output = clone.stage(scan=True)

    assert "4 files" in output, "4 changed files were not staged"

    # Dump repository to compare link hashes
    output = clone.repository_dump()

    # Regex to match the link revision hash
    match = re.search(r"rev ([0-9a-f]{64})", output)

    assert match, "Link revision not found"
    previous_link_hash = match.group(1)

    # Unstage link files
    clone.unstage("link/insert", offline=True)
    staged = [
        entry["path"]
        for entry in parse_status_json(clone.status(json=True))
        if entry["flagStaged"]
    ]
    assert staged == [some_file], f"Expected only {some_file} staged, got {staged}"

    output = clone.status(unstaged=True)

    assert "Changes not staged" in output, "No unstaged changes found after unstaging"
    assert "Untracked files" in output, "No untracked files found after unstaging"

    # Create and stage file in link again
    link_added_file = "link/insert/here/addedfile.file"
    link_modified_file = expect_extra_file
    link_deleted_file = expect_subpath_file
    some_file = "path/to/some/file.uasset"

    clone.write_files(
        {
            link_added_file: "DDQQWJKHJALKSHLKA\n",
            link_modified_file: "content file modified\n",
            some_file: "MODIFIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIIEEEED\n",
        }
    )

    # Force stage files
    output = clone.stage(scan=True, debug=True, force=True)

    # Regex to match the staged link parent hash
    match = re.search(r"link parent to\s+([a-f0-9]{64})", output)

    assert match, "Force staged link parent not found"
    force_staged_link_parent = match.group(1)

    assert force_staged_link_parent != previous_link_hash, (
        "Parent of staged link is previously staged revision instead of original revision"
    )

    # Check status of link repository
    output = clone.status()

    assert "Changes staged for commit" in output, "No changes staged for commit"
    assert "A " + link_added_file in output, "Added file not staged"
    assert "M " + link_modified_file in output, "Modified file not staged"
    assert "D " + link_deleted_file in output, "Deleted file not staged"

    # Commit staged files in link repository
    clone.commit("Update link files")

    # Check unstaged status
    output = clone.status(unstaged=True)

    assert "Changes not staged" not in output, "Found unexpected unstaged changes"
    assert "Untracked files" not in output, "Found unexpected untracked files"

    # Reset a modified file inside the linked directory
    clone.write_files({expect_extra_file: "TEMPORARY MODIFICATION for reset test\n"})

    assert "TEMPORARY MODIFICATION" in read_text(clone, expect_extra_file), (
        "File should be modified before reset"
    )

    clone.reset(expect_extra_file)

    content = read_text(clone, expect_extra_file)
    assert "TEMPORARY MODIFICATION" not in content, (
        "File should be restored after reset"
    )
    assert "content file modified" in content, (
        "File should have committed content after reset"
    )

    # Dump repository for link change validation after commit
    output = clone.repository_dump()

    # Regex to match the link revision hash
    match = re.search(r"rev ([0-9a-f]{64})", output)

    assert match, "New revision hash not found"
    new_link_hash = match.group(1)

    assert previous_link_hash != new_link_hash, "link revisions are the same"

    # Push link repository changes
    output = clone.push(debug=True)

    pattern = re.compile(
        r"(?im)^\s*(pushed revision)\b.*?\b([0-9a-f]{40}|[0-9a-f]{64})\b"
    )
    matches = [match.group(2) for match in pattern.finditer(output)]

    assert matches, "No revisions pushed"

    assert new_link_hash in matches, "Link revision not pushed"

    # List linked repositories
    assert link_repo.get_id() in registered_links(clone).values(), (
        "Link not found in list"
    )

    # Check whether changes sync
    sync_repo.sync()

    assert sync_repo.compare_file(clone, link_added_file)
    assert sync_repo.compare_file(clone, link_modified_file)
    assert not sync_repo.file_exists(link_deleted_file)
    assert sync_repo.compare_file(clone, some_file)

    # Remove link
    clone.link_remove(link_relative_path)

    assert link_relative_path not in registered_links(clone), (
        "Initial subrepository still linked"
    )

    clone.commit()
    clone.push()

    # Check whether link removal syncs correctly
    sync_repo.sync()

    assert not sync_repo.path_exists(link_relative_path)


@pytest.mark.smoke
def test_link_update(new_lore_repo):
    repo: Lore = new_lore_repo()

    initial_file = "main-branch-file.txt"
    source_repo = make_repo(
        new_lore_repo, {initial_file: "Initial content on main branch\n"}
    )
    main_latest = source_repo.branch_info().local_latest

    source_repo.branch_create("feature-branch")
    feature_file = "feature-branch-file.txt"
    feature_latest = push_revision(
        source_repo,
        "Feature branch commit",
        {
            feature_file: "Content on feature branch\n",
            initial_file: "Modified content on feature branch\n",
        },
    )

    source_repo.branch_switch("main")
    main_update_file = "main-update-file.txt"
    source_repo.write_commit_push(
        "Second commit on main", {main_update_file: "Additional content on main\n"}
    )

    # Create main repository and add initial link to main branch
    link_path = "linked/repo"
    repo.link_add(
        link_path,
        source_repo.get_id(),
        "/",
        pin="main@LATEST",
    )

    # Verify initial files from main branch are present
    main_branch_file = f"{link_path}/{initial_file}"
    main_update_path = f"{link_path}/{main_update_file}"
    feature_branch_file_path = f"{link_path}/{feature_file}"

    assert repo.compare_file(repo, main_branch_file), (
        "Initial main file should be present"
    )
    assert repo.compare_file(repo, main_update_path), (
        "Main update file should be present"
    )
    assert not repo.file_exists(feature_branch_file_path), (
        "Feature file should not be present initially"
    )

    repo.commit("Add initial link to main branch")
    repo.push()

    # Update link pin to different branch (feature-branch)
    repo.link_update(
        link_path,
        pin="feature-branch@LATEST",
    )

    # Verify that files from feature branch are now present
    assert repo.compare_file(repo, main_branch_file), (
        "Modified main file should be present from feature branch"
    )
    assert repo.compare_file(repo, feature_branch_file_path), (
        "Feature file should now be present"
    )
    assert not repo.file_exists(main_update_path), (
        "Main update file should no longer be present"
    )

    assert link_pin_at(repo, link_path) == feature_latest, (
        "Link should now point to feature branch latest"
    )

    repo.commit("Update link to feature branch")
    repo.push()

    # Update link pin to different revision on same branch (earlier commit on main)
    repo.link_update(
        link_path,
        pin=f"{main_latest}",
    )

    # Verify that we now have the earlier state of main (without the update file)
    assert repo.compare_file(repo, main_branch_file), (
        "Initial main file should be present"
    )
    assert not repo.file_exists(main_update_path), (
        "Main update file should not be present (earlier commit)"
    )
    assert not repo.file_exists(feature_branch_file_path), (
        "Feature file should not be present (back to main)"
    )

    assert link_pin_at(repo, link_path) == main_latest, (
        "Link should now point to specific main branch revision"
    )

    repo.commit("Update link to specific revision on main")
    repo.push()

    # Test sync functionality
    sync_repo = repo.clone()

    # Verify sync repository has the correct files after all updates
    sync_main_file = f"{link_path}/{initial_file}"
    sync_update_file = f"{link_path}/{main_update_file}"
    sync_feature_file = f"{link_path}/{feature_file}"

    assert sync_repo.compare_file(repo, sync_main_file), (
        "Sync should have correct main file"
    )
    assert not sync_repo.file_exists(sync_update_file), (
        "Sync should not have update file (earlier revision)"
    )
    assert not sync_repo.file_exists(sync_feature_file), (
        "Sync should not have feature file (back to main)"
    )


@pytest.mark.smoke
def test_link_update_status(new_lore_repo):
    """Test that status works after staging a link update.

    Regression test: status used to fail with 'Invalid block index' because
    file_size_from_node_change_id looked up linked-repo node IDs in the parent
    repository state instead of using the state carried on the NodeChange.
    """
    repo: Lore = new_lore_repo()

    initial_file = "initial.txt"
    source_repo = make_repo(new_lore_repo, {initial_file: "initial content\n"})

    # Additional content so the link update actually changes the tree structure
    source_repo.branch_create("feature")
    source_repo.write_commit_push(
        "Feature commit",
        {
            "feature-file.txt": "feature content\n",
            initial_file: "modified on feature\n",
        },
    )
    source_repo.branch_switch("main")

    link_path = "linked"
    add_a_link(repo, source_repo, link_path=link_path, pin="main@LATEST")

    # Update the link to the feature branch (stages a link change)
    repo.link_update(link_path, pin="feature@LATEST")

    # This status call used to fail with "Invalid block index" because
    # the diff recursed into the link and produced NodeChange entries with
    # node IDs from the linked repo, but status tried to look them up in
    # the parent repo's state.
    output = repo.status()
    assert "Changes staged for commit" in output, (
        "Status should show staged link change"
    )
    assert link_path in output, "Link path should appear in staged status"

    # Also verify --unstaged works (the original repro scenario)
    output_unstaged = repo.status(unstaged=True)
    assert link_path in output_unstaged, (
        "Link path should appear in unstaged status output"
    )

    # Commit and verify clean status
    repo.commit("Update link to feature branch")
    post_commit = repo.status()
    assert "Changes staged for commit" not in post_commit, (
        "Status should be clean after commit"
    )


@pytest.mark.smoke
def test_link_with_url(new_lore_repo):
    """Test link add functionality with repository URLs"""
    repo: Lore = new_lore_repo()

    link_repo = make_repo(
        new_lore_repo,
        {
            link_file: "Content from linked repository\n"
            for link_file in ("data/content.txt", "more/content.txt")
        },
    )

    # Get repository details for URL construction
    link_repo_id = link_repo.get_id()
    link_repo_remote_url = link_repo.remote_path

    # Extract base URL (remove repository name from the end)
    base_url = link_repo.remote

    # Test 1: Use full remote URL to the link repository
    full_url_link_path = "link_by_full_url"
    repo.link_add(full_url_link_path, link_repo_remote_url, "data")

    # Verify the link was created and files are accessible
    expected_file_full_url = os.path.join(full_url_link_path, "content.txt")
    assert repo.compare_file(repo, expected_file_full_url), (
        "Link created with full URL should have accessible files"
    )

    # Test 2: Use remote URL with repo ID appended instead of repository name
    url_with_repo_id = f"{base_url}/{link_repo_id}"
    link_path_repo_url = "link_by_repo_id_url"
    repo.link_add(link_path_repo_url, url_with_repo_id, "more")

    # Verify the link was created and files are accessible
    expected_file_repo_url = os.path.join(link_path_repo_url, "content.txt")
    assert repo.compare_file(repo, expected_file_repo_url), (
        "Link created with URL+repo ID should have accessible files"
    )

    # Stage and commit the links to verify they work properly
    repo.stage(scan=True)
    repo.commit("Added links using URLs")
    repo.push()

    mounts = [
        entry["linkPath"]
        for entry in link_entries(repo)
        if entry["link"] == link_repo_id
    ]
    assert sorted(mounts) == sorted([full_url_link_path, link_path_repo_url]), (
        "Repository should be mounted twice (once for each URL method)"
    )

    logger.info("URL-based linking functionality validated successfully")


@pytest.mark.smoke
def test_link_add_remove(new_lore_repo):
    """Test adding a link and then removing it without committing in between."""
    main_file = "main-content.txt"
    main_repo = make_repo(
        new_lore_repo, {main_file: "Initial main repository content\n"}
    )

    source_file1 = "data/source-file1.txt"
    source_file2 = "config/source-file2.txt"
    source_repo = make_repo(
        new_lore_repo,
        {
            source_file1: "Source repository file 1 content\n",
            source_file2: "Source repository file 2 content\n",
        },
    )

    link_path = "linked-source"
    expected_file1 = f"{link_path}/{source_file1}"
    expected_file2 = f"{link_path}/{source_file2}"

    # Uncommitted link: add then unstage
    main_repo.link_add(link_path, source_repo.get_id(), "/")
    assert main_repo.file_exists(expected_file1), (
        "Linked file 1 should be accessible after add for unstage test"
    )

    assert registered_links(main_repo) == {link_path: source_repo.get_id()}, (
        "Source repo should appear in link list before unstage"
    )

    main_repo.unstage(link_path)

    assert registered_links(main_repo) == {}, (
        "Source repo should not appear in link list after unstaging a staged-add link"
    )

    # Unstaging a staged-add link must remove the cloned files from the
    # filesystem.
    link_abs_path = os.path.join(main_repo.path, link_path)
    assert not os.path.exists(link_abs_path), (
        "Unstage of a staged-add link must remove the cloned link directory"
    )

    # Original test: add link without committing
    main_repo.link_add(link_path, source_repo.get_id(), "/")

    # Verify link was added (files should be accessible)

    assert main_repo.file_exists(expected_file1), "Linked file 1 should be accessible"
    assert main_repo.file_exists(expected_file2), "Linked file 2 should be accessible"
    assert main_repo.compare_file(main_repo, expected_file1), (
        "Linked file 1 content should match"
    )
    assert main_repo.compare_file(main_repo, expected_file2), (
        "Linked file 2 content should match"
    )

    # Verify link appears in link list
    assert registered_links(main_repo) == {link_path: source_repo.get_id()}, (
        "Source repo should appear in link list after add"
    )

    # Check status using JSON - should show staged changes for link directory only
    status_output_after_add = main_repo.status(json=True)
    status_entries_after_add = parse_status_json(status_output_after_add)

    # Verify link directory is staged
    staged_paths = [entry.get("path", "") for entry in status_entries_after_add]
    assert link_path in staged_paths, "Link directory should be staged after link add"

    # Verify individual link files are not shown in staged changes
    assert expected_file1 not in staged_paths, (
        "Individual linked files should not appear in staged changes"
    )
    assert expected_file2 not in staged_paths, (
        "Individual linked files should not appear in staged changes"
    )

    unstaged_entries_after_add = unstaged_entries(main_repo)
    assert len(unstaged_entries_after_add) == 0, (
        "Should have no unstaged changes after link add"
    )

    # Remove the link WITHOUT committing first
    main_repo.link_remove(link_path)

    # Verify link directory still exists but contents are gone
    assert main_repo.path_exists(link_path), (
        "Link directory should still exist after removal"
    )
    assert not main_repo.file_exists(expected_file1), (
        "Linked file 1 should no longer be accessible after link removal"
    )
    assert not main_repo.file_exists(expected_file2), (
        "Linked file 2 should no longer be accessible after link removal"
    )

    # Verify link no longer appears in link list
    assert registered_links(main_repo) == {}, (
        "Source repo should not appear in link list after removal"
    )

    # Check status using JSON - should be clean after link add/remove cycle
    assert_nothing_staged(
        main_repo, "Should have no staged changes after link add/remove cycle"
    )
    unstaged_entries_after_remove = unstaged_entries(main_repo)

    # Link directory should appear in unstaged status
    unstaged_paths = [entry.get("path", "") for entry in unstaged_entries_after_remove]
    assert link_path in unstaged_paths, (
        "Link directory should be unstaged after removal"
    )

    # Verify main repository content is still intact
    assert main_repo.file_exists(main_file), (
        "Original main repo file should still exist"
    )
    assert main_repo.compare_file(main_repo, main_file), (
        "Original main repo file content should be unchanged"
    )

    # Commit should report no changes (unstaged empty directory doesn't prevent commit)
    commit_output = main_repo.commit("No changes expected", debug=True, check=False)
    assert (
        "nothing to commit" in commit_output.lower()
        or "no changes" in commit_output.lower()
    ), "Should have nothing to commit after add/remove cycle"

    # Re-add the link to verify it can be added again and works correctly
    main_repo.link_add(link_path, source_repo.get_id(), "/")

    # Verify link works again (files should be accessible)
    assert main_repo.file_exists(expected_file1), (
        "Linked file 1 should be accessible after re-adding link"
    )
    assert main_repo.file_exists(expected_file2), (
        "Linked file 2 should be accessible after re-adding link"
    )
    assert main_repo.compare_file(main_repo, expected_file1), (
        "Linked file 1 content should match after re-adding"
    )
    assert main_repo.compare_file(main_repo, expected_file2), (
        "Linked file 2 content should match after re-adding"
    )

    # Verify link appears in link list again
    assert registered_links(main_repo) == {link_path: source_repo.get_id()}, (
        "Source repo should appear in link list after re-adding"
    )

    # Final commit to clean up
    main_repo.commit("Re-added link successfully")
    main_repo.push()

    # Removed committed link without committing again, then re-add
    main_repo.link_remove(link_path)

    assert registered_links(main_repo) == {}, (
        "Source repo should not appear in link list after committed link removal"
    )

    assert not main_repo.file_exists(expected_file1), (
        "Linked file 1 should not be accessible after committed link removal"
    )
    assert not main_repo.file_exists(expected_file2), (
        "Linked file 2 should not be accessible after committed link removal"
    )

    # Re-add the same link without committing the removal first
    main_repo.link_add(link_path, source_repo.get_id(), "/")

    assert main_repo.file_exists(expected_file1), (
        "Linked file 1 should be accessible after re-adding committed link"
    )
    assert main_repo.file_exists(expected_file2), (
        "Linked file 2 should be accessible after re-adding committed link"
    )
    assert main_repo.compare_file(main_repo, expected_file1), (
        "Linked file 1 content should match after re-adding committed link"
    )
    assert main_repo.compare_file(main_repo, expected_file2), (
        "Linked file 2 content should match after re-adding committed link"
    )

    assert registered_links(main_repo) == {link_path: source_repo.get_id()}, (
        "Source repo should appear in link list after re-adding committed link"
    )

    main_repo.push()


@pytest.mark.smoke
@pytest.mark.parametrize("mount", ["lib", DEFAULT_LINK_MOUNT])
def test_link_unstage_of_a_link_removal_leaves_nothing(new_lore_repo, mount):
    """Unstaging the removal of a committed link restores the link and leaves no directory above
    it dirty, so no staged state is left."""
    parent_repo, _ = make_parent_with_link(
        new_lore_repo,
        link_path=mount,
        link_files={"linked.txt": "linked\n", "nested/inner.txt": "inner\n"},
    )
    committed = parent_repo.read_files()
    parent_repo.link_remove(mount)

    parent_repo.unstage(mount)

    entries = status_by_path(parent_repo)
    assert entries == {}, f"Expected nothing staged or dirty, got: {entries}"
    assert not has_staged_anchor(parent_repo), (
        "Expected the unstaged removal to leave no staged state"
    )
    assert registered_links(parent_repo).keys() == {mount}
    assert parent_repo.read_files() == committed


@pytest.mark.smoke
@pytest.mark.parametrize("mount", ["lib", DEFAULT_LINK_MOUNT])
def test_link_unstage_of_a_link_removal_beside_a_dirty_file_keeps_only_the_file(
    new_lore_repo, mount
):
    """Unstaging the removal of a committed link while another file is dirty restores the link,
    counts it as an unstaged directory, and stores the staged state, which then holds the dirty
    file alone."""
    parent_repo, _ = make_parent_with_link(new_lore_repo, link_path=mount)
    parent_repo.write_files({DEFAULT_PARENT_FILE: "edited\n"})
    parent_repo.dirty(DEFAULT_PARENT_FILE)
    parent_repo.link_remove(mount)

    counts = get_unstage_counts(parent_repo.unstage(mount, json=True))
    assert counts["directoryUnstagedCount"] == 1, counts

    entries = status_by_path(parent_repo)
    assert entries.keys() == {DEFAULT_PARENT_FILE}, (
        f"Expected only {DEFAULT_PARENT_FILE} left, got: {entries}"
    )
    assert entries[DEFAULT_PARENT_FILE]["flagDirty"], entries
    assert not entries[DEFAULT_PARENT_FILE]["flagStaged"], entries
    assert registered_links(parent_repo).keys() == {mount}
    assert_mount_exposes(parent_repo, mount, "/", ["linked.txt"])


@pytest.mark.smoke
def test_link_validation_checks(new_lore_repo):
    """`link add` refuses a path the parent's state still holds, as a file or as a
    directory with children, even after the working tree no longer has it."""
    main_subdir = "main_folder"
    main_file = "main_folder/main_file.txt"
    link_file = "link_folder/link_file.txt"

    main_repo = make_repo(new_lore_repo, {main_file: "Main repository file content\n"})
    repo_to_link = make_repo(
        new_lore_repo, {link_file: "First link repository file content\n"}
    )

    # Delete the directory from the working tree only; the state still holds it.
    shutil.rmtree(os.path.join(main_repo.path, main_subdir))

    with pytest.raises(PathExistLinkError):
        main_repo.link_add(main_file, repo_to_link.get_id(), "/")

    with pytest.raises(PathExistChildrenLinkError):
        main_repo.link_add(main_subdir, repo_to_link.get_id(), "/")

    assert registered_links(main_repo) == {}, (
        "A refused link add must not register a link"
    )

    # Committing the deletion removes the directory from the state.
    main_repo.stage(scan=True)
    main_repo.commit("Remove files and folders to prepare for linking")
    main_repo.push()

    main_repo.link_add(main_subdir, repo_to_link.get_id(), "/")
    assert main_repo.file_exists(f"{main_subdir}/{link_file}"), (
        "Link file should exist after successful link add"
    )

    main_repo.commit("Successfully added link to empty directory")
    main_repo.push()


@pytest.mark.smoke
def test_link_update_subdirectory_source(new_lore_repo):
    """Test that updating a link pinned to a subdirectory only adds new files.

    Regression test: when a link's source_path is a subdirectory (e.g. TestFolder)
    rather than root, updating the pin to a newer revision used to re-add the entire
    source folder inside the link path (Restricted/TestFolder/...) instead of placing
    only the new files directly under the link path (Restricted/...).

    Reproduces the bug reported where:
      urc link add --pin <rev1> Restricted <remote> ./TestFolder/
      urc link update --pin <rev2> Restricted
    caused TestFolder to appear nested inside Restricted.
    """
    # Create source repository with a subdirectory containing initial files
    source_repo = make_repo(
        new_lore_repo,
        {
            "TestFolder/A.txt": "file A content\n",
            "TestFolder/B.txt": "file B content\n",
        },
    )

    initial_revision = source_repo.branch_info().local_latest

    updated_revision = push_revision(
        source_repo,
        "Added C and D to TestFolder",
        {
            "TestFolder/C.txt": "file C content\n",
            "TestFolder/D.txt": "file D content\n",
        },
    )

    # Create main repository with a link to source repo's TestFolder subdirectory
    main_repo: Lore = new_lore_repo()

    main_repo.make_dirs("Restricted")
    main_repo.stage(scan=True)
    main_repo.commit("Create Restricted directory")
    main_repo.push()

    # Add link: Restricted -> source_repo:TestFolder at the initial revision
    main_repo.link_add(
        "Restricted",
        source_repo.get_id(),
        "TestFolder",
        pin=initial_revision,
    )

    # Verify initial files appear directly under Restricted (not Restricted/TestFolder/)
    assert main_repo.file_exists("Restricted/A.txt"), (
        "A.txt should be directly under Restricted"
    )
    assert main_repo.file_exists("Restricted/B.txt"), (
        "B.txt should be directly under Restricted"
    )
    restricted_contents = mount_listing(main_repo, "Restricted")
    assert restricted_contents == ["A.txt", "B.txt"], (
        f"Restricted should contain only the linked files, got: {restricted_contents}"
    )

    main_repo.commit("Link added to Restricted folder")
    main_repo.push()

    # Update the link pin to the newer revision that has 2 additional files
    main_repo.link_update("Restricted", pin=updated_revision)

    # Verify all four files appear directly under Restricted
    assert main_repo.file_exists("Restricted/A.txt"), (
        "A.txt should still be under Restricted after update"
    )
    assert main_repo.file_exists("Restricted/B.txt"), (
        "B.txt should still be under Restricted after update"
    )
    assert main_repo.file_exists("Restricted/C.txt"), (
        "C.txt should be directly under Restricted after update"
    )
    assert main_repo.file_exists("Restricted/D.txt"), (
        "D.txt should be directly under Restricted after update"
    )

    # TestFolder contents should be mounted directly at Restricted, not nested
    restricted_contents = mount_listing(main_repo, "Restricted")
    assert restricted_contents == ["A.txt", "B.txt", "C.txt", "D.txt"], (
        f"Restricted should contain only the linked files, got: {restricted_contents}"
    )

    main_repo.commit("Link updated")
    main_repo.push()

    # Verify sync also works correctly
    sync_repo = main_repo.clone()

    assert sync_repo.file_exists("Restricted/A.txt"), (
        "Synced repo should have A.txt directly under Restricted"
    )
    assert sync_repo.file_exists("Restricted/B.txt"), (
        "Synced repo should have B.txt directly under Restricted"
    )
    assert sync_repo.file_exists("Restricted/C.txt"), (
        "Synced repo should have C.txt directly under Restricted"
    )
    assert sync_repo.file_exists("Restricted/D.txt"), (
        "Synced repo should have D.txt directly under Restricted"
    )
    sync_contents = mount_listing(sync_repo, "Restricted")
    assert sync_contents == ["A.txt", "B.txt", "C.txt", "D.txt"], (
        f"Synced Restricted should contain only the linked files, got: {sync_contents}"
    )


@pytest.mark.smoke
def test_link_update_keeps_the_mount_where_node_ids_shift(new_lore_repo):
    """Updating a subtree link's pin keeps it on the same path, wherever the new revision numbers it.

    A revision numbers its nodes afresh, so the node the mount stood at can name another folder.
    """
    link_path = "linked/repo"
    source_repo, pin_one, pin_two = make_repo_renumbering_folder(new_lore_repo)

    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})
    add_a_link(repo, source_repo, "sub", link_path=link_path, pin=pin_one)
    update_link(repo, link_path, pin=pin_two)

    assert_mount_exposes(repo, link_path, "sub", ["a.txt"])
    clone = repo.clone()
    assert_mount_exposes(clone, link_path, "sub", ["a.txt"])
    assert read_text(clone, f"{link_path}/a.txt") == "two\n", (
        "the mount should expose the updated revision"
    )


@pytest.mark.smoke
def test_link_update_replaces_a_directory_with_a_file(new_lore_repo):
    """A pin move that turns a directory into a file leaves the file in place.

    The directory is deleted before the file is written, so clearing the directories the move
    emptied must spare a path it writes again.
    """
    link_path = "linked/repo"
    source_repo = make_repo(new_lore_repo, {"foo/inner.txt": "inner\n"})
    pin_one = source_repo.branch_info().local_latest
    delete_commit_push(source_repo, "foo")
    pin_two = push_revision(source_repo, "Add a file in its place", {"foo": "file\n"})

    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})
    add_a_link(repo, source_repo, link_path=link_path, pin=pin_one)

    repo.link_update(link_path, pin=pin_two)

    assert read_text(repo, f"{link_path}/foo") == "file\n", (
        "the mount should hold the file the new pin has"
    )


@pytest.mark.smoke
def test_link_remount_realized_by_branch_switch(new_lore_repo):
    """A remount commits, and switching across it materializes the subtree each branch exposes.

    Narrowed from the root, so the subtree the mount lands on sits in a directory the wider mount
    also exposed and the realize carries its content out only after attempting to delete it.
    """
    link_path = "linked/repo"
    source_path = "sub"
    repo, _source_repo = make_parent_with_remount(
        new_lore_repo,
        {
            "root-file.txt": "root source content\n",
            f"{source_path}/link-file.txt": "subtree source content\n",
        },
        "/",
        source_path,
        link_path,
    )
    assert_mount_exposes(
        repo.clone(branch="feature-branch"), link_path, source_path, ["link-file.txt"]
    )

    repo.branch_switch("main")
    assert_mount_exposes(repo, link_path, "/", ["root-file.txt", source_path])

    repo.branch_switch("feature-branch")
    assert_mount_exposes(repo, link_path, source_path, ["link-file.txt"])


@pytest.mark.smoke
def test_link_add_accepts_a_scoped_bare_name(new_lore_repo, lore_remote_url):
    """A scoped name such as `org/project` is a name, not a host and a path.

    `is_valid_name` permits slash-separated names, so a slash cannot be what tells a URL
    from a bare identifier — only a scheme can. `link add org/project` therefore has to
    resolve the whole argument against this repository's configured remote. Reading the
    first segment as a host instead sent the lookup to `lores://org`, a server that was
    never configured and, in this test, does not exist.
    """
    scoped_name = f"scoped/{Lore.generate_random_name('')}"
    link_repo = make_repo(
        new_lore_repo,
        {"linked-content.txt": "content behind a scoped name\n"},
        remote_path=f"{lore_remote_url.rstrip('/')}/{scoped_name}",
    )

    repo: Lore = new_lore_repo()
    # The bare, schemeless, slash-carrying identifier is the point of the test.
    repo.link_add("vendor", scoped_name, "/")

    assert registered_links(repo) == {"vendor": link_repo.get_id()}, (
        f"link add should have resolved {scoped_name!r} against this repository's remote"
    )


@pytest.mark.smoke
def test_link_add_refuses_a_repository_on_another_server(new_lore_repo):
    parent = make_repo(new_lore_repo, {"parent.txt": "parent\n"})

    with pytest.raises(ImproperArgumentsError) as refused:
        parent.link_add("vendor/lib", "lore://other-server.invalid:1/lib", "/")

    assert refused.value.returncode == INVALID_ARGUMENTS


@pytest.mark.smoke
def test_link_add_refuses_a_url_in_a_repository_without_a_remote(
    new_lore_repo, monkeypatch
):
    monkeypatch.delenv("LORE_REMOTE_URL", raising=False)
    parent: Lore = new_lore_repo(create_repo=False)
    parent.repository_create(offline=True)

    with pytest.raises(LoreException) as refused:
        parent.link_add("vendor/lib", "lore://other-server.invalid:1/lib", "/")

    assert refused.value.returncode == NO_REMOTE


@pytest.mark.smoke
def test_link_add_resolves_a_url_under_another_scheme_on_its_own_remote(new_lore_repo):
    parent = make_repo(new_lore_repo, {"parent.txt": "parent\n"})
    link_repo = make_repo(new_lore_repo, {"lib.txt": "lib\n"})

    parent.link_add("vendor/lib", with_another_scheme(link_repo.remote_path), "/")

    assert link_entry(parent, "vendor/lib")["link"] == link_repo.get_id()


@pytest.mark.smoke
def test_link_update_of_a_subtree_reports_paths_at_the_mount(new_lore_repo):
    """A link exposing a subtree reports its changes at the mount it is materialized at.

    The exposed subtree and the mount share no prefix, so a path spelled from the linked
    repository's own root names nothing in the working tree.
    """
    repo: Lore = new_lore_repo()

    source_dir = "content/assets"
    kept_file = f"{source_dir}/rock.mesh"
    added_file = f"{source_dir}/tree.mesh"
    source_repo = make_repo(
        new_lore_repo, {kept_file: "rock\n", "docs/readme.md": "readme\n"}
    )
    pinned = source_repo.branch_info().local_latest
    updated = push_revision(
        source_repo, "Add a mesh to the exposed subtree", {added_file: "tree\n"}
    )

    mount = "linked/meshes"
    add_a_link(repo, source_repo, source_dir, link_path=mount, pin=pinned)
    before_update = repo.branch_info().local_latest

    assert repo.compare_file(source_repo, f"{mount}/rock.mesh", kept_file), (
        "the exposed subtree's file belongs at the mount"
    )

    output = repo.link_update(mount, pin=updated, json=True)
    realized = [entry["path"] for entry in parse_jsonl(output, "revisionSyncFile")]

    assert realized, "updating the pin should report the files it realized"
    assert f"{mount}/tree.mesh" in realized, (
        f"the added file should be reported at the mount, got {realized}"
    )
    for path in realized:
        assert path.startswith(f"{mount}/"), (
            f"every reported path belongs under the mount, got {path!r}"
        )
        assert source_dir not in path, (
            f"no reported path carries the linked repository's own spelling, got {path!r}"
        )

    staged = [
        entry.get("path", "") for entry in parse_status_json(repo.status(json=True))
    ]
    assert mount in staged, f"the mount should be staged after the update, got {staged}"
    for path in staged:
        assert source_dir not in path, (
            f"no staged path carries the linked repository's own spelling, got {path!r}"
        )

    repo.commit("Update the link pin")
    repo.push()

    # The diff of the two revisions crosses the mount, so every path it reports is spelled from
    # the working tree root rather than from the linked repository's own.
    diffed = [
        entry["path"]
        for entry in parse_jsonl(
            repo.revision_diff(before_update, json=True),
            "revisionDiffFile",
        )
    ]
    assert diffed, "diffing across the pin change should report the files that differ"
    for path in diffed:
        assert source_dir not in path, (
            f"no diffed path carries the linked repository's own spelling, got {path!r}"
        )
    assert f"{mount}/tree.mesh" in diffed, (
        f"the added file should be diffed at the mount, got {diffed}"
    )

    assert repo.compare_file(source_repo, f"{mount}/tree.mesh", added_file), (
        "the added file belongs at the mount"
    )
    assert not repo.path_exists(f"{mount}/{source_dir}"), (
        "the linked repository's own spelling should reach no path on disk"
    )
    assert not repo.path_exists(f"{mount}/docs"), (
        "a path outside the exposed subtree should reach no path on disk"
    )

    # A file changed on disk inside the mount is reached by the walk of the working tree rather
    # than by the diff of two revisions, and is reported at the mount just the same.
    repo.write_files({f"{mount}/rock.mesh": "rock, modified\n"})

    scanned = [
        entry.get("path", "")
        for entry in parse_status_json(repo.status(json=True, scan=True))
    ]
    assert f"{mount}/rock.mesh" in scanned, (
        f"a file changed inside the mount is scanned at the mount, got {scanned}"
    )
    for path in scanned:
        assert source_dir not in path, (
            f"no scanned path carries the linked repository's own spelling, got {path!r}"
        )

    staged_inside = [
        entry["path"]
        for entry in parse_jsonl(
            repo.stage(f"{mount}/rock.mesh", json=True), "fileStageFile"
        )
    ]
    assert f"{mount}/rock.mesh" in staged_inside, (
        f"staging inside the mount reports at the mount, got {staged_inside}"
    )
    for path in staged_inside:
        assert source_dir not in path, (
            f"no staged path carries the linked repository's own spelling, got {path!r}"
        )


@pytest.mark.smoke
def test_link_move_realizes_at_the_mount(new_lore_repo):
    """A file moved inside a linked repository is realized at the mount, old path and all.

    Advancing the pin diffs the two linked revisions, which report the move as a delete and an add
    that are coalesced by the identity the two share. Both halves have to reach the mount: the new
    path materialized there and the old one gone.
    """
    link_path = "vendor/b"
    moved_from = f"{link_path}/dir/f1.txt"
    moved_to = f"{link_path}/dir/f2.txt"
    parent_repo, link_repo = make_parent_with_link(
        new_lore_repo, link_path, {"dir/f1.txt": "content\n"}
    )

    link_repo.move("dir/f1.txt", "dir/f2.txt")
    link_repo.file_stage_move("dir/f1.txt", "dir/f2.txt")
    link_repo.commit("Move a file")
    link_repo.push()

    parent_repo.link_update(link_path)

    assert parent_repo.file_exists(moved_to), (
        f"the move should land at the mount.\nStatus:\n{parent_repo.status()}"
    )
    assert not parent_repo.file_exists(moved_from), (
        f"the path moved from should not survive at the mount.\nStatus:\n{parent_repo.status()}"
    )


@pytest.mark.smoke
@pytest.mark.parametrize("edited", [False, True], ids=["unchanged", "edited"])
def test_link_update_of_a_case_variant_of_a_file_the_update_deletes(
    new_lore_repo, edited
):
    """A file spelled in another case holding the pinned content goes with its directory, and
    one holding other content than the pinned file is local work."""
    link_path = "libs/shared"
    parent_repo, link_repo = make_parent_with_link(
        new_lore_repo, link_path, {"deep/inner.txt": "pinned\n", "keep.txt": "keep\n"}
    )
    delete_commit_push(link_repo, "deep")

    variant = f"{link_path}/deep/Inner.txt"
    parent_repo.move(f"{link_path}/deep/inner.txt", variant)
    if edited:
        parent_repo.write_files({variant: "locally edited\n"})
        with pytest.raises(LocalChanges):
            parent_repo.link_update(link_path)
        assert read_text(parent_repo, variant) == "locally edited\n"
    else:
        parent_repo.link_update(link_path)
        assert not parent_repo.path_exists(f"{link_path}/deep")


STAGED_PARENT = pytest.mark.parametrize(
    "staged_parent", [False, True], ids=["nothing staged", "parent staged"]
)


@pytest.mark.smoke
@STAGED_PARENT
@pytest.mark.parametrize(
    "variant",
    [None, "keep.txt", "mod.txt"],
    ids=[
        "as pinned",
        "a case variant of a file the update leaves alone",
        "a case variant of a file the update modifies",
    ],
)
def test_link_update_of_a_link_without_local_changes(
    new_lore_repo, staged_parent, variant
):
    """A link with no local change updates, whatever the parent has staged. A file spelled in
    another case holding the pinned content is no local change: on a file system that folds case
    it is the pinned file, and on one that does not, the update writes the pinned spelling beside
    it."""
    parent_repo, link_repo, _, pin_two = make_parent_with_pin_move(new_lore_repo)
    if variant:
        parent_repo.move(
            f"{DEFAULT_LINK_MOUNT}/{variant}",
            f"{DEFAULT_LINK_MOUNT}/{variant.upper()}",
        )
    if staged_parent:
        stage_a_parent_edit(parent_repo)

    parent_repo.link_update(DEFAULT_LINK_MOUNT, pin=pin_two)

    assert link_pin(parent_repo, link_repo.get_id()) == pin_two
    for path in ["moved/to.txt", "mod.txt"]:
        assert read_text(parent_repo, f"{DEFAULT_LINK_MOUNT}/{path}") == "two\n", (
            "the mount should hold the revision updated to"
        )
    if staged_parent:
        assert status_by_path(parent_repo)["staged.txt"].get("flagStaged") is True, (
            "the update should keep what the parent has staged"
        )


@pytest.mark.smoke
@STAGED_PARENT
@pytest.mark.parametrize(
    "edited",
    [
        "mod.txt",
        "gone.txt",
        "moved/from.txt",
        "moved/plain.txt",
        "tracked.log",
        "added.txt",
        "added.log",
    ],
    ids=[
        "a file the update modifies",
        "a file the update deletes",
        "a file the update moves and modifies",
        "a file the update moves",
        "a file the update modifies that the ignore file names",
        "an untracked file where the update adds one",
        "an untracked file the ignore file names where the update adds one",
    ],
)
def test_link_update_refuses_a_local_change_it_would_overwrite(
    new_lore_repo, staged_parent, edited
):
    """A local change the new pin would overwrite or delete refuses the update, whatever the
    parent has staged and whatever the ignore file names, and the change and the pin stay as
    they were."""
    parent_repo, link_repo, pin_one, pin_two = make_parent_with_pin_move(new_lore_repo)
    edited_path = f"{DEFAULT_LINK_MOUNT}/{edited}"
    parent_repo.write_files({edited_path: "locally edited\n"})
    if staged_parent:
        stage_a_parent_edit(parent_repo)

    with pytest.raises(LocalChanges) as refused:
        parent_repo.link_update(DEFAULT_LINK_MOUNT, pin=pin_two)

    assert refused.value.returncode == LOCAL_MODIFICATIONS, refused.value
    assert read_text(parent_repo, edited_path) == "locally edited\n", (
        "the refused update should keep the edit"
    )
    assert link_pin(parent_repo, link_repo.get_id()) == pin_one


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason="Windows holds no executable bit")
def test_link_update_refused_for_a_local_change_leaves_the_bits(new_lore_repo):
    """An update refused for a local change it would overwrite changes no executable bit in the
    link: a file the new pin gives the bit, whose content the working tree holds, keeps its
    mode. With the change reset, the update gives it the bit."""
    parent_repo, link_repo = make_parent_with_link(
        new_lore_repo,
        link_files={"mod.txt": "one\n", "tool.sh": "tool\n"},
        parent_files={DEFAULT_PARENT_FILE: "baseline\n"},
    )
    link_repo.write_files({"mod.txt": "two\n"})
    os.chmod(os.path.join(link_repo.path, "tool.sh"), 0o755)
    link_repo.stage(["mod.txt", "tool.sh"])
    link_repo.commit("Pin two")
    link_repo.push()
    pin_two = link_repo.branch_info().local_latest
    parent_repo.write_files({f"{DEFAULT_LINK_MOUNT}/mod.txt": "locally edited\n"})
    tool = os.path.join(parent_repo.path, DEFAULT_LINK_MOUNT, "tool.sh")

    with pytest.raises(LocalChanges):
        parent_repo.link_update(DEFAULT_LINK_MOUNT, pin=pin_two)
    mode = os.stat(tool).st_mode
    assert not mode & stat.S_IXUSR, f"{mode:o}"

    parent_repo.reset(f"{DEFAULT_LINK_MOUNT}/mod.txt", purge=True)
    parent_repo.link_update(DEFAULT_LINK_MOUNT, pin=pin_two)
    mode = os.stat(tool).st_mode
    assert mode & stat.S_IXUSR, f"{mode:o}"


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason="Windows holds no executable bit")
def test_link_update_refused_at_one_mount_leaves_the_bits_another_mount_gave(
    new_lore_repo,
):
    """An update of a repository mounted twice, refused for a local change at one mount, leaves the
    executable bit the other mount's check gave a file whose content the working tree holds there.
    The refused mount keeps the change, and both mounts keep their pin."""
    parent, linked = make_mapped_parent(new_lore_repo)
    pin_one = link_pin(parent, linked.get_id())
    linked.write_files({"bar/b1.txt": "bar 2\n"})
    os.chmod(os.path.join(linked.path, "foo/f1.txt"), 0o755)
    linked.stage(["foo/f1.txt", "bar/b1.txt"])
    linked.commit("Pin two")
    linked.push()
    pin_two = linked.branch_info().local_latest
    edited = f"{MAPPED_BAR}/b1.txt"
    parent.write_files({edited: "locally edited\n"})

    with pytest.raises(LocalChanges) as refused:
        parent.link_update(MAPPED_FOO, pin=pin_two)

    assert refused.value.returncode == LOCAL_MODIFICATIONS, refused.value
    mode = os.stat(os.path.join(parent.path, MAPPED_FOO, "f1.txt")).st_mode
    assert mode & stat.S_IXUSR, f"{mode:o}"
    assert read_text(parent, edited) == "locally edited\n"
    assert link_pins(parent, linked.get_id()) == [pin_one, pin_one]


@pytest.mark.smoke
def test_link_update_refuses_a_revision_holding_a_file_where_a_mounted_folder_was(
    new_lore_repo,
):
    """An update to a revision holding a file at the path of the folder one mount exposes is
    refused, and every mount keeps its pin."""
    parent, linked = make_mapped_parent(new_lore_repo)
    pin_one = link_pin(parent, linked.get_id())
    delete_commit_push(linked, "bar")
    pin_two = push_revision(linked, "A file where bar was", {"bar": "file\n"})

    with pytest.raises(LoreException) as refused:
        parent.link_update(MAPPED_FOO, pin=pin_two)

    assert refused.value.returncode == INVALID_PATH, refused.value
    assert link_pins(parent, linked.get_id()) == [pin_one, pin_one]


LINKED_A = {"a1.txt": "a1\n", "keep/k.txt": "k\n", "sub/a2.txt": "a2\n"}
LINKED_B = {"b1.txt": "b1\n", "sub/b2.txt": "b2\n"}


def parent_and_another_repository(new_lore_repo, shape: str) -> tuple[Lore, str, Lore]:
    """Returns (parent, mount, other): the parent mounts a repository holding `LINKED_A` at `mount`
    as `shape` says, and links `other`, a repository of two pushed revisions, at `vendor/b` unless
    `shape` is "not linked"."""
    other_files = {"b1.txt": "b1\n"} if shape == "subfolder without sub" else LINKED_B
    other = make_repo(new_lore_repo, other_files)
    push_revision(other, "Second revision", {"b3.txt": "b3\n"})
    if shape == "mounted twice":
        parent, _linked = make_mapped_parent(new_lore_repo)
        mount = MAPPED_FOO
    else:
        source_path = "/sub" if shape.startswith("subfolder") else "/"
        parent, _linked = make_parent_with_links(
            new_lore_repo, {"vendor/a": LINKED_A}, source_path=source_path
        )
        mount = "vendor/a"
    if shape != "not linked":
        add_a_link(parent, other, link_path="vendor/b")
    return parent, mount, other


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("shape", "pin_form"),
    [
        ("root", "{}"),
        ("not linked", "{}"),
        ("root", "main@{}"),
        ("root", "{}~1"),
        ("subfolder with sub", "{}"),
        ("subfolder without sub", "{}"),
        ("mounted twice", "{}"),
    ],
    ids=[
        "linked",
        "not linked",
        "on a branch",
        "parent revision",
        "subfolder the other holds",
        "subfolder the other lacks",
        "mounted twice",
    ],
)
def test_link_update_refuses_a_revision_of_another_repository(
    new_lore_repo, shape, pin_form
):
    """A pin naming a revision of another repository is refused before the update changes
    anything, at every mount of the linked repository."""
    parent, mount, other = parent_and_another_repository(new_lore_repo, shape)
    before = files_and_links(parent)

    with pytest.raises(RevisionNotFound) as refused:
        parent.link_update(mount, pin=pin_form.format(other.branch_info().local_latest))

    assert_refused_as_not_linked(parent, refused, before)


@pytest.mark.smoke
@pytest.mark.parametrize(
    "case", ["new link", "disable branching", "mounted", "created branch"]
)
def test_link_add_refuses_a_revision_of_another_repository(new_lore_repo, case):
    """`link add --pin` naming a revision of another repository adds no link, whether the link
    follows branches or not, the parent mounts the repository already, or the pin names the
    branch the add would create."""
    parent, (other,) = make_parent_with_links(new_lore_repo, {"vendor/b": LINKED_B})
    linked = make_repo(new_lore_repo, LINKED_A)
    pin = other.branch_info().local_latest
    if case == "mounted":
        add_a_link(parent, linked, link_path="vendor/a0")
    if case == "created branch":
        parent.branch_create("feature")
        pin = f"feature@{pin}"
    before = files_and_links(parent)

    with pytest.raises(RevisionNotFound) as refused:
        parent.link_add(
            "vendor/a",
            linked.get_id(),
            "/sub" if case == "mounted" else "/",
            pin=pin,
            disable_branching=case == "disable branching",
        )

    assert_refused_as_not_linked(parent, refused, before)
    assert not parent.path_exists("vendor/a")


@pytest.mark.smoke
def test_link_update_takes_an_unpushed_revision_of_the_linked_repository(new_lore_repo):
    """Revisions committed through the mount, never pushed and dropped by a forced update, can be
    pinned again, whether their history reaches a pushed revision or the revision the link pins."""
    parent, link_repo = make_parent_with_link(new_lore_repo)
    link_repo.clone().write_commit_push(
        "Move linked main", {"linked.txt": "upstream\n"}
    )
    commit_through_mount(parent, {"linked.txt": "first\n"})
    first = link_pin_at(parent, DEFAULT_LINK_MOUNT)
    commit_through_mount(parent, {"linked.txt": "second\n"})
    second = link_pin_at(parent, DEFAULT_LINK_MOUNT)
    parent.link_update(DEFAULT_LINK_MOUNT, force=True)
    parent.commit("Take the remote latest")

    for pin, content in ((first, "first\n"), (second, "second\n")):
        parent.link_update(DEFAULT_LINK_MOUNT, pin=pin)
        parent.commit(f"Pin {content.strip()}")

        assert link_pin_at(parent, DEFAULT_LINK_MOUNT) == pin
        assert read_text(parent, DEFAULT_LINKED_FILE) == content


@pytest.mark.smoke
def test_link_update_local_takes_a_pushed_revision_not_held_locally(new_lore_repo):
    """With `--local`, a pin naming a revision of the linked repository that its remote holds and
    the instance has never fetched is taken."""
    parent, link_repo = make_parent_with_link(new_lore_repo)
    pushed = push_revision(link_repo, "Move linked main", {"linked.txt": "pushed\n"})

    parent.link_update(DEFAULT_LINK_MOUNT, pin=pushed, local=True)

    assert link_pin_at(parent, DEFAULT_LINK_MOUNT) == pushed
    assert read_text(parent, DEFAULT_LINKED_FILE) == "pushed\n"


@pytest.mark.smoke
@STAGED_PARENT
@pytest.mark.parametrize(
    "local",
    [
        "keep.txt",
        "untracked.txt",
        "olddir/untracked.txt",
        pytest.param(
            "MOD.txt",
            marks=pytest.mark.skipif(
                sys.platform != "linux", reason="Requires case-sensitive filesystem"
            ),
        ),
    ],
    ids=[
        "an edit to a file the update leaves alone",
        "an untracked file",
        "an untracked file in a directory the update deletes",
        "an edit to a case variant of a file the update modifies",
    ],
)
def test_link_update_keeps_a_local_change_it_leaves_alone(
    new_lore_repo, staged_parent, local
):
    """A local change the new pin neither overwrites nor deletes stays as it is through the
    update, whatever the parent has staged."""
    parent_repo, link_repo, _, pin_two = make_parent_with_pin_move(new_lore_repo)
    if local == "MOD.txt":
        parent_repo.move(
            f"{DEFAULT_LINK_MOUNT}/mod.txt", f"{DEFAULT_LINK_MOUNT}/MOD.txt"
        )
    local_path = f"{DEFAULT_LINK_MOUNT}/{local}"
    parent_repo.write_files({local_path: "locally edited\n"})
    if staged_parent:
        stage_a_parent_edit(parent_repo)

    parent_repo.link_update(DEFAULT_LINK_MOUNT, pin=pin_two)

    assert link_pin(parent_repo, link_repo.get_id()) == pin_two
    assert read_text(parent_repo, local_path) == "locally edited\n", (
        "the update should keep the local change"
    )


@pytest.mark.smoke
@pytest.mark.parametrize("disable_branching", [False, True])
def test_link_add_refuses_a_repository_with_no_revision(
    new_lore_repo, disable_branching
):
    """A repository nothing was pushed to has nothing to mount, so `link add` refuses it before
    it creates a branch there or writes anything."""
    parent_repo = make_repo(new_lore_repo, {DEFAULT_PARENT_FILE: "baseline\n"})
    empty_repo: Lore = new_lore_repo()
    branches = remote_branch_entries(empty_repo)

    with pytest.raises(ImproperArgumentsError) as failure:
        parent_repo.link_add(
            DEFAULT_LINK_MOUNT,
            empty_repo.get_id(),
            "/",
            disable_branching=disable_branching,
        )

    assert failure.value.returncode == 3
    assert empty_repo.get_id() in error_line(failure)
    assert status_by_path(parent_repo) == {}
    assert not parent_repo.path_exists(DEFAULT_LINK_MOUNT)
    assert remote_branch_entries(empty_repo) == branches


_REFUSED_LINK_FILES = {
    "sub/test/inner.txt": "inner\n",
    "other/other.txt": "other\n",
    "file.txt": "file\n",
}


@pytest.mark.smoke
@pytest.mark.parametrize(
    "link_path, source_path, pin, refusal, returncode",
    [
        ("vendor/x", "not/pushed", None, FileNotFound, 82),
        ("vendor/x", "not/pushed", "first", FileNotFound, 82),
        ("vendor/x", "sub", "no-such-pin", RevisionNotFound, 88),
        ("vendor/x", "file.txt", None, ImproperArgumentsError, 3),
        ("occupied", "sub", None, PathExistChildrenLinkError, 3),
        ("untracked", "sub", None, PathExistChildrenLinkError, 3),
        ("untracked/loose.txt/sub", "sub", None, ImproperArgumentsError, 3),
    ],
    ids=[
        "a missing source path",
        "a missing source path at a pin",
        "an unresolvable pin",
        "a source path that is a file",
        "an occupied mount path",
        "a mount path holding untracked files",
        "a mount path below a file",
    ],
)
def test_link_add_refusal_leaves_the_linked_repository_branches_alone(
    new_lore_repo, link_path, source_path, pin, refusal, returncode
):
    """A refused `link add` on a branch the linked repository lacks creates no branch there, and
    a valid one afterwards creates it from the default branch's latest revision while the link
    pins the revision given. A source path the linked repository holds only on disk is looked up
    in the revision on the server, and the refusal says where it looked."""
    parent_repo = make_repo(
        new_lore_repo,
        {DEFAULT_PARENT_FILE: "baseline\n", "occupied/file.txt": "occupied\n"},
    )
    link_repo = make_repo(new_lore_repo, _REFUSED_LINK_FILES)
    first_pin = link_repo.branch_info().local_latest
    link_repo.write_commit_push("Move on", {"file.txt": "moved on\n"})
    default_latest = link_repo.branch_info().remote_latest
    link_repo.write_files({"not/pushed/local.txt": "local only\n"})
    parent_repo.branch_create("link-c")
    parent_repo.write_files({"untracked/loose.txt": "untracked\n"})

    with pytest.raises(refusal) as failure:
        parent_repo.link_add(
            link_path,
            link_repo.get_id(),
            source_path,
            pin=first_pin if pin == "first" else pin,
        )
    assert failure.value.returncode == returncode
    if refusal is FileNotFound:
        error = error_line(failure)
        revision = first_pin if pin == "first" else default_latest
        for expected in (source_path, link_repo.get_id(), revision):
            assert expected in error, error
    assert "link-c" not in remote_branches_by_name(link_repo)

    parent_repo.link_add("vendor/valid", link_repo.get_id(), "other", pin=first_pin)
    assert link_pin(parent_repo, link_repo.get_id()) == first_pin
    assert remote_branches_by_name(link_repo)["link-c"]["latest"] == default_latest


@pytest.mark.smoke
def test_scan_after_link_add_measures_no_linked_file(new_lore_repo):
    """`lore link add` records the modified time of every file it writes, so the first scan
    after it hashes no linked file, yet a same-size edit after it is still found."""
    parent_repo = make_repo(new_lore_repo, {DEFAULT_PARENT_FILE: "baseline\n"})
    link_repo = make_repo(new_lore_repo, SAME_SIZE_LINK_FILES)

    parent_repo.link_add(DEFAULT_LINK_MOUNT, link_repo.get_id(), "/")

    assert_scan_matches_linked_files_by_time(parent_repo)

    edited = f"{DEFAULT_LINK_MOUNT}/data/file0.bin"
    parent_repo.write_files({edited: "y" * 4096})

    entries = status_by_path(parent_repo, scan=True)
    linked = [
        path for path in entries if path.startswith(f"{DEFAULT_LINK_MOUNT}/data/")
    ]
    assert linked == [edited], entries
    assert entries[edited].get("action") == "keep", entries[edited]
    assert entries[edited].get("flagDirty"), entries[edited]


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform == "win32",
    reason="on the Windows CI's ReFS work volume, the first scan after a sync that adds a link"
    " can find a modified-time record that differs from the file the sync wrote",
)
def test_scan_after_syncing_a_link_add_measures_no_linked_file(new_lore_repo):
    """A sync to a revision that adds a link records the modified time of every file it
    clones into the mount, so the first scan after it hashes none."""
    parent_repo = make_repo(new_lore_repo, {DEFAULT_PARENT_FILE: "baseline\n"})
    link_repo = make_repo(new_lore_repo, SAME_SIZE_LINK_FILES)
    clone: Lore = parent_repo.clone()

    add_a_link(parent_repo, link_repo, link_path=DEFAULT_LINK_MOUNT)

    clone.sync()

    assert clone.file_exists(f"{DEFAULT_LINK_MOUNT}/data/file0.bin")
    assert_scan_matches_linked_files_by_time(clone)
