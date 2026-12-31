# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import os
import shutil
import stat
import sys

import pytest
from error_types import (
    DIVERGENT,
    INTERNAL,
    LocalChanges,
    LoreException,
    NotSupportedError,
    UnresolvedConflictError,
)
from link_helpers import (
    assert_link_on_branch,
    assert_mount_exposes,
    delete_commit_push,
    diverge,
    link_pin,
    link_pin_at,
    make_parent_with_link,
    make_parent_with_remount,
    make_repo,
    replace_folder_with_a_link,
    setup_link_merge_conflict,
    update_link,
)
from lore_parsers import find_status_entry, parse_jsonl, parse_status_json
from test_nested_repository import _create_nested_repository
from test_sync import NODES_PER_BLOCK
from test_utils import assert_in_sync, has_pending_merge, read_text, registered_links

from lore import Lore

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)


@pytest.mark.smoke
def test_link_merge_specific(new_lore_repo):
    """Merge only a specific linked repository via --link."""
    link_path = "linked/repo"
    urc, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link repo base content\n",
        },
        {
            "main-file.txt": "main repo base content\n",
        },
    )

    diverge(
        urc,
        {
            "feature-main-file.txt": "feature branch main repo addition\n",
            f"{link_path}/feature-link-file.txt": "feature branch link repo addition\n",
        },
        {"main-only-file.txt": "main branch only addition\n"},
    )

    # Merge only the specific linked repo (auto-commit)
    urc.branch_merge_start(
        "feature-branch",
        link=link_path,
        message="Merge feature-branch linked repo only",
    )
    urc.push()

    # Verify: linked repo additions from feature branch are applied
    assert urc.file_exists(f"{link_path}/feature-link-file.txt"), (
        "Feature branch link repo file should be present after link-specific merge"
    )

    # Verify: main repo additions from feature branch are NOT present
    assert not urc.file_exists("feature-main-file.txt"), (
        "Feature branch main repo file should NOT be present after link-only merge"
    )

    # Verify link pin was updated via link list
    assert registered_links(urc) == {link_path: link_repo.get_id()}, (
        "Link should still be in the link list after merge"
    )
    assert_link_on_branch(urc, link_path, link_repo, "main")

    assert_in_sync(urc)


@pytest.mark.smoke
def test_link_merge_sequential(new_lore_repo):
    """Two sequential link merges from the same feature branch work correctly."""
    link_path = "linked/repo"
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link content\n",
        },
        {
            "main-file.txt": "main content\n",
        },
    )

    # Create feature branch and add first file
    repo.branch_create("feature-branch")
    repo.write_commit_push(
        "First feature commit", {f"{link_path}/first.txt": "first feature file\n"}
    )

    # First link merge
    repo.branch_switch("main")
    repo.branch_merge_start(
        "feature-branch", link=link_path, message="First link merge"
    )
    repo.push()

    assert repo.file_exists(f"{link_path}/first.txt"), "First file should be present"

    # Add second file on feature branch
    repo.branch_switch("feature-branch")
    repo.write_commit_push(
        "Second feature commit", {f"{link_path}/second.txt": "second feature file\n"}
    )

    # Second link merge
    repo.branch_switch("main")
    repo.branch_merge_start(
        "feature-branch", link=link_path, message="Second link merge"
    )
    repo.push()

    assert repo.file_exists(f"{link_path}/first.txt"), (
        "First file should still be present after second merge"
    )
    assert repo.file_exists(f"{link_path}/second.txt"), (
        "Second file should be present after second merge"
    )

    assert_in_sync(repo)


@pytest.mark.smoke
def test_link_merge_over_a_change_staged_in_the_link(new_lore_repo):
    """A link merge succeeds where a change staged inside the link pins the link at a revision
    that is not committed yet."""
    link_path = "linked/repo"
    repo, _ = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link content\n",
        },
        {
            "main-file.txt": "main content\n",
        },
    )

    repo.branch_create("feature-branch")
    repo.branch_switch("main")
    repo.write_commit_push(
        "Main commit", {f"{link_path}/main-link-file.txt": "main content\n"}
    )

    repo.branch_switch("feature-branch")
    repo.write_files({f"{link_path}/staged-file.txt": "staged on feature\n"})
    repo.stage(f"{link_path}/staged-file.txt")

    repo.branch_merge_start("main", link=link_path, no_commit=True)

    assert repo.file_exists(f"{link_path}/main-link-file.txt"), (
        "The merge brings in the main branch's file"
    )
    assert read_text(repo, f"{link_path}/staged-file.txt") == "staged on feature\n", (
        "The staged file stays as it was staged"
    )


@pytest.mark.smoke
def test_second_link_merge_over_a_pending_one_keeps_its_conflict(new_lore_repo):
    """A pending link merge pins the link at a revision that is not committed yet. A link merge
    started over it still reports the conflict between the two branches' changes to one file."""
    link_path = "linked/repo"
    file_path = f"{link_path}/link-file.txt"
    repo, _ = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "base\n",
        },
        {
            "main-file.txt": "main content\n",
        },
    )

    repo.branch_create("feature-branch")
    repo.write_commit_push("First feature change", {file_path: "feature one\n"})

    repo.branch_switch("main")
    repo.branch_create("release-branch")
    repo.branch_merge_start(
        "feature-branch", link=link_path, message="Release takes the first change"
    )
    repo.push()
    repo.write_commit_push("Release change", {file_path: "release\n"})

    repo.branch_switch("feature-branch")
    repo.write_commit_push("Second feature change", {file_path: "feature two\n"})
    repo.branch_switch("main")
    repo.write_commit_push("Main change", {f"{link_path}/other.txt": "main other\n"})

    repo.branch_switch("feature-branch")
    repo.branch_merge_start("main", link=link_path, no_commit=True)
    repo.branch_merge_start("release-branch", link=link_path, no_commit=True)

    merged = read_text(repo, file_path)
    assert "feature two" in merged and "release" in merged, (
        f"The file holds both sides of the conflict, got {merged!r}"
    )
    status = parse_status_json(repo.status(json=True))
    entry = find_status_entry(status, file_path)
    assert entry and entry["flagConflictUnresolved"], status


