# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import json
import os

import pytest
from error_types import (
    INVALID_ARGUMENTS,
    ImproperArgumentsError,
    LocalChanges,
    NothingStagedError,
    NotSupportedError,
)
from link_helpers import (
    DEFAULT_LINK_MOUNT,
    MAPPED_BAR,
    MAPPED_FOO,
    REPLACED_LINK_FILES,
    add_a_link,
    assert_crr_clean,
    assert_link_put_back,
    build_nested_link_repos_at,
    diverge,
    dumped_id,
    error_line,
    link_entry,
    make_mapped_parent,
    make_parent_with_link,
    make_parent_with_links,
    make_repo,
    make_repo_renumbering_folder,
    mount_listing,
    names_path,
    remount,
    replace_mount_with_a_file,
)
from lore_parsers import parse_status_json
from test_utils import (
    has_staged_anchor,
    link_entries,
    read_text,
    registered_links,
    staged_revision,
    status_by_path,
)

from lore import Lore

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)


@pytest.mark.smoke
def test_link_reset(new_lore_repo):
    """Test resetting files within linked repositories."""
    source_file = "source-file.txt"
    repo = make_repo(new_lore_repo, {source_file: "source repository content\n"})

    link_file1 = "file1.txt"
    link_file2 = "file2.txt"
    link_subdir_file = "subdir/file3.txt"
    link_deep_file = "deep/path/file4.txt"
    link_repo = make_repo(
        new_lore_repo,
        {
            link_file1: "link file 1 original\n",
            link_file2: "link file 2 original\n",
            link_subdir_file: "link subdir file original\n",
            link_deep_file: "link deep file original\n",
        },
    )

    link_path = "linked"
    repo.link_add(link_path, link_repo.get_id(), "/")

    expected_file1 = f"{link_path}/{link_file1}"
    expected_file2 = f"{link_path}/{link_file2}"
    expected_subdir_file = f"{link_path}/{link_subdir_file}"
    expected_deep_file = f"{link_path}/{link_deep_file}"

    # Verify link files exist
    assert repo.compare_file(repo, expected_file1)
    assert repo.compare_file(repo, expected_file2)
    assert repo.compare_file(repo, expected_subdir_file)
    assert repo.compare_file(repo, expected_deep_file)

    repo.commit()
    repo.push()

    # Test 1: Reset a single modified file inside a link
    repo.write_files({expected_file1: "MODIFIED file 1\n"})

    repo.reset(expected_file1)

    content = read_text(repo, expected_file1)
    assert "MODIFIED" not in content, "File1 should be restored after reset"
    assert "link file 1 original" in content, "File1 should have original content"

    # Verify other files are unaffected
    assert "link file 2 original" in read_text(repo, expected_file2), (
        "File2 should be unaffected"
    )

    # Test 2: Reset a modified file in a link subdirectory
    repo.write_files({expected_subdir_file: "MODIFIED subdir file\n"})

    repo.reset(expected_subdir_file)

    content = read_text(repo, expected_subdir_file)
    assert "MODIFIED" not in content, "Subdir file should be restored after reset"
    assert "link subdir file original" in content, (
        "Subdir file should have original content"
    )

    # Test 3: Reset an entire linked subdirectory
    untracked_file = f"{link_path}/subdir/untracked.txt"
    repo.write_files(
        {
            expected_subdir_file: "MODIFIED subdir file again\n",
            untracked_file: "untracked file content\n",
        }
    )

    repo.reset(f"{link_path}/subdir")

    content = read_text(repo, expected_subdir_file)
    assert "MODIFIED" not in content, (
        "Subdir file should be restored after directory reset"
    )
    assert "link subdir file original" in content, (
        "Subdir file should have original content"
    )

    # Untracked file should still exist (purge is off)
    assert repo.file_exists(untracked_file), (
        "Untracked file should still exist without purge"
    )

    # Clean up untracked file
    repo.remove_file(untracked_file)

    # Test 4: Reset the entire link directory
    repo.write_files(
        {
            expected_file1: "MODIFIED file 1 for test 4\n",
            expected_file2: "MODIFIED file 2 for test 4\n",
            expected_deep_file: "MODIFIED deep file for test 4\n",
        }
    )

    repo.remove_file(expected_subdir_file)

    repo.reset(link_path)

    assert "link file 1 original" in read_text(repo, expected_file1), (
        "File1 should be restored after link reset"
    )

    assert "link file 2 original" in read_text(repo, expected_file2), (
        "File2 should be restored after link reset"
    )

    assert "link deep file original" in read_text(repo, expected_deep_file), (
        "Deep file should be restored after link reset"
    )

    assert repo.file_exists(expected_subdir_file), (
        "Deleted subdir file should be restored after link reset"
    )
    assert "link subdir file original" in read_text(repo, expected_subdir_file), (
        "Restored subdir file should have original content"
    )

    # Test 5: Reset entire repository traverses into links
    repo.write_files(
        {
            source_file: "MODIFIED source file\n",
            expected_file1: "MODIFIED file 1 for test 5\n",
        }
    )

    repo.reset(".")

    assert "source repository content" in read_text(repo, source_file), (
        "Source file should be restored after root reset"
    )

    assert "link file 1 original" in read_text(repo, expected_file1), (
        "Linked file should be restored after root reset"
    )

    # Test 6: Reset with purge removes untracked files in links
    untracked_link_file = f"{link_path}/untracked-purge.txt"
    repo.write_files({untracked_link_file: "untracked file for purge test\n"})

    assert repo.file_exists(untracked_link_file), (
        "Untracked file should exist before purge reset"
    )

    repo.reset(link_path, purge=True)

    assert not repo.file_exists(untracked_link_file), (
        "Untracked file should be deleted after purge reset"
    )

    # Test 7: Reset with multiple links
    second_link_file = "second-file.txt"
    second_link_repo = make_repo(
        new_lore_repo, {second_link_file: "second link file original\n"}
    )

    second_link_path = "other-link"
    repo.link_add(second_link_path, second_link_repo.get_id(), "/")

    expected_second_file = f"{second_link_path}/{second_link_file}"
    assert repo.compare_file(repo, expected_second_file)

    repo.commit()
    repo.push()

    # Modify files in both links
    repo.write_files(
        {
            expected_file1: "MODIFIED first link file\n",
            expected_second_file: "MODIFIED second link file\n",
        }
    )

    repo.reset(".")

    assert "link file 1 original" in read_text(repo, expected_file1), (
        "First link file should be restored after multi-link root reset"
    )

    assert "second link file original" in read_text(repo, expected_second_file), (
        "Second link file should be restored after multi-link root reset"
    )