@pytest.mark.smoke
def test_link_merge_after_one_committed_over_a_staged_change(new_lore_repo):
    """A link merge committed over a change staged inside the link leaves that staged state,
    numbered 0, as the first parent of the link's merge revision. A later link merge whose base
    is below that state is refused as divergent, although the link's history holds the base
    through that state."""
    link_path = "linked/repo"
    repo, _ = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link content\n",
        },
        {
            "main-file.txt": "main content\n",
        },
    )

    repo.branch_create("release-branch")
    repo.write_commit_push(
        "Release link commit", {f"{link_path}/release.txt": "release\n"}
    )
    repo.branch_switch("main")
    repo.write_commit_push(
        "Main link commit", {f"{link_path}/main-one.txt": "main one\n"}
    )
    pin = link_pin_at(repo, link_path)

    # `feature-branch` is created here, so the link's branch of that name has no revision of its
    # own yet. The commit of the link merge then finds no newer latest on it, and commits
    # the merge over the staged state.
    repo.branch_create("feature-branch")
    repo.write_files({f"{link_path}/staged-file.txt": "staged on feature\n"})
    repo.stage(f"{link_path}/staged-file.txt")
    repo.branch_merge_start(
        "release-branch", link=link_path, message="Release into feature"
    )

    merged = repo.revision_info(link_pin_at(repo, link_path))
    staged = repo.revision_info(merged.merge.split()[0])
    assert (staged.revision, staged.parent) == ("0", pin), (
        f"The merge revision's first parent is the state staged on the pin, got {staged}"
    )

    repo.branch_switch("main")
    repo.write_commit_push(
        "Second main link commit", {f"{link_path}/main-two.txt": "main two\n"}
    )
    repo.branch_switch("feature-branch")
    with pytest.raises(LoreException) as refused:
        repo.branch_merge_start("main", link=link_path, no_commit=True)

    assert refused.value.returncode == DIVERGENT, str(refused.value)
    assert not repo.file_exists(f"{link_path}/main-two.txt"), (
        "The refused merge brings in nothing"
    )


@pytest.mark.smoke
def test_link_update_after_merge(new_lore_repo):
    """Link update works correctly after a link merge (tracked branch is intact)."""
    link_path = "linked/repo"
    repo, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link content\n",
        },
        {
            "main-file.txt": "main content\n",
        },
    )

    # Create feature branch, add content, merge the link
    repo.branch_create("feature-branch")
    repo.write_commit_push(
        "Feature commit", {f"{link_path}/feature-file.txt": "feature content\n"}
    )

    repo.branch_switch("main")
    repo.branch_merge_start("feature-branch", link=link_path, message="Link merge")
    repo.push()

    # Now push a new commit to the linked repo directly (on main branch)
    # Sync first since the link merge advanced the linked repo's branch
    link_repo.sync()
    link_repo.write_commit_push(
        "Direct update to linked repo", {"direct-update.txt": "direct update content\n"}
    )

    # Link update should follow the link's tracked branch (main), not the feature branch
    repo.link_update(link_path)

    assert repo.file_exists(f"{link_path}/direct-update.txt"), (
        "Link update should pick up changes from the link's main branch"
    )

    repo.commit("Update link after merge")


@pytest.mark.smoke
def test_link_merge_abort_restores_link_state(new_lore_repo):
    """After merge --link abort, link list shows original branch and revision."""
    link_path = "linked/repo"
    repo, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link content\n",
        },
        {
            "main-file.txt": "main content\n",
        },
    )

    # Snapshot link state before merge
    pin_before = link_pin(repo, link_repo.get_id())

    # Create feature branch with linked content
    repo.branch_create("feature-branch")
    repo.write_commit_push(
        "Feature commit", {f"{link_path}/feature-file.txt": "feature content\n"}
    )

    # Start link merge with no_commit to leave it pending
    repo.branch_switch("main")
    repo.branch_merge_start("feature-branch", link=link_path, no_commit=True)

    # Verify file is present during pending merge
    assert repo.file_exists(f"{link_path}/feature-file.txt"), (
        "Feature file should be present during pending merge"
    )

    # Abort the link merge
    repo.branch_merge_abort(link=link_path)

    # Verify file is rolled back
    assert not repo.file_exists(f"{link_path}/feature-file.txt"), (
        "Feature file should not exist after abort"
    )
    assert repo.file_exists("main-file.txt"), (
        "Main repo file should still exist after abort"
    )

    # Verify link state is restored to pre-merge state
    assert_link_on_branch(repo, link_path, link_repo, "main")
    assert link_pin(repo, link_repo.get_id()) == pin_before, (
        "Aborting the link merge must restore the link's pre-merge pin"
    )

    assert not has_pending_merge(repo), "No merge should be in progress after abort"


@pytest.mark.smoke
def test_link_merge_abort_preserves_parent_staged_state(new_lore_repo):
    """Aborting a link merge must not destroy pre-existing staged changes in the parent repo."""
    link_path = "linked/repo"
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link content\n",
        },
        {
            "main-file.txt": "main content\n",
        },
    )

    # Create feature branch with linked content
    repo.branch_create("feature-branch")
    repo.write_commit_push(
        "Feature commit", {f"{link_path}/feature-file.txt": "feature content\n"}
    )

    # Switch back to main and stage a parent-level change BEFORE the merge
    repo.branch_switch("main")
    repo.write_files({"parent-staged.txt": "staged parent content\n"})
    repo.stage(scan=True)

    # Verify parent file is staged
    status_before = repo.status()
    assert "parent-staged.txt" in status_before, (
        f"Parent file should be staged before merge - Got:\n{status_before}"
    )

    # Start link merge with no_commit
    repo.branch_merge_start("feature-branch", link=link_path, no_commit=True)

    # Abort the link merge
    repo.branch_merge_abort(link=link_path)

    # The parent's staged change must survive the abort
    assert repo.file_exists("parent-staged.txt"), (
        "Parent staged file should still exist on disk after abort"
    )
    status_after = repo.status()
    assert "parent-staged.txt" in status_after, (
        f"Parent file should still be staged after link merge abort - Got:\n{status_after}"
    )

    assert not has_pending_merge(repo), "No merge should be in progress after abort"

    # Should be able to commit the parent change normally
    repo.commit("Commit parent staged change after abort")
    repo.push()

    assert repo.file_exists("parent-staged.txt"), (
        "Parent file should be present after commit"
    )


@pytest.mark.smoke
def test_link_merge_file_conflict_resolve(new_lore_repo):
    """File conflict in linked repo is resolvable from the main repo."""
    urc, _link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo,
        files=[
            {
                "path": "shared-data.txt",
                "base": "base content\n",
                "mine": "main branch content\n",
                "theirs": "feature branch content\n",
            }
        ],
    )

    # Merge with --link — should produce conflicts, not fail
    urc.branch_merge_start("feature-branch", link=link_path, no_commit=True)

    # Verify the conflict file exists at the mount path
    conflict_file = f"{link_path}/shared-data.txt"
    assert urc.file_exists(conflict_file), "Conflicted file should exist at mount path"

    # Resolve the conflict by writing the desired content and marking as resolved
    urc.write_files({conflict_file: "manually resolved content\n"})

    urc.branch_merge_resolve(conflict_file)

    # Commit and push
    urc.commit("Merge with resolved conflict in linked repo")
    urc.push()

    assert_in_sync(urc)

    # Verify the resolved content is present
    content = read_text(urc, conflict_file)
    assert "manually resolved content" in content, (
        f"File should have manually resolved content - Got: {content}"
    )


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason="Windows holds no executable bit")
@pytest.mark.parametrize("side", ["mine", "theirs"])
def test_link_merge_resolve_keeps_the_merged_executable_bit(new_lore_repo, side):
    """Resolving a conflict inside a linked repository to one side chooses only the
    content: the file keeps the executable bit the merged branch gave it, in the
    working tree and in a clone of the merge."""
    link_path = "linked/repo"
    conflict_file = f"{link_path}/data.txt"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"data.txt": "base\n"},
        {"main-file.txt": "main repo content\n"},
    )

    urc.branch_create("feature-branch")
    urc.write_files({conflict_file: "theirs\n"})
    os.chmod(os.path.join(urc.path, conflict_file), 0o755)
    urc.stage(conflict_file)
    urc.commit("Feature branch changes")
    urc.push()

    urc.branch_switch("main")
    urc.write_commit_push("Main branch changes", {conflict_file: "mine\n"})

    urc.branch_merge_start("feature-branch", link=link_path, no_commit=True)
    if side == "mine":
        urc.branch_merge_resolve_mine(conflict_file)
    else:
        urc.branch_merge_resolve_theirs(conflict_file)
    urc.commit("Merge with the conflict resolved")
    urc.push()

    for instance in (urc, urc.clone()):
        mode = os.stat(os.path.join(instance.path, conflict_file)).st_mode
        assert mode & stat.S_IXUSR, f"{instance.path}: {mode:o}"
        assert read_text(instance, conflict_file) == f"{side}\n"