def repository_snapshot(repo: Lore) -> tuple:
    """What a refused reset leaves as it found it: the files, the status, the links and the
    staged state."""
    return (
        repo.read_files(),
        status_by_path(repo),
        link_entries(repo),
        staged_revision(repo),
    )


def assert_reset_refused(repo: Lore, path: str | list[str], named: str, **kwargs):
    """`reset` of `path` is refused as invalid arguments, naming `named` as the staged node it
    would discard, and changes nothing."""
    before = repository_snapshot(repo)
    with pytest.raises(ImproperArgumentsError) as refused:
        repo.reset(path, **kwargs)
    assert refused.value.returncode == INVALID_ARGUMENTS, refused.value
    line = error_line(refused)
    assert names_path(line, named), line
    assert repository_snapshot(repo) == before


@pytest.mark.smoke
@pytest.mark.parametrize("layout", ["link", "nested", "repinned", "mapped"])
def test_link_reset_refuses_a_staged_file_inside_a_link(new_lore_repo, layout):
    """`reset` of a staged file inside a link, of a directory holding it, of each mount around it,
    of a directory above them or of the root refuses, as it does outside a link, naming the staged
    file, and changes no file, mark, pin or staged state, in a dry run too. An unstaged edit
    beside it still resets. That holds beside an add staged in the parent, in a link inside a
    link, in a link re-pinned and not yet committed to a revision that numbers the file's nodes
    differently, and in one of two mounts of a repository.
    """
    if layout == "nested":
        repo, _, _, outer_mount, inner_mount = build_nested_link_repos_at(
            new_lore_repo, "vendor/outer", "inner"
        )
        staged_directory = f"{inner_mount}/c-data"
        staged_file = f"{staged_directory}/inner.txt"
        edited_file = f"{outer_mount}/b-root.txt"
        above = [inner_mount, outer_mount, "vendor", "."]
    elif layout == "repinned":
        link_repo, first_pin, second_pin = make_repo_renumbering_folder(new_lore_repo)
        repo = make_repo(new_lore_repo, {"parent.txt": "parent\n"})
        add_a_link(repo, link_repo, link_path="linked", pin=first_pin)
        repo.link_update("linked", pin=second_pin)
        staged_directory = "linked/sub"
        staged_file = f"{staged_directory}/a.txt"
        edited_file = "parent.txt"
        above = ["linked", "."]
    elif layout == "mapped":
        repo, _ = make_mapped_parent(new_lore_repo)
        staged_directory = MAPPED_FOO
        staged_file = f"{MAPPED_FOO}/f1.txt"
        edited_file = f"{MAPPED_BAR}/b1.txt"
        above = ["a", "."]
    else:
        repo, _link_repo = make_parent_with_link(
            new_lore_repo,
            DEFAULT_LINK_MOUNT,
            {"dir/staged.txt": "original\n", "edited.txt": "original\n"},
        )
        staged_directory = f"{DEFAULT_LINK_MOUNT}/dir"
        staged_file = f"{staged_directory}/staged.txt"
        edited_file = f"{DEFAULT_LINK_MOUNT}/edited.txt"
        above = [DEFAULT_LINK_MOUNT, "vendor"]
        repo.write_files({"parent.txt": "parent\n"})
        repo.stage("parent.txt")
    files = repo.read_files()

    repo.write_files({staged_file: "staged edit\n", edited_file: "unstaged edit\n"})
    repo.stage(staged_file)
    repo.reset(edited_file)

    for path in (staged_file, staged_directory, *above):
        for dry_run in (True, False):
            assert_reset_refused(repo, path, staged_file, dry_run=dry_run)

    assert repo.read_files() == {**files, staged_file: "staged edit\n"}
    assert status_by_path(repo)[staged_file]["flagStaged"]


@pytest.mark.smoke
def test_link_reset_refuses_to_discard_a_merge_in_progress_inside_a_link(new_lore_repo):
    """`reset` of the root refuses where a merge is in progress inside a link, naming the mount,
    and changes nothing."""
    repo, _ = make_parent_with_link(new_lore_repo)
    repo.branch_create("feature")
    repo.write_commit_push(
        "Add through the link", {f"{DEFAULT_LINK_MOUNT}/feature.txt": "feature\n"}
    )
    repo.branch_switch("main")
    repo.branch_merge_start("feature", link=DEFAULT_LINK_MOUNT, no_commit=True)

    assert_reset_refused(repo, ".", DEFAULT_LINK_MOUNT)

    assert repo.read_files()[f"{DEFAULT_LINK_MOUNT}/feature.txt"] == "feature\n"


@pytest.mark.smoke
def test_link_reset_of_a_file_added_inside_a_link_keeps_a_dirty_add_and_refuses_a_staged_one(
    new_lore_repo,
):
    """`reset` of a file marked dirty as added inside a link drops its mark and keeps the file,
    which `--purge` deletes, as outside a link; a staged add there is refused and stays staged.

    The parent holds more nodes than the linked repository, so the added file's node id
    also numbers a committed file in the parent.
    """
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        "linked",
        parent_files={f"parent{i}.txt": f"parent {i}\n" for i in range(6)},
    )
    staged_file = "linked/staged.txt"
    dirty_file = "linked/dirty.txt"
    purged_file = "linked/purged.txt"
    repo.write_files(
        {staged_file: "staged\n", dirty_file: "dirty\n", purged_file: "purged\n"}
    )
    repo.stage(staged_file)
    repo.dirty([dirty_file, purged_file])
    status = status_by_path(repo)

    assert_reset_refused(repo, staged_file, staged_file)
    repo.reset(dirty_file)
    repo.reset(purged_file, purge=True)

    files = repo.read_files()
    assert (files[staged_file], files[dirty_file]) == ("staged\n", "dirty\n")
    assert purged_file not in files
    after = status_by_path(repo)
    assert after.keys() == status.keys() - {dirty_file, purged_file}
    assert after[staged_file] == status[staged_file]


@pytest.mark.smoke
def test_link_reset_last_merged_refuses_a_file_inside_a_link(new_lore_repo):
    """`reset --last-merged-from` refuses a file inside a link, at the merge and after it, and
    leaves the working tree as it was.

    The linked file's node id also numbers parent files that a merge changed, so the file's
    history must not be read in the parent's tree.
    """
    parent_files = {f"parent{i}.txt": f"parent {i}\n" for i in range(6)}
    repo, _link_repo = make_parent_with_link(
        new_lore_repo, "linked", parent_files=parent_files
    )
    diverge(
        repo,
        {"linked/linked.txt": "feature\n"},
        {path: "main\n" for path in parent_files},
        "Edit the linked file",
        "Edit the parent",
        branch="feature",
    )
    repo.branch_switch("feature")
    repo.branch_merge("main")
    files = repo.read_files()

    with pytest.raises(NotSupportedError):
        repo.reset("linked/linked.txt", last_merged_from="main")
    assert repo.read_files() == files

    repo.write_commit_push(
        "Edit the parent after the merge", {"parent0.txt": "after\n"}
    )
    files = repo.read_files()

    with pytest.raises(NotSupportedError):
        repo.reset("linked/linked.txt", last_merged_from="main")
    assert repo.read_files() == files
    assert files["linked/linked.txt"] == "feature\n"


@pytest.mark.smoke
def test_link_reset_last_merged_refuses_an_edit_staged_inside_a_link(new_lore_repo):
    """`reset --last-merged-from` of a directory holding a mount refuses an edit staged inside the
    link, naming it, and changes nothing, as a reset to a named revision does."""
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
    repo.write_files({"dir/linked/file1.txt": "staged\n"})
    repo.stage("dir/linked/file1.txt")

    assert_reset_refused(
        repo, "dir", "dir/linked/file1.txt", last_merged_from="main"
    )