@pytest.mark.smoke
def test_link_merge_resolve_of_a_recreated_deletion_commits_the_file(new_lore_repo):
    """A file the current branch deleted inside a linked repository and the incoming branch
    changed, written again in the working tree and resolved, is committed with its content to
    the linked repository, and the parent's pin moves to the revision holding it."""
    link_path = "linked/repo"
    conflict_file = f"{link_path}/data.txt"
    urc, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"data.txt": "base\n"},
        {"main-file.txt": "main repo content\n"},
    )

    urc.branch_create("feature-branch")
    urc.write_commit_push("Feature branch changes", {conflict_file: "theirs\n"})

    urc.branch_switch("main")
    urc.remove_file(conflict_file)
    urc.stage(conflict_file)
    urc.commit("Main branch deletes the file")
    urc.push()
    pin_before = link_pin(urc, link_repo.get_id())

    urc.branch_merge_start("feature-branch", link=link_path, no_commit=True)
    status = parse_status_json(urc.status(json=True))
    entry = find_status_entry(status, conflict_file)
    assert entry and entry["action"] == "delete" and entry["flagConflictUnresolved"], (
        status
    )
    urc.write_files({conflict_file: "recreated\n"})
    urc.branch_merge_resolve(conflict_file)
    urc.commit("Merge with the deletion resolved")
    urc.push()

    assert link_pin(urc, link_repo.get_id()) != pin_before
    clone = urc.clone()
    assert read_text(clone, conflict_file) == "recreated\n"


@pytest.mark.smoke
def test_link_merge_resolve_of_a_removed_conflict_commits_the_deletion(new_lore_repo):
    """A conflict inside a linked repository whose file the working tree lacks, resolved,
    commits the file's deletion to the linked repository and leaves no copy the merge wrote
    beside the path."""
    urc, link_repo, link_path = setup_link_merge_conflict(new_lore_repo)
    conflict_file = f"{link_path}/data.txt"
    pin_before = link_pin(urc, link_repo.get_id())

    urc.branch_merge_start("feature-branch", link=link_path, no_commit=True)
    urc.remove_file(conflict_file)
    urc.branch_merge_resolve(conflict_file)
    urc.commit("Merge with the file removed")
    urc.push()

    assert link_pin(urc, link_repo.get_id()) != pin_before
    left = [
        name
        for name in os.listdir(os.path.join(urc.path, link_path))
        if name.startswith("data.txt")
    ]
    assert left == [], left
    assert not urc.clone().file_exists(conflict_file)


@pytest.mark.smoke
def test_link_commit_refuses_a_conflict_below_a_deleted_directory_by_its_path(
    new_lore_repo,
):
    """A commit refuses an unresolved conflict inside a linked repository below a directory
    staged for deletion, naming it by its path in the working tree."""
    urc, _link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo,
        files=[
            {
                "path": "Sub/data.txt",
                "base": "base\n",
                "mine": "mine\n",
                "theirs": "theirs\n",
            }
        ],
    )
    urc.branch_merge_start("feature-branch", link=link_path, no_commit=True)
    urc.rmtree(f"{link_path}/Sub")
    urc.stage([f"{link_path}/Sub"], scan=True)

    with pytest.raises(UnresolvedConflictError) as refused:
        urc.commit("Merge with the directory removed")
    assert f"{link_path}/Sub/data.txt" in str(refused.value), refused.value


@pytest.mark.smoke
def test_link_merge_multiple_file_conflicts_across_directories(new_lore_repo):
    """Multiple file conflicts at different depths, resolved independently."""
    urc, _link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo,
        files=[
            {
                "path": "readme.txt",
                "base": "base readme\n",
                "mine": "mine readme\n",
                "theirs": "theirs readme\n",
            },
            {
                "path": "src/lib.rs",
                "base": "base lib\n",
                "mine": "mine lib\n",
                "theirs": "theirs lib\n",
            },
            {
                "path": "src/util/helpers.rs",
                "base": "base helpers\n",
                "mine": "mine helpers\n",
                "theirs": "theirs helpers\n",
            },
        ],
    )

    urc.branch_merge_start("feature-branch", link=link_path, no_commit=True)

    # All three conflict files should exist
    f1 = f"{link_path}/readme.txt"
    f2 = f"{link_path}/src/lib.rs"
    f3 = f"{link_path}/src/util/helpers.rs"
    assert urc.file_exists(f1), "Root conflict file should exist"
    assert urc.file_exists(f2), "Subdirectory conflict file should exist"
    assert urc.file_exists(f3), "Nested subdirectory conflict file should exist"

    # Resolve each with different content
    urc.write_files(
        {
            f1: "resolved readme\n",
            f2: "resolved lib\n",
            f3: "resolved helpers\n",
        }
    )

    urc.branch_merge_resolve([f1, f2, f3])
    urc.commit("Merge with multiple resolved conflicts")
    urc.push()

    assert "resolved readme" in read_text(urc, f1)
    assert "resolved lib" in read_text(urc, f2)
    assert "resolved helpers" in read_text(urc, f3)


@pytest.mark.smoke
def test_link_merge_directory_level_resolve(new_lore_repo):
    """Resolve multiple conflicts by specifying the directory path."""
    urc, _link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo,
        files=[
            {
                "path": "src/a.txt",
                "base": "base a\n",
                "mine": "mine a\n",
                "theirs": "theirs a\n",
            },
            {
                "path": "src/b.txt",
                "base": "base b\n",
                "mine": "mine b\n",
                "theirs": "theirs b\n",
            },
        ],
    )

    urc.branch_merge_start("feature-branch", link=link_path, no_commit=True)

    # Manually resolve both files
    urc.write_files(
        {
            f"{link_path}/src/a.txt": "resolved a\n",
            f"{link_path}/src/b.txt": "resolved b\n",
        }
    )

    # Resolve by directory path
    urc.branch_merge_resolve(f"{link_path}/src")
    urc.commit("Merge with directory-level resolve")
    urc.push()

    assert "resolved a" in read_text(urc, f"{link_path}/src/a.txt")
    assert "resolved b" in read_text(urc, f"{link_path}/src/b.txt")