@pytest.mark.smoke
def test_link_reset_purge_ignores_a_directory_rule_naming_the_mount(new_lore_repo):
    """`lore reset --purge .` restores the committed content mounted at a link and
    deletes the untracked files in the mount and beside it, whatever the ignore
    rules say, even one naming the mount as a directory.
    """
    outside_file = "outside.txt"
    link_file = "inside.txt"
    link_path = "linked"
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {link_file: "inside original\n"},
        {outside_file: "outside original\n"},
    )

    mounted_file = f"{link_path}/{link_file}"
    assert repo.compare_file(repo, mounted_file)

    with repo.open_file(repo.ignore_file(), "w+") as ignore_file:
        ignore_file.write(f"/{link_path}/\n*.tmp\n")

    repo.write_files(
        {mounted_file: "inside modified\n", outside_file: "outside modified\n"}
    )
    untracked = [f"{link_path}/untracked.txt", f"{link_path}/build.tmp", "build.tmp"]
    repo.write_files({path: "untracked\n" for path in untracked})

    repo.reset(".", purge=True)

    assert "outside original" in read_text(repo, outside_file), (
        "Reset should restore a committed file"
    )
    assert "inside original" in read_text(repo, mounted_file), (
        "Reset should restore the committed file mounted at the link"
    )
    for path in untracked:
        assert not repo.file_exists(path), f"The purge kept the untracked {path}"


@pytest.mark.smoke
def test_link_reset_puts_back_the_spelling_of_a_mount(new_lore_repo):
    """`lore reset .` renames a link's mount the working tree holds in another case
    back to the spelling the revision holds, with the linked content in it."""
    repo, _link_repo = make_parent_with_link(
        new_lore_repo, "Linked", {"inside.txt": b"inside"}, {"outside.txt": b"outside"}
    )

    repo.move("Linked", "linked.tmp")
    repo.move("linked.tmp", "linked")

    repo.reset(".")

    entries = sorted(entry for entry in os.listdir(repo.path) if entry != ".lore")
    assert entries == ["Linked", "outside.txt"], (
        f"reset should put back the mount's spelling, left {entries}"
    )
    assert mount_listing(repo, "Linked") == ["inside.txt"]
    with repo.open_file("Linked/inside.txt", "rb") as f:
        assert f.read() == b"inside"


@pytest.mark.smoke
def test_link_sync_moves_a_mount_held_in_another_case(new_lore_repo):
    """A sync of a link's mount renamed in case alone renames the mount a working tree
    holds in a third spelling, with the linked content in it, rather than mounting it
    beside."""
    repo, _link_repo = make_parent_with_link(
        new_lore_repo, "Linked", {"inside.txt": b"inside"}, {"outside.txt": b"outside"}
    )
    other: Lore = repo.clone()

    repo.move("Linked", "linked.tmp")
    repo.move("linked.tmp", "LINKED")
    repo.stage(scan=True, case="rename")
    repo.commit()
    repo.push()

    other.move("Linked", "linked.tmp")
    other.move("linked.tmp", "linked")

    other.sync()

    entries = sorted(entry for entry in os.listdir(other.path) if entry != ".lore")
    assert entries == ["LINKED", "outside.txt"], (
        f"the sync should move the mount to the revision's spelling, left {entries}"
    )
    assert mount_listing(other, "LINKED") == ["inside.txt"]


# ---------------------------------------------------------------------------
# Reset for added/removed/updated links.
# ---------------------------------------------------------------------------


@pytest.mark.smoke
def test_link_reset_staged_add(new_lore_repo):
    """`lore file reset` undoes a staged-add link: registry, on-disk content,
    and parent state are restored to pre-add. The summary counts the node it
    reset, and a second reset is a no-op."""
    source_files = ["a.txt", "nested/b.txt"]
    link_path = "linked"
    main_repo, source_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {path: f"link source content for {path}\n" for path in source_files},
        {"main.txt": "initial content\n"},
        commit=False,
    )
    expected = [f"{link_path}/{p}" for p in source_files]

    for p in expected:
        assert main_repo.file_exists(p), f"Pre-reset: expected {p} on disk"
    assert registered_links(main_repo) == {link_path: source_repo.get_id()}

    output = main_repo.reset(link_path, json=True)

    events = [json.loads(line) for line in output.splitlines() if line.strip()]
    reset_end = next(e for e in events if e.get("tagName") == "fileResetEnd")
    count = reset_end["data"]["count"]
    total = (
        count["directoryResetCount"]
        + count["directoryDeleteCount"]
        + count["fileResetCount"]
        + count["fileDeleteCount"]
    )
    assert total >= 1, f"Reset of a staged link must count the reset, got: {count}"

    for repeated in [False, True]:
        if repeated:
            main_repo.reset(link_path)
        assert_crr_clean(
            main_repo,
            expected_files_present=["main.txt"],
            expected_files_absent=expected,
            expected_links={},
        )


@pytest.mark.smoke
def test_link_reset_staged_add_into_existing_directory(new_lore_repo):
    """If the link path was a committed directory before `link add`, reset
    restores the empty directory rather than removing it."""
    main_repo = make_repo(new_lore_repo, {"main.txt": "initial content\n"})
    source_repo = make_repo(new_lore_repo, {"a.txt": "link source content\n"})

    # Commit an empty directory at the link path so it predates the link add.
    link_path = "linked"
    main_repo.make_dirs(link_path)
    main_repo.stage(scan=True)
    main_repo.commit("add empty linked directory")
    main_repo.push()

    main_repo.link_add(link_path, source_repo.get_id(), "/")
    assert main_repo.file_exists(f"{link_path}/a.txt")

    main_repo.reset(link_path)

    assert_crr_clean(
        main_repo,
        expected_files_present=["main.txt"],
        expected_files_absent=[f"{link_path}/a.txt"],
        expected_links={},
    )
    assert main_repo.path_exists(link_path), (
        "Pre-existing committed directory must survive reset"
    )