@pytest.mark.smoke
def test_link_merge_delete_vs_modify_in_link(new_lore_repo):
    """Delete-vs-modify file conflict inside a linked repo. Feature branch deletes
    the file; main branch modifies it. The default merge must surface the conflict
    in a recoverable way: either the file remains on disk with conflict markers,
    or `.mine` / `.theirs` / `.base` sidecars are present. The user must not see
    the file silently vanish."""
    link_path = "linked/repo"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "doomed.txt": "link base\n",
        },
        {
            "main-file.txt": "main base\n",
        },
    )

    # Feature branch: delete the link file via mount path
    urc.branch_create("feature-branch")
    urc.remove_file(f"{link_path}/doomed.txt")
    urc.stage(scan=True)
    urc.commit("Feature branch deletes doomed.txt")
    urc.push()

    # Main branch: modify the same file via mount path
    urc.branch_switch("main")
    urc.write_commit_push(
        "Main branch modifies doomed.txt",
        {f"{link_path}/doomed.txt": "main modified\n"},
    )

    # Default merge — must report the conflict, not auto-commit
    urc.branch_merge_start(
        "feature-branch", message="Merge feature-branch", no_commit=True
    )

    # Either the file is on disk with markers OR sidecars exist. Either is
    # acceptable; silent disappearance is not.
    file_path = f"{link_path}/doomed.txt"
    mine_sidecar = f"{file_path}.mine"
    theirs_sidecar = f"{file_path}.theirs"
    base_sidecar = f"{file_path}.base"
    has_file = urc.file_exists(file_path)
    has_any_sidecar = (
        urc.file_exists(mine_sidecar)
        or urc.file_exists(theirs_sidecar)
        or urc.file_exists(base_sidecar)
    )
    assert has_file or has_any_sidecar, (
        f"Delete-vs-modify must leave recoverable artifacts in link mount; "
        f"found neither {file_path} nor sidecars."
    )

    # Resolving via "mine" (the modify side) restores the file on disk.
    urc.branch_merge_resolve_mine(file_path)
    assert urc.file_exists(file_path), (
        "After resolve_mine, the modified version should be on disk."
    )

    urc.commit("Merge with delete-vs-modify resolved as mine")
    urc.push()


@pytest.mark.smoke
def test_link_merge_mixed_conflict_and_clean(new_lore_repo):
    """Linked repo merge with both conflicting and cleanly merged files."""
    link_path = "linked/repo"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "conflict.txt": "base conflict\n",
            "clean.txt": "base clean\n",
        },
        {
            "main-file.txt": "main repo content\n",
        },
    )

    diverge(
        urc,
        {
            f"{link_path}/conflict.txt": "theirs conflict\n",
            f"{link_path}/clean.txt": "clean modified by feature\n",
            f"{link_path}/new-feature-file.txt": "new file from feature\n",
        },
        {f"{link_path}/conflict.txt": "mine conflict\n"},
    )

    # Merge
    urc.branch_merge_start("feature-branch", link=link_path, no_commit=True)

    # Clean file should be merged automatically
    content = read_text(urc, f"{link_path}/clean.txt")
    assert "clean modified by feature" in content, (
        f"Clean file should have feature branch content after auto-merge - Got: {content}"
    )

    # New file from feature branch should be present
    assert urc.file_exists(f"{link_path}/new-feature-file.txt"), (
        "New file from feature branch should be present"
    )

    # Conflict file needs manual resolution
    urc.write_files({f"{link_path}/conflict.txt": "resolved conflict\n"})
    urc.branch_merge_resolve(f"{link_path}/conflict.txt")

    urc.commit("Merge with mixed conflict and clean changes")
    urc.push()

    # Verify all files present and correct
    assert "resolved conflict" in read_text(urc, f"{link_path}/conflict.txt")
    assert "clean modified by feature" in read_text(urc, f"{link_path}/clean.txt")
    assert urc.file_exists(f"{link_path}/new-feature-file.txt")


@pytest.mark.smoke
@pytest.mark.parametrize("side", ["mine", "theirs"])
def test_link_merge_file_conflict_resolve_side(new_lore_repo, side):
    """File conflict in linked repo resolved with one side."""
    urc, _link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo,
        files=[
            {
                "path": "data.txt",
                "base": "base content\n",
                "mine": "mine content\n",
                "theirs": "theirs content\n",
            }
        ],
    )

    urc.branch_merge_start("feature-branch", link=link_path, no_commit=True)

    conflict_file = f"{link_path}/data.txt"
    assert urc.file_exists(conflict_file), "Conflict file should exist"

    if side == "mine":
        urc.branch_merge_resolve_mine(conflict_file)
    else:
        urc.branch_merge_resolve_theirs(conflict_file)

    urc.commit(f"Merge with {side} resolution")
    urc.push()

    content = read_text(urc, conflict_file)
    assert f"{side} content" in content, (
        f"File should have {side} content after resolve {side} - Got: {content}"
    )


@pytest.mark.smoke
def test_link_merge_into_scope_isolation(new_lore_repo):
    """merge into --link only merges linked repo changes, not main repo changes."""
    link_path = "linked/repo"
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link content\n",
        },
        {
            "main-file.txt": "main content\n",
        },
    )

    # Create feature branch with changes in BOTH main repo and linked repo
    repo.branch_create("feature-branch")

    repo.write_commit_push(
        "Feature branch additions in both repos",
        {
            "feature-main-only.txt": "feature main content\n",
            f"{link_path}/feature-link-only.txt": "feature link content\n",
        },
    )

    # Merge into main scoped to link only
    repo.branch_merge_into("main", "Merge only linked repo into main", link=link_path)

    # Switch to main and sync to see what landed
    repo.branch_switch("main")
    repo.sync()

    # Linked repo file should be present on main
    assert repo.file_exists(f"{link_path}/feature-link-only.txt"), (
        "Link file from feature branch should be on main after merge into --link"
    )

    # Main repo feature file should NOT be on main
    assert not repo.file_exists("feature-main-only.txt"), (
        "Main repo file from feature branch should NOT be on main after link-only merge into"
    )


@pytest.mark.smoke
def test_link_merge_into_carries_a_remount(new_lore_repo):
    """`merge into --link` lands the mount the merged branch exposes along with its pin."""
    link_path = "linked/repo"
    repo, _source_repo = make_parent_with_remount(
        new_lore_repo,
        {"first/a.txt": "a\n"},
        "/",
        "second",
        link_path,
        link_changes={"second/b.txt": "b\n"},
    )

    repo.branch_merge_into("main", "Merge the link into main", link=link_path)
    repo.branch_switch("main")

    assert_mount_exposes(repo, link_path, "second", ["b.txt"])
    assert_mount_exposes(repo.clone(), link_path, "second", ["b.txt"])