@pytest.mark.smoke
def test_link_unstage_of_an_add_over_a_committed_directory_leaves_nothing(
    new_lore_repo,
):
    """Unstaging a link added over a committed empty directory takes back the directory's staged
    delete with its dirty flags: the directory stays, and no staged state is left."""
    main_repo = make_repo(new_lore_repo, {"main.txt": "initial content\n"})
    source_repo = make_repo(new_lore_repo, {"a.txt": "link source content\n"})
    link_path = "linked"
    main_repo.make_dirs(link_path)
    main_repo.stage(scan=True)
    main_repo.commit("add empty linked directory")
    main_repo.push()
    main_repo.link_add(link_path, source_repo.get_id(), "/")

    main_repo.unstage(link_path)

    entries = status_by_path(main_repo)
    assert entries == {}, f"Expected nothing staged or dirty, got: {entries}"
    assert not has_staged_anchor(main_repo), (
        "Expected the unstage to leave no staged state"
    )
    assert main_repo.path_exists(link_path), "the committed directory stays"


@pytest.mark.smoke
def test_link_reset_staged_add_creates_parent_directories(new_lore_repo):
    """If `link add` had to auto-stage parent directories, reset removes
    both the link and the auto-staged parents."""
    link_path = "deep/parent/chain/linked"
    main_repo, source_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"a.txt": "link source content\n"},
        {"main.txt": "initial content\n"},
        commit=False,
    )

    staged_paths = {e["path"] for e in parse_status_json(main_repo.status(json=True))}
    assert any(p.startswith("deep") for p in staged_paths), (
        f"Auto-staged parents should be visible in pre-reset status, got: {staged_paths}"
    )

    main_repo.reset(link_path)

    assert_crr_clean(
        main_repo,
        expected_files_present=["main.txt"],
        expected_files_absent=[f"{link_path}/a.txt"],
        expected_links={},
    )
    assert not main_repo.path_exists("deep"), (
        "Parent chain that didn't exist before the link must be gone"
    )


@pytest.mark.smoke
def test_link_reset_staged_remove(new_lore_repo):
    """`lore file reset` of a staged-remove link restores the registry, the
    link node, and re-materializes content on disk, without touching an
    unrelated committed link."""
    source_files = ["a.txt", "nested/b.txt"]
    link_path = "linked"
    unrelated_link = "linkB"
    main_repo, (source_repo, unrelated_repo) = make_parent_with_links(
        new_lore_repo,
        {
            link_path: {
                path: f"link source content for {path}\n" for path in source_files
            },
            unrelated_link: {"b.txt": "link source content\n"},
        },
        {"main.txt": "initial content\n"},
    )
    expected = [f"{link_path}/{p}" for p in source_files]

    main_repo.link_remove(link_path)
    for p in expected:
        assert not main_repo.file_exists(p), (
            f"Pre-reset: expected {p} absent after link_remove"
        )

    main_repo.reset(link_path)

    assert_crr_clean(
        main_repo,
        expected_files_present=["main.txt", *expected, f"{unrelated_link}/b.txt"],
        expected_files_absent=[],
        expected_links={
            link_path: source_repo.get_id(),
            unrelated_link: unrelated_repo.get_id(),
        },
    )
    for p in expected:
        source_relative = p.removeprefix(f"{link_path}/")
        assert main_repo.compare_file(
            source_repo, p, other_file_path=source_relative
        ), f"Restored content of {p} must match source repo content"


@pytest.mark.smoke
@pytest.mark.parametrize("source_path", ["/", "sub"], ids=["root", "folder"])
def test_link_reset_puts_back_a_link_a_file_replaced(new_lore_repo, source_path):
    """`reset` of a link whose mount a file not staged replaced puts the link back, in the
    registry and on disk, exposing what the link mounts."""
    parent, link_repo = replace_mount_with_a_file(
        new_lore_repo, REPLACED_LINK_FILES, source_path, False
    )

    parent.reset("shared")

    assert_link_put_back(parent, link_repo, source_path)


@pytest.mark.smoke
@pytest.mark.parametrize("source_path", ["/", "sub"], ids=["root", "folder"])
def test_link_forced_unstage_puts_back_a_link_a_staged_file_replaced(
    new_lore_repo, source_path
):
    """`reset` of a link whose mount a staged file replaced refuses, naming the file, and changes
    nothing; a forced `unstage` of it puts the link back, in the registry and on disk, and
    discards the file's add."""
    parent, link_repo = replace_mount_with_a_file(
        new_lore_repo, REPLACED_LINK_FILES, source_path, True
    )

    assert_reset_refused(parent, "shared", "shared")
    parent.unstage("shared", force=True)

    assert_link_put_back(parent, link_repo, source_path)


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("change", "refused"),
    [
        ("add-edited", True),
        ("add-untracked", False),
        ("replaced", True),
        ("removed-then-folder", False),
        ("added-then-replaced", False),
        ("relinked-edited", True),
        ("relinked-in-the-way", True),
    ],
)
def test_link_unstage_keeps_local_work_at_the_mount(new_lore_repo, change, refused):
    """`unstage` of a staged link change keeps the local work standing at the mount: it refuses
    where restoring the link would overwrite that work, changing nothing, and otherwise leaves it
    in place."""
    parent, _link_repo = make_parent_with_link(
        new_lore_repo,
        "shared",
        {"linked.txt": "linked\n"},
        commit=change in ("replaced", "removed-then-folder")
        or change.startswith("relinked"),
    )

    local = {
        "add-edited": "shared/linked.txt",
        "add-untracked": "shared/own.txt",
        "replaced": "shared",
        "removed-then-folder": "shared/own.txt",
        "added-then-replaced": "shared",
        "relinked-edited": "shared/other.txt",
        "relinked-in-the-way": "shared/linked.txt",
    }[change]
    if change == "removed-then-folder":
        parent.link_remove("shared")
    if change.startswith("relinked"):
        other_repo = make_repo(new_lore_repo, {"other.txt": "other\n"})
        remount(parent, "shared", other_repo.get_id(), "/", None)
    if local == "shared":
        parent.rmtree("shared")
    parent.write_files({local: "local\n"})
    if change in (
        "replaced",
        "removed-then-folder",
        "added-then-replaced",
        "relinked-edited",
    ):
        parent.stage("shared", scan=True)

    files = parent.read_files()

    if refused:
        with pytest.raises(LocalChanges):
            parent.unstage("shared")
        assert parent.read_files() == files
    else:
        parent.unstage("shared")
    assert read_text(parent, local) == "local\n", f"unstage must keep {local}"


@pytest.mark.smoke
def test_link_reset_staged_update(new_lore_repo):
    """`reset` of a mount whose pin change is staged, with a file edited and marked dirty inside
    the link since, restores the committed pin, the registry and the file, re-realizes the content
    of the committed pin, and leaves nothing staged or dirty."""
    main_repo = make_repo(new_lore_repo, {"main.txt": "initial content\n"})
    source_repo = make_repo(new_lore_repo, {"v1.txt": "v1\n"})
    source_repo.branch_create("feature")
    source_repo.write_commit_push("v2", {"v2.txt": "v2\n"})
    link_path = "linked"
    add_a_link(main_repo, source_repo, link_path=link_path, pin="main@LATEST")
    committed = link_entries(main_repo)
    main_repo.link_update(link_path, pin="feature@LATEST")
    assert main_repo.file_exists(f"{link_path}/v2.txt")
    main_repo.write_files({f"{link_path}/v1.txt": "edit\n"})
    main_repo.dirty(f"{link_path}/v1.txt")

    main_repo.reset(link_path)

    assert_crr_clean(
        main_repo,
        expected_files_present=["main.txt", f"{link_path}/v1.txt"],
        expected_files_absent=[f"{link_path}/v2.txt"],
        expected_links={link_path: source_repo.get_id()},
    )
    assert read_text(main_repo, f"{link_path}/v1.txt") == "v1\n"
    assert link_entries(main_repo) == committed
    assert not has_staged_anchor(main_repo)


@pytest.mark.smoke
def test_link_branching_change_commits(new_lore_repo):
    """A link added back at the same pin with branching disabled commits as a fixed link, which a
    clone of the pushed revision holds; adding it back the same way again stages nothing to
    commit."""
    link_path = "linked/repo"
    parent, link_repo = make_parent_with_link(new_lore_repo, link_path)

    remount(parent, link_path, link_repo.get_id(), "/", None, disable_branching=True)
    assert status_by_path(parent)[link_path]["flagStaged"]
    parent.commit("Make the link fixed")
    parent.push()

    entry = link_entry(parent, link_path)
    assert (entry["tracking"], entry["flags"]) == (False, 1)
    assert link_entry(parent.clone(), link_path) == entry

    remount(parent, link_path, link_repo.get_id(), "/", None, disable_branching=True)
    with pytest.raises(NothingStagedError):
        parent.commit("Nothing to commit")


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("change", "undo"),
    [
        ("replaced", "unstage"),
        ("edited-inside", "reset"),
        ("edited-inside", "forced-unstage-of-both"),
        ("removed-again", "unstage"),
    ],
)
def test_link_undo_puts_back_a_link_replaced_by_another_repository(
    new_lore_repo, change, undo
):
    """`unstage` and `reset` of a link replaced by one to another repository put the original
    link back at its committed pin, in the registry and on disk: over a change staged inside the
    replacement that a forced `unstage` discards, or that `reset` refuses to discard until it is
    unstaged, and after the replacement is removed again."""
    link_path = "linked/repo"
    parent, _ = make_parent_with_link(new_lore_repo, link_path)
    committed = link_entry(parent, link_path)
    files = parent.read_files()
    other_repo = make_repo(new_lore_repo, {"other.txt": "other\n"})
    remount(parent, link_path, other_repo.get_id(), "/", None)
    inside = f"{link_path}/other.txt"
    if change == "edited-inside":
        parent.write_files({inside: "local\n"})
        parent.stage(inside, scan=True)
    elif change == "removed-again":
        parent.link_remove(link_path)

    if undo == "reset":
        assert_reset_refused(parent, link_path, inside)
        parent.unstage(inside)
        parent.reset(link_path)
    elif undo == "forced-unstage-of-both":
        parent.unstage([inside, link_path], force=True)
    else:
        parent.unstage(link_path)

    assert link_entry(parent, link_path) == committed
    assert parent.read_files() == files
    assert_crr_clean(parent, [], [], {link_path: committed["link"]})