@pytest.mark.smoke
def test_link_merge_into_sequential(new_lore_repo):
    """Two sequential merge into --link operations from the same feature branch."""
    link_path = "linked/repo"
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link content\n",
        },
        {
            "main-file.txt": "main content\n",
        },
    )

    # Create feature branch, add first link file
    repo.branch_create("feature-branch")
    repo.write_commit_push(
        "First feature commit", {f"{link_path}/first.txt": "first feature file\n"}
    )

    # First merge into main
    repo.branch_merge_into("main", "First link merge into main", link=link_path)

    # Sync and merge main into feature branch (main advanced from the merge_into)
    repo.sync()
    repo.branch_merge_start("main", message="Merge main into feature")
    repo.push()

    # Add second link file on feature branch
    repo.write_commit_push(
        "Second feature commit", {f"{link_path}/second.txt": "second feature file\n"}
    )

    # Second merge into main
    repo.branch_merge_into("main", "Second link merge into main", link=link_path)

    # Verify both files landed on main
    repo.branch_switch("main")
    repo.sync()

    assert repo.file_exists(f"{link_path}/first.txt"), (
        "First file should be on main after sequential merge into"
    )
    assert repo.file_exists(f"{link_path}/second.txt"), (
        "Second file should be on main after sequential merge into"
    )


@pytest.mark.smoke
@pytest.mark.parametrize("resolve", ["mine", "theirs", "marked"])
def test_link_merge_folder_conflict_is_resolved_with_the_last_file_below_it(
    new_lore_repo, resolve
):
    """A folder of the linked repository that main deletes and the merged branch renames only in
    case, editing each file in it, conflicts inside the link at the folder and at each file.
    Naming the folder while a file below it is in conflict is refused. Resolving the files one by
    one leaves the folder in conflict until the last of them, which resolves it with them, taking
    either side or marking the conflicts resolved, and the merge commits. Resolving the last file
    reports the folder resolved with it, once."""
    link_path = "linked/repo"
    urc, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"Dir/Sub/c.txt": "c\n", "Dir/Sub/d.txt": "d\n"},
        {"main-file.txt": "main repo content\n"},
    )
    renamed = f"{link_path}/Dir/sub"
    urc.branch_create("feature-branch")
    urc.write_commit_push("Feature change", {"main-file.txt": "feature\n"})
    link_repo.branch_switch("feature-branch")
    link_repo.move("Dir/Sub", "Dir/sub")
    link_repo.stage_move("Dir/Sub", "Dir/sub")
    link_repo.write_files({"Dir/sub/c.txt": "feature\n", "Dir/sub/d.txt": "feature\n"})
    link_repo.stage(["Dir/sub/c.txt", "Dir/sub/d.txt"])
    link_repo.commit("Rename Dir/Sub in case and edit its files")
    link_repo.push()
    update_link(urc, link_path)
    urc.branch_switch("main")
    delete_commit_push(urc, f"{link_path}/Dir/Sub", "Delete Dir/Sub")

    urc.branch_merge_start(
        "feature-branch", link=link_path, no_commit=True, check=False
    )
    assert urc.unresolved_paths() == {renamed, f"{renamed}/c.txt", f"{renamed}/d.txt"}

    settle = {
        "mine": urc.branch_merge_resolve_mine,
        "theirs": urc.branch_merge_resolve_theirs,
        "marked": urc.branch_merge_resolve,
    }[resolve]
    with pytest.raises(NotSupportedError):
        settle(renamed)
    assert urc.unresolved_paths() == {renamed, f"{renamed}/c.txt", f"{renamed}/d.txt"}
    settle(f"{renamed}/c.txt")
    assert urc.unresolved_paths() == {renamed, f"{renamed}/d.txt"}
    reported = settle(f"{renamed}/d.txt", json=True)
    assert urc.unresolved_paths() == set(), "the resolve must settle the folder"
    resolved = [
        event["path"].replace("\\", "/")
        for event in parse_jsonl(reported, "branchMergeResolveFile")
    ]
    assert resolved.count(renamed) == 1, reported
    urc.commit(f"Merge, {resolve}")


@pytest.mark.smoke
@pytest.mark.parametrize("resolve", ["mine", "theirs", "marked"])
def test_link_merge_folder_conflict_stays_open_after_a_file_merged_without_a_conflict(
    new_lore_repo, resolve
):
    """A folder of the linked repository that main deletes and the merged branch renames only in
    case, adding a file to it, conflicts inside the link at the folder alone; the added file merges
    without a conflict. Resolving that file, taking either side or marking it resolved, leaves the
    folder in conflict, as a resolve looks above only the files that carried a conflict. Naming the
    folder then resolves it, as nothing below it is in conflict: taking main's side deletes it with
    the file, taking the merged branch's side or marking it resolved keeps it with the file, and
    the merge commits and pushes that, as an instance cloned afterwards shows. Taking the merged
    branch's side records the folder resolved to that side, as outside a link; marking it resolved
    records no side, and reports the folder resolved."""
    urc, renamed = merge_a_folder_renamed_against_its_deletion_inside_a_link(
        new_lore_repo
    )
    link_path = renamed.rsplit("/", 2)[0]
    settle = {
        "mine": urc.branch_merge_resolve_mine,
        "theirs": urc.branch_merge_resolve_theirs,
        "marked": urc.branch_merge_resolve,
    }[resolve]
    settle(f"{renamed}/n.txt")
    assert urc.unresolved_paths() == {renamed}, (
        "a file without a conflict settles no folder"
    )
    reported = settle(renamed, json=True)
    assert urc.unresolved_paths() == set()
    if resolve == "marked":
        resolved = [
            event["path"].replace("\\", "/")
            for event in parse_jsonl(reported, "branchMergeResolveFile")
        ]
        assert resolved == [renamed], reported
    if resolve != "mine":
        folder = find_status_entry(parse_status_json(urc.status(json=True)), renamed)
        assert folder and folder["flagConflict"], folder
        assert not folder["flagConflictUnresolved"], folder
        assert folder["flagConflictTheirs"] == (resolve == "theirs"), folder
        assert not folder["flagConflictMine"], folder
    urc.commit(f"Merge, {resolve}")
    urc.push()
    kept = resolve != "mine"
    for instance in (urc, urc.clone()):
        assert instance.file_exists(f"{renamed}/n.txt") == kept, instance.path
        assert os.path.isdir(os.path.join(instance.path, renamed)) == kept, (
            instance.path
        )
        assert not instance.file_exists(f"{renamed}/c.txt"), instance.path
        assert not instance.file_exists(f"{link_path}/Dir/Sub/c.txt"), instance.path


def merge_a_folder_renamed_against_its_deletion_inside_a_link(
    new_lore_repo, renamed_on_main=False
):
    """A parent whose link's folder `Dir/Sub` one branch deletes and the other renames to
    `Dir/sub` only in case, adding `n.txt` to it, merged into main so that the folder alone is in
    conflict: main deletes the folder and the merged branch renames it, or the other way round
    where `renamed_on_main`. Answers the parent and the folder's path."""
    link_path = "linked/repo"
    urc, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"Dir/Sub/c.txt": "c\n"},
        {"main-file.txt": "main repo content\n"},
    )
    renamed = f"{link_path}/Dir/sub"

    def rename_and_add(branch):
        link_repo.branch_switch(branch)
        link_repo.move("Dir/Sub", "Dir/sub")
        link_repo.stage_move("Dir/Sub", "Dir/sub")
        link_repo.write_files({"Dir/sub/n.txt": "added\n"})
        link_repo.stage("Dir/sub/n.txt")
        link_repo.commit("Rename Dir/Sub in case and add a file to it")
        link_repo.push()
        update_link(urc, link_path)

    urc.branch_create("feature-branch")
    urc.write_commit_push("Feature change", {"main-file.txt": "feature\n"})
    if renamed_on_main:
        delete_commit_push(urc, f"{link_path}/Dir/Sub", "Delete Dir/Sub")
        urc.branch_switch("main")
        rename_and_add("main")
    else:
        rename_and_add("feature-branch")
        urc.branch_switch("main")
        delete_commit_push(urc, f"{link_path}/Dir/Sub", "Delete Dir/Sub")
    urc.branch_merge_start(
        "feature-branch", link=link_path, no_commit=True, check=False
    )
    assert urc.unresolved_paths() == {renamed}
    return urc, renamed


@pytest.mark.smoke
@pytest.mark.parametrize("resolve", ["mine", "theirs"])
def test_link_merge_folder_conflict_main_holds_is_resolved_to_the_side_named(
    new_lore_repo, resolve
):
    """A folder of the linked repository that main renames only in case, adding a file to it, and
    the merged branch deletes, conflicts inside the link at the folder alone. Naming the folder
    taking main's side keeps it with the file and records it resolved to main's side, as outside a
    link; taking the merged branch's side deletes it with the file. The merge commits and pushes
    that, as an instance cloned afterwards shows."""
    urc, renamed = merge_a_folder_renamed_against_its_deletion_inside_a_link(
        new_lore_repo, renamed_on_main=True
    )
    {
        "mine": urc.branch_merge_resolve_mine,
        "theirs": urc.branch_merge_resolve_theirs,
    }[resolve](renamed)
    assert urc.unresolved_paths() == set()
    kept = resolve == "mine"
    if kept:
        folder = find_status_entry(parse_status_json(urc.status(json=True)), renamed)
        assert folder and folder["flagConflict"], folder
        assert not folder["flagConflictUnresolved"], folder
        assert folder["flagConflictMine"] and not folder["flagConflictTheirs"], folder
    urc.commit(f"Merge, {resolve}")
    urc.push()
    for instance in (urc, urc.clone()):
        assert instance.file_exists(f"{renamed}/n.txt") == kept, instance.path
        assert os.path.isdir(os.path.join(instance.path, renamed)) == kept, (
            instance.path
        )


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("first", "then"),
    [("marked", "mine"), ("theirs", "mine"), ("marked", "theirs"), ("mine", "theirs")],
)
def test_link_merge_folder_conflict_resolved_once_is_resolved_again_to_the_side_named(
    new_lore_repo, first, then
):
    """A folder conflict inside a link that a resolve settled, marking it resolved or taking the
    merged branch's side, which keeps it, is resolved again by a resolve that names it taking a
    side, as outside a link: taking main's side, which lacks the folder, deletes it with its file,
    and taking the merged branch's side after marking it resolved records it resolved to that side.
    Taking the merged branch's side after main's, which deleted the folder, brings the folder back
    with its file, the file resolved to that side. The merge commits and pushes that, as an
    instance cloned afterwards shows."""
    urc, renamed = merge_a_folder_renamed_against_its_deletion_inside_a_link(
        new_lore_repo
    )
    resolve = {
        "mine": urc.branch_merge_resolve_mine,
        "theirs": urc.branch_merge_resolve_theirs,
        "marked": urc.branch_merge_resolve,
    }
    resolve[first](renamed)
    assert urc.unresolved_paths() == set()
    resolve[then](renamed)
    assert urc.unresolved_paths() == set()
    kept = then == "theirs"
    if kept:
        status = parse_status_json(urc.status(json=True))
        if first == "mine":
            restored = find_status_entry(status, f"{renamed}/n.txt")
            assert restored and restored["flagConflictTheirs"], restored
        else:
            folder = find_status_entry(status, renamed)
            assert folder and folder["flagConflictTheirs"], folder
            assert not folder["flagConflictMine"], folder
    urc.commit(f"Merge, {first} then {then}")
    urc.push()
    for instance in (urc, urc.clone()):
        assert instance.file_exists(f"{renamed}/n.txt") == kept, instance.path
        assert os.path.isdir(os.path.join(instance.path, renamed)) == kept, (
            instance.path
        )


@pytest.mark.smoke
@pytest.mark.parametrize("settled", [False, True], ids=["open", "settled"])
@pytest.mark.parametrize("work", ["untracked", "changed", "out-of-view"])
def test_link_merge_folder_conflict_holding_local_work_is_not_deleted(
    new_lore_repo, work, settled
):
    """Taking main's side of a folder conflict inside a link, where main lacks the folder, would
    delete it; with an untracked file in the folder, a change to the file the merge brought into
    it, or an untracked file the instance's view excludes, the resolve is refused, before it
    removes or stages anything, also where an earlier resolve taking the merged branch's side
    settled the folder, which stays resolved to that side."""
    urc, renamed = merge_a_folder_renamed_against_its_deletion_inside_a_link(
        new_lore_repo
    )
    if settled:
        urc.branch_merge_resolve_theirs(renamed)
    local = f"{renamed}/n.txt" if work == "changed" else f"{renamed}/notes.txt"
    urc.write_files({local: "local work\n"})
    if work == "out-of-view":
        with open(os.path.join(urc.dot_path(), "view"), "w") as view_file:
            view_file.write(f"/{local}\n")
    with pytest.raises(LocalChanges):
        urc.branch_merge_resolve_mine(renamed)
    assert read_text(urc, local) == "local work\n"
    assert urc.file_exists(f"{renamed}/n.txt")
    assert urc.unresolved_paths() == (set() if settled else {renamed})
    if settled:
        folder = find_status_entry(parse_status_json(urc.status(json=True)), renamed)
        assert folder and folder["flagConflictTheirs"], folder