@pytest.mark.smoke
def test_link_reset_root_handles_staged_link_changes(new_lore_repo):
    """Root reset (`reset(".")`) traverses into the link node and reverts
    a staged add/remove/update there."""
    # --- staged-add ---
    # Nested, so the removal stages the directory above the mount too.
    link_path = "vendor/linked"
    main_repo, source_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"a.txt": "link source content\n"},
        {"main.txt": "initial content\n"},
        commit=False,
    )
    main_repo.reset(".")
    assert_crr_clean(
        main_repo,
        expected_files_present=["main.txt"],
        expected_files_absent=[f"{link_path}/a.txt"],
        expected_links={},
    )

    # --- staged-remove ---
    add_a_link(main_repo, source_repo, link_path=link_path)
    main_repo.link_remove(link_path)
    main_repo.reset(".")
    assert_crr_clean(
        main_repo,
        expected_files_present=["main.txt", f"{link_path}/a.txt"],
        expected_files_absent=[],
        expected_links={link_path: source_repo.get_id()},
    )

    # --- staged-update ---
    source_repo.branch_create("feature")
    source_repo.write_commit_push("feature a", {"a.txt": "feature a\n"})

    pre_link_list = link_entries(main_repo)
    main_repo.link_update(link_path, pin="feature@LATEST")
    main_repo.reset(".")
    assert_crr_clean(
        main_repo,
        expected_files_present=["main.txt", f"{link_path}/a.txt"],
        expected_files_absent=[],
        expected_links={link_path: source_repo.get_id()},
    )
    assert link_entries(main_repo) == pre_link_list, (
        "Registry must match pre-update after root reset"
    )


@pytest.mark.smoke
@pytest.mark.parametrize("change", ["added", "relinked"])
def test_dry_run_unstage_and_reset_keep_a_staged_link_change(new_lore_repo, change):
    """`unstage --dry-run` and `reset --dry-run` of a staged link addition, or of a link replaced
    by one to another repository holding the same path, keep the staged link and its files, where
    `unstage` without it puts back what the current revision holds."""
    repo = make_repo(new_lore_repo, {"a.txt": "a\n"})
    link_repo = make_repo(new_lore_repo, {"linked.txt": "linked\n"})
    if change == "relinked":
        add_a_link(repo, link_repo, link_path="lnk")
    committed = (link_entries(repo), repo.read_files())
    if change == "relinked":
        other_repo = make_repo(new_lore_repo, {"linked.txt": "other\n"})
        remount(repo, "lnk", other_repo.get_id(), "/", None)
    else:
        repo.link_add("lnk", link_repo.get_id(), "/")
    staged = (link_entries(repo), repo.read_files())

    repo.unstage("lnk", dry_run=True)
    repo.reset("lnk", dry_run=True)
    repo.reset(dry_run=True)

    assert (link_entries(repo), repo.read_files()) == staged

    repo.unstage("lnk")

    assert (link_entries(repo), repo.read_files()) == committed


@pytest.mark.smoke
def test_link_reset_of_a_linked_path_leaves_a_parent_move_beside_a_deleted_node(
    new_lore_repo,
):
    """A reset of a path inside a link resets the linked file and keeps the parent's dirty move
    onto a deleted node of the same name, though both repositories number that node alike."""
    # README.txt is the only file of the parent's first revision, as of the linked repository's,
    # so both number it alike; b.txt follows in a revision of its own.
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        parent_files={"README.txt": "parent\n"},
        link_files={"README.txt": "linked\n"},
    )
    repo.write_commit_push("Add b.txt", {"b.txt": "moved\n"})
    linked = f"{DEFAULT_LINK_MOUNT}/README.txt"
    assert dumped_id(repo, "README.txt") == dumped_id(repo, linked)
    repo.remove_file("README.txt")
    repo.dirty("README.txt")
    os.rename(os.path.join(repo.path, "b.txt"), os.path.join(repo.path, "README.txt"))
    repo.dirty_move("b.txt", "README.txt")
    status = parse_status_json(repo.status(json=True))
    repo.write_files({linked: "local\n"})

    repo.file_reset(linked)

    files = repo.read_files()
    assert files[linked] == "linked\n"
    assert files["README.txt"] == "moved\n"
    assert "b.txt" not in files
    assert parse_status_json(repo.status(json=True)) == status
    assert ("README.txt", "move", "b.txt") in {
        (entry["path"], entry["action"], entry["fromPath"]) for entry in status
    }