@pytest.mark.smoke
@pytest.mark.parametrize(
    "kept",
    [
        "nested-repository",
        pytest.param(
            "symlink",
            marks=pytest.mark.skipif(
                sys.platform == "win32", reason="a symbolic link needs a privilege"
            ),
        ),
        pytest.param(
            "symlink-named-in-bytes",
            marks=pytest.mark.skipif(
                sys.platform != "linux", reason="a name that is not text needs Linux"
            ),
        ),
        pytest.param(
            "dangling-symlink-in-its-place",
            marks=pytest.mark.skipif(
                sys.platform == "win32", reason="a symbolic link needs a privilege"
            ),
        ),
        pytest.param(
            "fifo",
            marks=pytest.mark.skipif(
                sys.platform == "win32", reason="Windows makes no named pipe in a folder"
            ),
        ),
    ],
)
def test_link_merge_folder_conflict_holding_what_the_repository_does_not_track_is_not_deleted(
    new_lore_repo, kept
):
    """Taking main's side of a folder conflict inside a link, where main lacks the folder, would
    delete it; with a repository created inside it, or a symbolic link in it, also one whose name
    is not text, or a named pipe in it, or with a symbolic link to nothing in the folder's place,
    the resolve is refused before it removes or stages anything, and the entry stays, and so does
    the folder's file but where a symbolic link stands in the folder's place."""
    urc, renamed = merge_a_folder_renamed_against_its_deletion_inside_a_link(
        new_lore_repo
    )
    entry = f"{renamed}/kept"
    folder = os.path.join(urc.path, renamed)
    if kept == "nested-repository":
        _create_nested_repository(urc, entry)
        urc.write_files({f"{entry}/inner.txt": "inner\n"})
    elif kept == "symlink":
        link = os.path.join(urc.path, entry)
        os.symlink("n.txt", link)
    elif kept == "symlink-named-in-bytes":
        link = folder.encode() + b"/kept\xff"
        os.symlink(b"n.txt", link)
    elif kept == "fifo":
        link = os.path.join(urc.path, entry)
        os.mkfifo(link)
    else:
        shutil.rmtree(folder)
        link = folder
        os.symlink("missing", link)
    with pytest.raises(LocalChanges):
        urc.branch_merge_resolve_mine(renamed)
    assert urc.unresolved_paths() == {renamed}
    if kept != "dangling-symlink-in-its-place":
        assert urc.file_exists(f"{renamed}/n.txt")
    if kept == "nested-repository":
        assert urc.path_exists(f"{entry}/.lore"), "the resolve deleted the repository"
        assert urc.file_exists(f"{entry}/inner.txt"), "the resolve deleted its work"
    elif kept == "fifo":
        assert stat.S_ISFIFO(os.lstat(link).st_mode), "the resolve deleted the named pipe"
    else:
        assert os.path.islink(link), "the resolve deleted the link"


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason="a symbolic link needs a privilege")
@pytest.mark.parametrize("followed", ["folder-above-a-symbolic-link", "folder-above-unlistable"])
def test_link_merge_folder_conflict_reached_through_what_a_removal_follows_is_not_deleted(
    new_lore_repo, scratch_dir, followed
):
    """Taking main's side of a folder conflict inside a link, where main lacks the folder, would
    delete it. Where the folder above it is a symbolic link to a folder outside the working tree
    that holds the same files, or where the folder above it cannot be listed and a symbolic link
    to nothing stands in the folder's place, the resolve is refused before it removes or stages
    anything, and what the link reaches stays."""
    if followed == "folder-above-unlistable" and os.geteuid() == 0:
        pytest.skip("the superuser lists a folder without the permission")
    urc, renamed = merge_a_folder_renamed_against_its_deletion_inside_a_link(
        new_lore_repo
    )
    above = os.path.join(urc.path, renamed.rsplit("/", 1)[0])
    if followed == "folder-above-a-symbolic-link":
        outside = str(scratch_dir("outside", create=True) / "Dir")
        shutil.move(above, outside)
        os.symlink(outside, above)
        kept = os.path.join(outside, "sub", "n.txt")
        with pytest.raises(LocalChanges):
            urc.branch_merge_resolve_mine(renamed)
    else:
        kept = os.path.join(urc.path, renamed)
        shutil.rmtree(kept)
        os.symlink("missing", kept)
        os.chmod(above, stat.S_IWUSR | stat.S_IXUSR)
        try:
            with pytest.raises(LocalChanges):
                urc.branch_merge_resolve_mine(renamed)
        finally:
            os.chmod(above, stat.S_IRWXU)
    assert os.path.lexists(kept), "the resolve deleted what the link reaches"
    assert urc.unresolved_paths() == {renamed}


@pytest.mark.smoke
def test_link_merge_folder_conflict_gone_with_the_folder_above_it_is_resolved(
    new_lore_repo,
):
    """Taking main's side of a folder conflict inside a link, where main lacks the folder and the
    working tree no longer holds the folder above it, deletes nothing and resolves the conflict,
    and the merge commits and pushes the folder deleted, as an instance cloned afterwards shows: a
    folder the working tree lacks holds nothing a removal would follow."""
    urc, renamed = merge_a_folder_renamed_against_its_deletion_inside_a_link(
        new_lore_repo
    )
    shutil.rmtree(os.path.join(urc.path, renamed.rsplit("/", 1)[0]))
    urc.branch_merge_resolve_mine(renamed)
    assert urc.unresolved_paths() == set()
    urc.commit("Merge, mine")
    urc.push()
    clone = urc.clone()
    assert not os.path.isdir(os.path.join(clone.path, renamed)), clone.path


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason="Windows sets no such permission")
@pytest.mark.parametrize("denied", ["unreadable", "unreadable-file", "unremovable"])
def test_link_merge_folder_conflict_the_resolve_cannot_read_or_remove_stays(
    new_lore_repo, denied
):
    """Taking main's side of a folder conflict inside a link, where main lacks the folder, would
    delete it. Where the folder cannot be read, or its file was changed to content of the same size
    and cannot be read, the resolve is refused as local changes before it removes anything, and
    the folder keeps its file. Where the folder above it does not let the folder be removed, the
    resolve fails with the removal's error, an internal one, before it stages anything. In each
    row the conflict stays."""
    if os.geteuid() == 0:
        pytest.skip("the superuser reads and removes without the permission")
    urc, renamed = merge_a_folder_renamed_against_its_deletion_inside_a_link(
        new_lore_repo
    )
    folder = os.path.join(urc.path, renamed)
    if denied == "unreadable":
        denied_path = folder
        os.chmod(denied_path, 0)
    elif denied == "unreadable-file":
        urc.write_files({f"{renamed}/n.txt": "local\n"})
        denied_path = os.path.join(folder, "n.txt")
        os.chmod(denied_path, 0)
    else:
        denied_path = os.path.dirname(folder)
        os.chmod(denied_path, stat.S_IRUSR | stat.S_IXUSR)
    try:
        with pytest.raises(LoreException) as refused:
            urc.branch_merge_resolve_mine(renamed)
    finally:
        if os.path.lexists(denied_path):
            os.chmod(denied_path, stat.S_IRWXU)
    if denied == "unreadable":
        assert isinstance(refused.value, LocalChanges), refused.value
        assert urc.file_exists(f"{renamed}/n.txt")
    elif denied == "unreadable-file":
        assert isinstance(refused.value, LocalChanges), refused.value
        assert read_text(urc, f"{renamed}/n.txt") == "local\n"
    else:
        assert refused.value.returncode == INTERNAL, refused.value
    assert urc.unresolved_paths() == {renamed}