@pytest.mark.smoke
def test_link_reset_refuses_a_staged_directory_move_before_putting_back_a_staged_link(
    new_lore_repo,
):
    """`reset` of a directory staged as moved and of a link staged as added refuses the move and
    changes nothing: the link stays staged, and its files stay on disk."""
    repo, _ = make_parent_with_link(new_lore_repo, parent_files={"old-dir/a.txt": "a\n"})
    other = new_lore_repo(repo.name + "_other")
    other.write_commit_push(None, {"other.txt": "other\n"})
    repo.move("old-dir", "new-dir")
    repo.file_stage_move("old-dir", "new-dir")
    repo.link_add("added", other.get_id(), "/")

    assert_reset_refused(repo, ["new-dir", "added"], "new-dir/a.txt")


@pytest.mark.smoke
def test_link_reset_inside_a_link_of_a_layer_puts_back_the_file_and_the_layer_pin(new_lore_repo):
    """`reset` of a file edited inside a link the layer's repository holds puts back the file, and
    leaves nothing to stage, nor a layer pin moved."""
    repo = new_lore_repo()
    repo.write_commit_push(None, {"main.txt": "main\n"})
    linked = new_lore_repo(repo.name + "_linked")
    linked.write_commit_push(None, {"linked.txt": "linked\n"})
    layer = new_lore_repo(repo.name + "_layer")
    layer.write_commit_push(None, {"lay/layer.txt": "layer\n"})
    add_a_link(layer, linked, link_path="lay/lib")
    repo.layer_add("lay", layer, "lay/")
    layers = repo.run(["layer", "list"])
    repo.write_files({"lay/lib/linked.txt": "edited\n"})
    assert status_by_path(repo, scan=True)["lay/lib/linked.txt"]["flagDirty"]

    repo.reset("lay/lib/linked.txt")

    assert read_text(repo, "lay/lib/linked.txt") == "linked\n"
    assert status_by_path(repo, scan=True) == {}
    assert repo.run(["layer", "list"]) == layers


@pytest.mark.smoke
def test_link_reset_through_one_mount_of_a_folder_mounted_twice_keeps_the_other_copy_marked(
    new_lore_repo,
):
    """`reset` of a file through one of two mounts of one folder, which a merge of two branches
    each linking it brings together, restores that copy, and the other copy keeps its edit and
    its dirty marker."""
    parent = make_repo(new_lore_repo, {"root.txt": "root\n"})
    source = make_repo(new_lore_repo, {"a.txt": "a\n"})
    parent.branch_create("feature")
    add_a_link(parent, source, link_path="right")
    parent.branch_switch("main")
    add_a_link(parent, source, link_path="left")
    parent.branch_merge_start("feature", message="Merge the second mount")
    parent.write_files({"left/a.txt": "left edit\n", "right/a.txt": "right edit\n"})
    parent.dirty(["left/a.txt", "right/a.txt"])

    parent.reset("left/a.txt")

    assert read_text(parent, "left/a.txt") == "a\n"
    assert read_text(parent, "right/a.txt") == "right edit\n"
    assert status_by_path(parent)["right/a.txt"]["flagDirty"]


def write_view(scratch_dir, lines: str) -> str:
    """A view file holding `lines`, beside the test's repositories."""
    view = os.path.join(scratch_dir("view", create=True), "view.txt")
    with open(view, "w") as view_file:
        view_file.write(lines)
    return view


@pytest.mark.smoke
def test_link_reset_skips_a_staged_file_the_view_excludes_unless_forced(
    new_lore_repo, scratch_dir
):
    """`reset .` under a view restores an edit the view keeps and leaves staged a file the view
    excludes, which the walk skips; a forced reset, which walks past the view, refuses it."""
    repo = make_repo(new_lore_repo, {"In/a.txt": "a\n", "Out/b.txt": "b\n"})
    clone = repo.clone(view=write_view(scratch_dir, "/Out/\n"))
    clone.write_files({"Out/b.txt": "staged\n"})
    clone.stage("Out/b.txt", force=True)
    clone.write_files({"In/a.txt": "edited\n"})
    clone.dirty("In/a.txt")

    clone.reset(".")

    assert read_text(clone, "In/a.txt") == "a\n"
    status = status_by_path(clone, force=True)
    assert "In/a.txt" not in status, status
    assert status["Out/b.txt"]["flagStaged"], status
    assert_reset_refused(clone, ".", "Out/b.txt", force=True)