@pytest.mark.smoke
@pytest.mark.parametrize("resolve", ["mine", "theirs", "marked"])
def test_link_merge_folder_conflict_below_a_named_folder_is_resolved(
    new_lore_repo, resolve
):
    """A resolve that names a folder above a folder conflict inside a link, with nothing in
    conflict below it, resolves it as one that names the folder itself: taking main's side
    deletes it with the file, taking the merged branch's side or marking it resolved keeps it with
    the file, and the merge commits and pushes that, as an instance cloned afterwards shows."""
    urc, renamed = merge_a_folder_renamed_against_its_deletion_inside_a_link(
        new_lore_repo
    )
    settle = {
        "mine": urc.branch_merge_resolve_mine,
        "theirs": urc.branch_merge_resolve_theirs,
        "marked": urc.branch_merge_resolve,
    }[resolve]
    settle(renamed.rsplit("/", 1)[0])
    assert urc.unresolved_paths() == set()
    urc.commit(f"Merge, {resolve}")
    urc.push()
    kept = resolve != "mine"
    for instance in (urc, urc.clone()):
        assert instance.file_exists(f"{renamed}/n.txt") == kept, instance.path
        assert os.path.isdir(os.path.join(instance.path, renamed)) == kept, (
            instance.path
        )


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform != "linux", reason="Requires case-sensitive filesystem")
@pytest.mark.parametrize("resolve", ["mine", "marked"])
def test_link_merge_folder_conflict_is_resolved_with_a_nested_mount_below_it(
    new_lore_repo, resolve
):
    """The same folder conflict inside a linked repository, where the merged branch also replaces
    a folder in it with a link of its own, conflicts at the folder, its file and the nested mount.
    Once the file is resolved, the folder stays in conflict until the nested mount is resolved,
    which resolves the folder with it, taking this branch's side or marking the conflicts
    resolved. On a file system that doesn't tell case apart the merge leaves no conflict in this
    layout, so the test runs where the file system tells case apart."""
    link_path = "linked/repo"
    nested = make_repo(new_lore_repo, {"a.txt": "a\n"})
    urc, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"Dir/Sub/c.txt": "c\n", "Dir/Sub/shared/a.txt": "a\n"},
        {"main-file.txt": "main repo content\n"},
    )
    renamed = f"{link_path}/Dir/sub"
    urc.branch_create("feature-branch")
    urc.write_commit_push("Feature change", {"main-file.txt": "feature\n"})
    link_repo.branch_switch("feature-branch")
    link_repo.move("Dir/Sub", "Dir/sub")
    link_repo.stage_move("Dir/Sub", "Dir/sub")
    link_repo.write_files({"Dir/sub/c.txt": "feature\n"})
    link_repo.stage("Dir/sub/c.txt")
    replace_folder_with_a_link(link_repo, nested, link_path="Dir/sub/shared")
    update_link(urc, link_path)
    urc.branch_switch("main")
    delete_commit_push(urc, f"{link_path}/Dir/Sub", "Delete Dir/Sub")

    urc.branch_merge_start(
        "feature-branch", link=link_path, no_commit=True, check=False
    )
    assert urc.unresolved_paths() == {renamed, f"{renamed}/c.txt", f"{renamed}/shared"}

    settle = {
        "mine": urc.branch_merge_resolve_mine,
        "marked": urc.branch_merge_resolve,
    }[resolve]
    settle(f"{renamed}/c.txt")
    assert urc.unresolved_paths() == {renamed, f"{renamed}/shared"}
    settle(f"{renamed}/shared")
    assert urc.unresolved_paths() == set(), "the resolve must settle the folder"


@pytest.mark.smoke
def test_link_merge_of_diverged_pins_keeps_an_edit_both_sides_merged(new_lore_repo):
    """
    Two users of the main branch each merge a branch that edited a file in a linked repository, and
    the first pushes the merge with another change in the link on top. The second syncs and merges
    the link, whose pins diverged. The history of the file is the one the first user has, with the
    merge that brought the edit in.
    """
    link_path = "linked/repo"
    edited = f"{link_path}/link-file.txt"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo, link_path, {"link-file.txt": "base\n"}
    )
    clone = urc.clone()
    urc.branch_create("feature")
    urc.write_commit_push("Draft", {edited: "draft\n"})
    urc.write_commit_push("Edit", {edited: "edited\n"})
    urc.branch_switch("main")
    urc.write_commit_push("Main", {f"{link_path}/main.txt": "main\n"})
    clone.sync()

    urc.branch_merge_start("feature", message="Merge")
    urc.write_commit_push("Other", {f"{link_path}/other.txt": "other\n"})
    clone.branch_merge_start("feature", message="Merge")
    clone.sync()
    clone.branch_merge_start("main", link=link_path, message="Merge the link")
    clone.push()

    def history(repo: Lore) -> list[tuple[str, str]]:
        entries = parse_jsonl(repo.file_history(edited, json=True), "fileHistory")
        return [(entry["revision"], entry["action"]) for entry in entries]

    assert [action for _, action in history(urc)] == ["keep", "add"]
    assert history(clone) == history(urc)


@pytest.mark.smoke
@pytest.mark.parametrize("left_staged", ["alone", "for a conflict", "for its conflict"])
def test_a_staged_link_merge_of_diverged_pins_commits_offline(
    new_lore_repo, scratch_dir, left_staged
):
    """
    An instance over a store that also serves the linked repository merges a link whose pins diverged,
    and the merge is left staged: the link's merge alone and uncommitted, or that of the main
    repository, which conflicts there or in the link. It commits without the remote. In the link, the
    remote deleted a directory and reverted that, which gives the directory a node ID in a later node
    block, one whose histories both lines share. The directory keeps the history the remote has.
    """
    link_path = "linked/repo"
    urc, link_repo = make_parent_with_link(
        new_lore_repo, link_path, {"first.txt": "base", "local.txt": "base"}
    )

    def fill(name: str) -> None:
        files = [f"{name}/{index}.txt" for index in range(NODES_PER_BLOCK)]
        link_repo.write_commit_push(name, {path: path for path in files})

    fill("one")
    link_repo.write_commit_push("Back", {"back/file.txt": "file"})
    fill("two")
    link_repo.write_commit_push("Edit", {"local.txt": "edited"})
    urc.link_update(link_path)
    urc.write_commit_push("Top", {"top.txt": "base"})
    store = str(scratch_dir("store"))
    urc.shared_store_create(urc.remote, path=store)
    clone = urc.clone(use_shared_store=True, shared_store_path=store)
    link_repo.clone(use_shared_store=True, shared_store_path=store)

    link_repo.rmtree("back")
    link_repo.stage(scan=True)
    link_repo.commit("Delete")
    deleted = link_repo.branch_info("main").local_latest
    link_repo.revision_revert(deleted, message="Bring it back")
    link_repo.write_commit_push("Remote", {"first.txt": "remote"})
    urc.link_update(link_path)
    urc.write_commit_push("Remote", {"top.txt": "remote"})

    conflicted = {
        "for a conflict": "top.txt",
        "for its conflict": f"{link_path}/first.txt",
    }.get(left_staged)
    local = {f"{link_path}/local.txt": "local"}
    if conflicted:
        local[conflicted] = "local"
    clone.write_files(local)
    clone.stage(scan=True)
    clone.commit("Local")
    clone.branch_merge_start(
        "main", link=None if conflicted else link_path, message="Merge", no_commit=True
    )
    if conflicted:
        clone.write_files({conflicted: "resolved"})
        clone.branch_merge_resolve(conflicted, offline=True)
    clone.commit("Merge", offline=True)

    def history(repo: Lore, path: str) -> list[tuple[str, str]]:
        entries = parse_jsonl(repo.file_history(path, json=True), "fileHistory")
        return [(entry["revision"], entry["action"]) for entry in entries]

    for path in ("back", "back/file.txt"):
        assert history(clone, f"{link_path}/{path}") == history(link_repo, path), path
