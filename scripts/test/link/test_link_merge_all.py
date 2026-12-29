# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT

import os

import pytest
from error_types import (
    OVERSIZED,
    ImproperArgumentsError,
    LinkPinsDivergeError,
    LocalChanges,
    LoreException,
    NotInProgress,
    NotSupportedError,
    UnresolvedConflictError,
)
from link_helpers import (
    DEFAULT_LINK_MOUNT,
    LINK_FILE_EDITS,
    LINK_MOVES,
    LINKS_TO_ONE_REPOSITORY,
    MERGE_LINKS,
    MOUNTED_TWICE,
    NESTED_LINK,
    SUBTREE_LINK,
    add_a_link,
    assert_conflict_marked,
    assert_files_hold,
    assert_link_holds,
    assert_link_on_branch,
    assert_linked_main_merged_settings,
    assert_merge_settled,
    assert_mounted_twice_merged,
    assert_nothing_staged,
    assert_pinned_alike,
    build_link_chain,
    build_nested_link_repos_at,
    change_through_both_links,
    delete_commit_push,
    diff3_pairs,
    diverge,
    diverge_both_mounts,
    diverge_one_repository_two_links_reach,
    diverge_pins_of_both_mounts,
    diverged_link_branches,
    link_holding_a_link_added_on_branch,
    link_pin,
    link_pin_at,
    link_pins,
    link_removed_on_feature_and_changed_on_main,
    link_row_conflicts,
    links_to_one_repository,
    make_parent_with_link,
    make_parent_with_links,
    make_repo,
    mapped_links_in_mapped_links,
    merge_a_branch_moving_a_link,
    merge_a_branch_removing_a_link,
    merge_main_into_feature,
    merge_with_a_conflict_in_a_nested_link,
    merged_link_row,
    mount_listing,
    mount_part_inside_the_second_link_on_feature,
    mounted_files,
    move_linked_main_inside,
    parent_with_a_link_merging_into_a_failure,
    push_revision,
    queries_of_branch,
    remount,
    remove_link,
    repo_holding_links,
    repositories_mounted_twice,
    resolve_the_conflict_inside_the_removed_link,
    resolve_the_only_conflict,
    setup_link_merge_conflict,
    start_the_merge_failing_at_the_second_link,
    subtree_link_with_outside_change,
    unmount_the_part_inside_the_second_link,
    update_link,
)
from lore_parsers import parse_status_json
from test_utils import (
    CALLER_ENTRY_SIZE,
    assert_in_sync,
    has_pending_merge,
    hold_large_metadata,
    metadata_value,
    read_text,
    registered_links,
    revision_metadata_keys,
    staged_revision,
)

from lore import Lore

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)

SHARED_LINK_FILE_CONFLICT = [
    {
        "path": "shared-link-file.txt",
        "base": "base content\n",
        "mine": "main branch content\n",
        "theirs": "feature branch content\n",
    }
]

@pytest.mark.smoke
def test_link_merge_all_conflict_in_a_link_exposing_a_subtree(new_lore_repo):
    """A default merge marks a conflict in a link exposing a subtree at the mount.

    The link draws `content/assets` and materializes it at `linked/repo`, so the linked
    repository's own path for the conflicted file is not the one on disk. The conflict is named
    by its node below the subtree the link exposes, and the markers are written from the mount.
    """
    urc, _link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo,
        files=[
            {
                "path": "shader.hlsl",
                "base": "base\n",
                "mine": "mine content\n",
                "theirs": "theirs content\n",
            }
        ],
        source_path="content/assets",
    )

    urc.branch_merge_start(
        "feature-branch", message="Merge with a subtree link conflict"
    )

    conflict_file = f"{link_path}/shader.hlsl"
    assert urc.file_exists(conflict_file), (
        "Expected the conflicted file to be marked at the mount"
    )
    assert not urc.file_exists(f"{link_path}/content/assets/shader.hlsl"), (
        "The linked repository's own spelling was realized below the mount"
    )

    content = read_text(urc, conflict_file)
    assert "<<<<<<<" in content or ">>>>>>>" in content, (
        f"Expected conflict markers at the mount path, got:\n{content}"
    )

    urc.write_files({conflict_file: "resolved through the mount\n"})
    urc.branch_merge_resolve(conflict_file)
    urc.commit("Merge with a conflict resolved in a subtree link")
    urc.push()

    assert "resolved through the mount" in read_text(urc, conflict_file)


@pytest.mark.smoke
@pytest.mark.parametrize("inside_change", [False, True], ids=["outside", "both"])
def test_link_merge_all_commits_changes_outside_a_subtree_link(
    new_lore_repo, inside_change
):
    """A merge of a link mounting a subtree commits what it merged outside the subtree into
    the linked repository, beside what it merged through the mount."""
    parent, linked = subtree_link_with_outside_change(
        new_lore_repo, inside_change, conflicting=False
    )

    parent.branch_merge_start("feature", message="Merge feature")
    parent.push()

    assert_linked_main_merged_settings(parent, linked)
    assert read_text(parent, f"{SUBTREE_LINK}/a.txt") == (
        "a on feature\n" if inside_change else "a base\n"
    )


@pytest.mark.smoke
def test_link_commit_link_commits_changes_outside_a_subtree_link(new_lore_repo):
    """A commit of the link alone, during a merge, commits what the merge staged outside the
    subtree the link mounts."""
    parent, linked = subtree_link_with_outside_change(
        new_lore_repo, inside_change=False, conflicting=False
    )

    parent.branch_merge_start("feature", message="Merge feature", no_commit=True)
    parent.commit("Merge the linked feature branch", link=SUBTREE_LINK)
    parent.commit("Merge feature")
    parent.push()

    assert_linked_main_merged_settings(parent, linked)


@pytest.mark.smoke
def test_link_merge_all_refuses_a_conflict_outside_a_subtree_link(new_lore_repo):
    """A conflict a merge leaves outside the subtree a link mounts refuses the commit, and an
    abort restores the pin and the mount, leaving both repositories' branches where they were."""
    parent, linked = subtree_link_with_outside_change(
        new_lore_repo, inside_change=False, conflicting=True
    )
    pin_before = link_pin(parent, linked.get_id())
    latest_before = parent.branch_info().local_latest
    linked_latest_before = linked.branch_info("main").remote_latest

    parent.branch_merge_start("feature", message="Merge feature")
    with pytest.raises(UnresolvedConflictError):
        parent.commit("Merge feature")

    parent.branch_merge_abort()
    assert link_pin(parent, linked.get_id()) == pin_before
    assert parent.branch_info().local_latest == latest_before
    assert linked.branch_info("main").remote_latest == linked_latest_before
    assert_nothing_staged(parent)
    assert read_text(parent, f"{SUBTREE_LINK}/a.txt") == "a base\n"
    assert read_text(parent, "root.txt") == "root\n"


@pytest.mark.smoke
@pytest.mark.parametrize("outer", ["", "outer"], ids=["link", "nested"])
def test_link_merge_all_refuses_deleting_the_subtree_a_link_mounts(new_lore_repo, outer):
    """A merge of the link alone whose linked branch deletes the directory holding the subtree
    the link mounts is refused before it stages anything, leaving the working tree and the pin as
    they were. `outer` nests the link in a link mounted there."""
    linked_files = {
        "content/assets/a.txt": "a base\n",
        "config/settings.txt": "settings base\n",
    }
    if outer:
        parent, _ = make_parent_with_link(new_lore_repo, outer, {"root.txt": "root\n"})
        linked = make_repo(new_lore_repo, linked_files)
        p = f"{outer}/"
        add_a_link(parent, linked, "content/assets", link_path=f"{p}{SUBTREE_LINK}")
    else:
        parent, linked = make_parent_with_link(
            new_lore_repo,
            SUBTREE_LINK,
            linked_files,
            {"root.txt": "root\n"},
            source_path="content/assets",
        )
        p = ""
    parent.branch_create("feature")
    parent.write_commit_push("Feature change", {f"{p}root.txt": "root on feature\n"})
    linked.branch_switch("feature")
    delete_commit_push(linked, "content")
    parent.branch_switch("main")
    pin_before = link_pin(parent, linked.get_id())

    with pytest.raises(NotSupportedError):
        parent.branch_merge_start(
            "feature", message="Merge feature", link=f"{p}{SUBTREE_LINK}"
        )

    assert_nothing_staged(parent)
    assert link_pin(parent, linked.get_id()) == pin_before
    assert read_text(parent, f"{p}{SUBTREE_LINK}/a.txt") == "a base\n"
    assert read_text(parent, f"{p}root.txt") == "root\n"


@pytest.mark.smoke
def test_link_merge_all(new_lore_repo):
    """Default merge (no flags) across main + linked repos.

    Both branches add non-conflicting files to the linked repo independently.
    Without proper multi-repo merge orchestration, the linked repo would only
    get one branch's files (whichever pin the main repo merge selects).
    With orchestration, the linked repo is independently merged and both
    branches' files appear.
    """
    link_path = "linked/repo"
    urc, _link_repo = make_parent_with_link(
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
        {
            "main-only-file.txt": "main branch only addition\n",
            f"{link_path}/main-link-file.txt": "main branch link repo addition\n",
        },
    )

    # Default merge (no --link flag) — should merge all repos
    urc.branch_merge_start(
        "feature-branch",
        message="Merge feature-branch across all repos",
    )
    urc.push()

    # Verify: files from BOTH branches are present in the linked repo.
    # Without multi-repo merge orchestration, the linked repo's files
    # from the feature branch might appear locally (through the main repo's
    # tree merge) but the link pin would not point to a properly merged
    # linked repo revision.
    assert urc.file_exists(f"{link_path}/feature-link-file.txt"), (
        "Feature branch link repo file should be present after default merge"
    )
    assert urc.file_exists(f"{link_path}/main-link-file.txt"), (
        "Main branch link repo file should still be present after default merge"
    )

    # Verify: main repo files from both branches are present
    assert urc.file_exists("feature-main-file.txt"), (
        "Feature branch main repo file should be present after default merge"
    )
    assert urc.file_exists("main-only-file.txt"), (
        "Main branch main repo file should still be present"
    )

    # Verify the link pin was properly merged by syncing to the new revision.
    # A sync re-realizes from the committed state (using link pins), so if the
    # link pin doesn't point to a merged revision, the feature file would vanish.
    urc.sync()
    assert urc.file_exists(f"{link_path}/feature-link-file.txt"), (
        "After sync, feature branch link repo file should still be present (pin is correct)"
    )
    assert urc.file_exists(f"{link_path}/main-link-file.txt"), (
        "After sync, main branch link repo file should still be present (pin is correct)"
    )

    assert_in_sync(urc)


@pytest.mark.smoke
def test_link_merge_abort_ignore_links(new_lore_repo):
    """Abort --ignore-links strips merge metadata but preserves link pin updates, staged on top
    of the current revision without its metadata."""
    link_path = "linked/repo"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link repo base content\n",
        },
        {
            "shared-file.txt": "base content\n",
        },
    )

    urc.branch_create("feature-branch")
    urc.write_commit_push(
        "Feature branch changes",
        {
            "shared-file.txt": "feature branch content\n",
            f"{link_path}/feature-link-file.txt": "feature branch link addition\n",
        },
    )

    urc.branch_switch("main")
    urc.write_files(
        {
            "shared-file.txt": "main branch content\n",
            f"{link_path}/main-link-file.txt": "main branch link addition\n",
        }
    )
    urc.stage(scan=True)
    urc.revision_metadata_set(["reviewed-by", "first.reviewer@example.com"])
    urc.commit("Main branch changes")
    urc.push()
    main_latest = urc.revision_info()

    # Start merge — should have conflicts in main but link merges cleanly
    urc.branch_merge_start(
        "feature-branch",
        message="Merge feature-branch",
        no_commit=True,
    )

    # Abort only main merge, keeping link pin updates
    urc.branch_merge_abort(ignore_links=True)

    # Verify: link files from both branches are still present
    assert urc.file_exists(f"{link_path}/feature-link-file.txt"), (
        "Feature link file should be preserved after --ignore-links abort"
    )
    assert urc.file_exists(f"{link_path}/main-link-file.txt"), (
        "Main link file should be preserved after --ignore-links abort"
    )

    # Verify: the staged state is committable (no merge flags)
    urc.commit("Commit link-only changes after selective abort")
    committed = urc.revision_info()
    assert committed.parent == main_latest.signature
    assert committed.merge == ""
    assert "reviewed-by" not in revision_metadata_keys(urc)
    urc.push()

    assert_in_sync(urc)


@pytest.mark.smoke
def test_link_merge_resume(new_lore_repo):
    """Resume detection: a merge with --no-commit leaves staged state with
    LinkMergeState entries. Re-running merge (after commit) shows that the
    link merge infrastructure correctly tracks merged links."""
    link_path = "linked/repo"
    urc, _link_repo = make_parent_with_link(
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
            "feature-main-file.txt": "feature main addition\n",
            f"{link_path}/feature-link-file.txt": "feature link addition\n",
        },
        {
            "main-only-file.txt": "main only addition\n",
            f"{link_path}/main-link-file.txt": "main link addition\n",
        },
    )

    # Start merge with --no-commit to keep staged state
    urc.branch_merge_start(
        "feature-branch",
        message="Merge feature-branch",
        no_commit=True,
    )

    # Verify the merge brought in both branches' files
    assert urc.file_exists("feature-main-file.txt")
    assert urc.file_exists(f"{link_path}/feature-link-file.txt")

    # Commit the merge manually (like the user would after reviewing)
    urc.commit("Manual merge commit")
    urc.push()

    # Verify everything persists through commit + sync
    urc.sync()
    assert urc.file_exists(f"{link_path}/feature-link-file.txt"), (
        "Feature link file should persist after manual commit and sync"
    )
    assert urc.file_exists(f"{link_path}/main-link-file.txt"), (
        "Main link file should persist after manual commit and sync"
    )

    assert_in_sync(urc)


@pytest.mark.smoke
def test_link_merge_dry_run(new_lore_repo):
    """Dry-run previews changes across all repos without modifying state."""
    link_path = "linked/repo"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link repo base content\n",
        },
        {
            "main-file.txt": "main repo base content\n",
        },
    )

    urc.branch_create("feature-branch")
    urc.write_commit_push(
        "Feature branch additions",
        {
            "feature-main-file.txt": "feature branch main repo addition\n",
            f"{link_path}/feature-link-file.txt": "feature branch link repo addition\n",
        },
    )
    urc.branch_switch("main")

    # Run merge with --dry-run
    urc.branch_merge_start(
        "feature-branch",
        message="Dry run merge",
        dry_run=True,
    )

    # Verify: no files from feature branch appeared
    assert not urc.file_exists("feature-main-file.txt"), (
        "Feature main file should NOT exist after dry-run"
    )
    assert not urc.file_exists(f"{link_path}/feature-link-file.txt"), (
        "Feature link file should NOT exist after dry-run"
    )

    assert_in_sync(urc)


@pytest.mark.smoke
def test_link_merge_all_file_conflict_resolve_in_place(new_lore_repo):
    """Default merge stages link file conflicts in place; resolve + commit finishes
    the merge without a `--link` re-entry."""

    urc, link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo, files=SHARED_LINK_FILE_CONFLICT
    )

    # Capture the pre-merge link pin (main's committed link revision)
    # so we can verify it advances after the merge resolves.
    pin_before = link_pin(urc, link_repo.get_id())

    # Default merge no longer fails — it stages the conflict in place.
    # The merge command must succeed (return without exception) even though
    # the linked file has conflict markers; main's merge is skipped, the link
    # pin is updated to the merged-but-conflicted revision, and the parent
    # state carries StateFlags::Conflict so `merge resolve` knows what to do.
    urc.branch_merge_start("feature-branch", message="Merge with link conflict")

    # The conflicting file exists at the mount path with conflict markers
    conflict_file = f"{link_path}/shared-link-file.txt"
    assert urc.file_exists(conflict_file), (
        "Conflicted link file should exist at mount path"
    )
    content = read_text(urc, conflict_file)
    assert "<<<<<<<" in content or ">>>>>>>" in content, (
        f"Conflict markers should be present in {conflict_file} - Got:\n{content}"
    )

    # Resolve the conflict in place — no `--link` re-entry needed
    urc.write_files({conflict_file: "resolved content\n"})
    urc.branch_merge_resolve(conflict_file)

    # Commit finishes the merge: link committed first (commit_link_node),
    # then committing in the parent incorporates the new link pin.
    urc.commit("Merge feature-branch with resolved link conflict")
    urc.push()

    assert_in_sync(urc)

    # Resolved content survived the commit
    content = read_text(urc, conflict_file)
    assert "resolved content" in content, (
        f"File should have resolved content - Got: {content}"
    )

    # Link pin advanced to a new revision
    pin_after = link_pin(urc, link_repo.get_id())
    assert pin_before != pin_after, (
        f"Link pin should have advanced after merge.\n"
        f"Before: {pin_before}\nAfter: {pin_after}"
    )


@pytest.mark.smoke
def test_link_merge_all_file_conflict_abort(new_lore_repo):
    """Default merge with a link file conflict can be aborted, restoring everything."""

    urc, link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo, files=SHARED_LINK_FILE_CONFLICT
    )

    # Capture pin AFTER main's commit (this is the value abort should restore to)
    pin_before = link_pin(urc, link_repo.get_id())

    # Default merge stages the conflict in place
    urc.branch_merge_start("feature-branch", message="Merge with link conflict")

    # Abort with no flags — should roll back the conflicted link's pin and
    # restore on-disk content from main's pre-merge state.
    urc.branch_merge_abort()

    # Working tree matches pre-merge state: main's content is back, no markers
    conflict_file = f"{link_path}/shared-link-file.txt"
    content = read_text(urc, conflict_file)
    assert "main branch content" in content, (
        f"After abort, file should have main's pre-merge content - Got: {content}"
    )
    assert "<<<<<<<" not in content, (
        f"After abort, conflict markers should be gone - Got: {content}"
    )

    # Link pin restored
    pin_after = link_pin(urc, link_repo.get_id())
    assert pin_before == pin_after, (
        f"Link pin should match pre-merge value after abort.\n"
        f"Before: {pin_before}\nAfter: {pin_after}"
    )

    # No staged state left behind
    status = urc.status()
    assert "merge" not in status.lower() or "in progress" not in status.lower(), (
        f"No merge should be in progress after abort - Got:\n{status}"
    )


@pytest.mark.smoke
def test_link_merge_all_mixed_clean_and_conflict(new_lore_repo):
    """One link merges cleanly, another has a file conflict.
    The clean link's merge survives while the user resolves the conflict in place."""

    path_a = "libs/a"
    path_b = "libs/b"
    urc, (link_a, link_b) = make_parent_with_links(
        new_lore_repo,
        {path_a: {"a-base.txt": "a base\n"}, path_b: {"b-shared.txt": "b base\n"}},
        {"main-file.txt": "main base\n"},
    )

    diverge(
        urc,
        {
            f"{path_a}/feature-only.txt": "feature only\n",
            f"{path_b}/b-shared.txt": "feature B content\n",
        },
        {
            f"{path_a}/main-only.txt": "main only\n",
            f"{path_b}/b-shared.txt": "main B content\n",
        },
    )

    # Capture pre-merge pins after main's commit
    pin_a_before = link_pin(urc, link_a.get_id())
    pin_b_before = link_pin(urc, link_b.get_id())

    # Default merge: link A merges cleanly, link B conflicts.
    # Both link pins should be staged (A advanced to merged revision,
    # B advanced to merged-but-conflicted revision). Main is skipped.
    urc.branch_merge_start("feature-branch", message="Merge feature-branch")

    # Both links' file additions visible (A's merged, B's conflicted file present)
    assert urc.file_exists(f"{path_a}/feature-only.txt")
    assert urc.file_exists(f"{path_a}/main-only.txt")
    assert urc.file_exists(f"{path_b}/b-shared.txt")

    # Resolve the B conflict
    urc.write_files({f"{path_b}/b-shared.txt": "resolved B content\n"})
    urc.branch_merge_resolve(f"{path_b}/b-shared.txt")

    urc.commit("Resolve B; merge done")
    urc.push()

    # Both link pins advanced from pre-merge state
    pin_a_after = link_pin(urc, link_a.get_id())
    pin_b_after = link_pin(urc, link_b.get_id())
    assert pin_a_before != pin_a_after, (
        "Link A pin should have advanced (clean merge preserved)"
    )
    assert pin_b_before != pin_b_after, (
        "Link B pin should have advanced (conflict resolved)"
    )

    # Final content reflects expected resolution
    b_content = read_text(urc, f"{path_b}/b-shared.txt")
    assert "resolved B content" in b_content

    assert_in_sync(urc)


@pytest.mark.smoke
def test_link_merge_all_abort_specific_link(new_lore_repo):
    """Abort --link during a multi-repo merge rolls back only that link."""
    link_path = "linked/repo"
    urc, _link_repo = make_parent_with_link(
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
            "feature-main-file.txt": "feature main addition\n",
            f"{link_path}/feature-link-file.txt": "feature link addition\n",
        },
        {
            "main-only-file.txt": "main only addition\n",
            f"{link_path}/main-link-file.txt": "main link addition\n",
        },
    )

    # Start merge with --no-commit
    urc.branch_merge_start(
        "feature-branch",
        message="Merge feature-branch",
        no_commit=True,
    )

    # Verify merge brought in feature files
    assert urc.file_exists("feature-main-file.txt")
    assert urc.file_exists(f"{link_path}/feature-link-file.txt")

    # Abort only the link merge
    urc.branch_merge_abort(link=link_path)

    # Verify: link feature file is gone (link reverted)
    assert not urc.file_exists(f"{link_path}/feature-link-file.txt"), (
        "Feature link file should be gone after link-specific abort"
    )

    # Verify: main feature file is still present (main merge preserved)
    assert urc.file_exists("feature-main-file.txt"), (
        "Feature main file should still be present (main merge not aborted)"
    )

    # Verify: main branch link file is still present
    assert urc.file_exists(f"{link_path}/main-link-file.txt"), (
        "Main link file should still be present"
    )


@pytest.mark.smoke
def test_link_merge_all_mixed_eligibility(new_lore_repo):
    """Default merge skips DisableAutoFollow links but still merges eligible ones."""
    path_follow = "libs/follow"
    path_fixed = "libs/fixed"
    urc, _ = make_parent_with_link(
        new_lore_repo,
        path_follow,
        {"follow.txt": "follow base\n"},
        {"main-file.txt": "main base\n"},
        commit=False,
    )
    link_fixed = make_repo(new_lore_repo, {"fixed.txt": "fixed base\n"})
    # disable_branching → no auto-follow, pin stays fixed even across branches
    add_a_link(urc, link_fixed, link_path=path_fixed, disable_branching=True)

    # Record the fixed link's pin revision — should be unchanged after merge
    fixed_before = link_pin(urc, link_fixed.get_id())

    diverge(
        urc,
        {f"{path_follow}/feature-follow.txt": "feature follow\n"},
        {"main-only.txt": "main only\n"},
    )

    # Default merge — follow link should merge, fixed link should be skipped
    urc.branch_merge_start("feature-branch", message="Mixed eligibility merge")
    urc.push()

    # Follow link's feature file should be present
    assert urc.file_exists(f"{path_follow}/feature-follow.txt"), (
        "Auto-follow link should have been merged"
    )
    # Main repo's feature file should also be present
    assert urc.file_exists("main-only.txt"), "Main file should still be present"

    # Fixed link should still have only its base content
    assert urc.file_exists(f"{path_fixed}/fixed.txt"), (
        "Fixed link base file should persist"
    )

    # The fixed link's pin revision should be unchanged
    fixed_after = link_pin(urc, link_fixed.get_id())
    assert fixed_before == fixed_after, (
        f"Fixed (DisableAutoFollow) link pin should not change.\n"
        f"Before: {fixed_before}\nAfter: {fixed_after}"
    )


@pytest.mark.smoke
def test_link_merge_all_preserves_tracked_branches(new_lore_repo):
    """After default merge, each link's tracked branch stays on main (not feature-branch)."""
    urc, (repo_a, repo_b) = make_parent_with_links(
        new_lore_repo,
        {"libs/a": {"a.txt": "a base\n"}, "libs/b": {"b.txt": "b base\n"}},
        {"main-file.txt": "main base\n"},
    )

    urc.branch_create("feature-branch")
    urc.write_commit_push(
        "Feature branch additions",
        {"libs/a/feature-a.txt": "feature a\n", "libs/b/feature-b.txt": "feature b\n"},
    )

    urc.branch_switch("main")
    urc.branch_merge_start("feature-branch", message="Default merge")
    urc.push()

    assert_link_on_branch(urc, "libs/a", repo_a, "main")
    assert_link_on_branch(urc, "libs/b", repo_b, "main")


@pytest.mark.smoke
def test_link_merge_abort_all_restores_link_pins(new_lore_repo):
    """After branch merge abort, each link's pin/branch matches the pre-merge snapshot."""
    urc, (link_a, link_b) = make_parent_with_links(
        new_lore_repo,
        {"libs/a": {"a.txt": "a base\n"}, "libs/b": {"b.txt": "b base\n"}},
        {"main-file.txt": "main base\n"},
    )

    # Snapshot before any feature branch activity
    pins_before = {
        repo.get_id(): link_pin(urc, repo.get_id()) for repo in (link_a, link_b)
    }

    urc.branch_create("feature-branch")
    urc.write_commit_push(
        "Feature branch additions",
        {"libs/a/feature-a.txt": "feature a\n", "libs/b/feature-b.txt": "feature b\n"},
    )

    urc.branch_switch("main")
    urc.branch_merge_start("feature-branch", message="Default merge", no_commit=True)

    # Verify feature files are present during the pending merge
    assert urc.file_exists("libs/a/feature-a.txt")
    assert urc.file_exists("libs/b/feature-b.txt")

    urc.branch_merge_abort()

    # Files should be rolled back for both links
    assert not urc.file_exists("libs/a/feature-a.txt"), (
        "Link A feature file should be gone after abort"
    )
    assert not urc.file_exists("libs/b/feature-b.txt"), (
        "Link B feature file should be gone after abort"
    )

    # Both pins should match the pre-merge snapshot
    for repo_id, pin_before in pins_before.items():
        pin_after = link_pin(urc, repo_id)
        assert pin_before == pin_after, (
            f"Link {repo_id} pin should be restored after abort.\n"
            f"Before: {pin_before}\nAfter: {pin_after}"
        )

    assert not has_pending_merge(urc), "No merge should be in progress after abort"


@pytest.mark.smoke
def test_link_merge_all_no_link_changes(new_lore_repo):
    """Default merge succeeds when only the main repo has diverged and linked repo is untouched."""
    link_path = "linked/repo"
    urc, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link content\n",
        },
        {
            "main-file.txt": "main base\n",
        },
    )

    # Capture link pin revision before any divergence — should stay unchanged
    before = link_pin(urc, link_repo.get_id())

    diverge(
        urc, {"feature-main.txt": "feature main\n"}, {"main-only.txt": "main only\n"}
    )

    # Default merge — linked repo has no divergence, should succeed cleanly
    urc.branch_merge_start("feature-branch", message="No-link-divergence merge")
    urc.push()

    # Main files from both branches present
    assert urc.file_exists("feature-main.txt")
    assert urc.file_exists("main-only.txt")

    # Link pin should not have changed (no divergence → no new linked revision)
    after = link_pin(urc, link_repo.get_id())
    assert before == after, (
        f"Link pin should be unchanged when linked repo hasn't diverged.\n"
        f"Before: {before}\nAfter: {after}"
    )


@pytest.mark.smoke
def test_link_merge_all_sequential(new_lore_repo):
    """Two sequential default merges from the same feature branch succeed."""
    link_path = "linked/repo"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link base\n",
        },
        {
            "main-file.txt": "main base\n",
        },
    )

    # Round 1: feature branch → main, both via default merge
    urc.branch_create("feature-branch")
    urc.write_commit_push(
        "Round 1 additions",
        {
            "round1-main.txt": "round1 main\n",
            f"{link_path}/round1-link.txt": "round1 link\n",
        },
    )

    urc.branch_switch("main")
    urc.branch_merge_start("feature-branch", message="Round 1 merge")
    urc.push()

    assert urc.file_exists("round1-main.txt")
    assert urc.file_exists(f"{link_path}/round1-link.txt")

    # Round 2: sync feature from main, add more, merge again
    urc.branch_switch("feature-branch")
    urc.sync()
    urc.branch_merge_start("main", message="Pull main into feature")
    urc.push()

    urc.write_commit_push(
        "Round 2 additions",
        {
            "round2-main.txt": "round2 main\n",
            f"{link_path}/round2-link.txt": "round2 link\n",
        },
    )

    urc.branch_switch("main")
    urc.branch_merge_start("feature-branch", message="Round 2 merge")
    urc.push()

    # All files from both rounds should be present
    for f in [
        "round1-main.txt",
        "round2-main.txt",
        f"{link_path}/round1-link.txt",
        f"{link_path}/round2-link.txt",
    ]:
        assert urc.file_exists(f), f"{f} should be present after sequential merges"

    # Verify the pin is correct (sync realizes from link pin)
    urc.sync()
    assert urc.file_exists(f"{link_path}/round1-link.txt")
    assert urc.file_exists(f"{link_path}/round2-link.txt")


@pytest.mark.smoke
def test_link_merge_all_push_and_clone(new_lore_repo):
    """After default merge and push, a fresh clone correctly follows link pins."""
    link_path = "linked/repo"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link base\n",
        },
        {
            "main-file.txt": "main base\n",
        },
    )

    # Divergent content in the linked repo across branches
    diverge(
        urc,
        {f"{link_path}/feature-only.txt": "feature only\n"},
        {f"{link_path}/main-only.txt": "main only\n"},
    )

    urc.branch_merge_start("feature-branch", message="Default merge")
    urc.push()

    # A fresh clone of the parent should see both branches' files in the linked repo
    clone = urc.clone()
    assert clone.file_exists(f"{link_path}/feature-only.txt"), (
        "Clone should have feature branch linked file (pin points at merged revision)"
    )
    assert clone.file_exists(f"{link_path}/main-only.txt"), (
        "Clone should have main branch linked file (pin points at merged revision)"
    )


@pytest.mark.smoke
def test_link_merge_abort_ignore_links_no_conflicts(new_lore_repo):
    """abort --ignore-links on a clean merge keeps link pin updates as staged changes."""
    link_path = "linked/repo"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link base\n",
        },
        {
            "main-file.txt": "main base\n",
        },
    )

    # No conflicts: both branches add independent files in the linked repo
    diverge(
        urc,
        {
            f"{link_path}/feature-link.txt": "feature link\n",
            "feature-main.txt": "feature main\n",
        },
        {f"{link_path}/main-link.txt": "main link\n"},
    )

    # Start merge with --no-commit; no conflicts in main or link
    urc.branch_merge_start(
        "feature-branch", message="Clean default merge", no_commit=True
    )

    # Before selective abort: feature files are present
    assert urc.file_exists(f"{link_path}/feature-link.txt")
    assert urc.file_exists("feature-main.txt")

    # Selective main abort — keeps link pin update, drops main merge
    urc.branch_merge_abort(ignore_links=True)

    # Link merge result should remain
    assert urc.file_exists(f"{link_path}/feature-link.txt"), (
        "Feature link file should be preserved after --ignore-links abort"
    )
    assert urc.file_exists(f"{link_path}/main-link.txt"), (
        "Main link file should still be present after --ignore-links abort"
    )

    # Main merge should be reverted
    assert not urc.file_exists("feature-main.txt"), (
        "Feature main file should be gone after --ignore-links abort"
    )

    # The remaining staged state should be committable without merge flags
    urc.commit("Commit only the link pin updates")
    urc.push()

    assert_in_sync(urc)


@pytest.mark.smoke
def test_link_merge_abort_ignore_links_with_link_conflicts(new_lore_repo):
    """A link merge that produced file conflicts, then aborted with --ignore-links,
    must not leave .mine/.theirs/.base sidecars or marker bytes orphaned in the
    link mount. The parent has no merge metadata after the abort+re-pin, so any
    leftover artifacts would be unattributable."""
    urc, _link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo,
        files=[
            {
                "path": "shared.txt",
                "base": "link base\n",
                "mine": "main content\n",
                "theirs": "feature content\n",
            }
        ],
    )

    # Default merge — link conflicts, parent state set as merge in conflict
    urc.branch_merge_start(
        "feature-branch", message="Conflicting merge", no_commit=True
    )

    file_path = f"{link_path}/shared.txt"
    mine_sidecar = f"{file_path}.mine"
    theirs_sidecar = f"{file_path}.theirs"
    base_sidecar = f"{file_path}.base"

    # Sanity: after the merge, the file should have either inline markers (for
    # text conflicts the text merger handled) OR sidecars (for unmergeable
    # binary conflicts). Either form is an artifact that abort must clean up.
    mid_merge_content = read_text(urc, file_path)
    has_inline_markers = ("<<<<<<<" in mid_merge_content) or (
        ">>>>>>>" in mid_merge_content
    )
    has_sidecars = (
        urc.file_exists(mine_sidecar)
        or urc.file_exists(theirs_sidecar)
        or urc.file_exists(base_sidecar)
    )
    assert has_inline_markers or has_sidecars, (
        f"Expected mid-merge artifacts (inline markers or sidecars). Content was:\n{mid_merge_content}"
    )

    # Abort with --ignore-links: parent merge metadata stripped, link pins kept.
    # The on-disk markers/sidecars must not be left orphaned.
    urc.branch_merge_abort(ignore_links=True)

    assert not urc.file_exists(mine_sidecar), (
        f"Mine sidecar {mine_sidecar} should be cleaned after abort --ignore-links"
    )
    assert not urc.file_exists(theirs_sidecar), (
        f"Theirs sidecar {theirs_sidecar} should be cleaned after abort --ignore-links"
    )
    assert not urc.file_exists(base_sidecar), (
        f"Base sidecar {base_sidecar} should be cleaned after abort --ignore-links"
    )

    # The file's inline markers should also be gone — abort --ignore-links keeps
    # the link pin, but it should not leave merge-conflict markers in committed
    # link content. The link's pin should resolve to a clean state, not a
    # merged-but-conflicted one with markers.
    if urc.file_exists(file_path):
        post_abort_content = read_text(urc, file_path)
        assert (
            "<<<<<<<" not in post_abort_content and ">>>>>>>" not in post_abort_content
        ), (
            f"Inline conflict markers should be cleaned. Content was:\n{post_abort_content}"
        )


@pytest.mark.smoke
def test_link_merge_start_ignore_links(new_lore_repo):
    """`merge start --ignore-links` merges only the parent repo. The link pin
    is unchanged and the source-side link files do not appear at the mount.
    """

    link_path = "linked/repo"
    urc, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link base\n",
        },
        {
            "main-file.txt": "main base\n",
        },
    )

    diverge(
        urc,
        {
            "feature-only.txt": "feature only main\n",
            f"{link_path}/feature-link.txt": "feature only in link\n",
        },
        {"main-only.txt": "main only\n"},
    )

    pin_before = link_pin(urc, link_repo.get_id())

    # Merge with --ignore-links — should merge only the parent
    urc.branch_merge_start(
        "feature-branch", message="Merge main only", ignore_links=True
    )

    # Parent's feature file is now on main, and main's own file remains
    assert urc.file_exists("feature-only.txt")
    assert urc.file_exists("main-only.txt")

    # Link pin should be unchanged — link wasn't touched
    pin_after = link_pin(urc, link_repo.get_id())
    assert pin_before == pin_after, (
        f"Link pin should be unchanged with --ignore-links.\n"
        f"Before: {pin_before}\nAfter: {pin_after}"
    )

    # The link's feature-side content should NOT have been realized at the
    # mount path (link merge skipped entirely).
    assert not urc.file_exists(f"{link_path}/feature-link.txt"), (
        "Feature-side link file should not appear at mount with --ignore-links"
    )

    urc.push()
    assert_in_sync(urc)


@pytest.mark.smoke
def test_link_merge_start_ignore_links_link_conflict(new_lore_repo):
    """`merge start --ignore-links` succeeds even when the link would have a
    file conflict, because the link is not consulted at all.
    """

    urc, link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo,
        files=[
            {
                "path": "shared.txt",
                "base": "base\n",
                "mine": "main\n",
                "theirs": "feature\n",
            }
        ],
    )

    pin_before = link_pin(urc, link_repo.get_id())

    # Merge with --ignore-links — the link's would-be conflict is ignored
    # since the link is skipped entirely. The merge succeeds with no
    # conflicts to resolve.
    urc.branch_merge_start(
        "feature-branch",
        message="Merge main only despite link conflict",
        ignore_links=True,
    )

    # No conflict markers anywhere — link wasn't touched
    content = read_text(urc, f"{link_path}/shared.txt")
    assert "<<<<<<<" not in content, (
        f"No conflict markers expected with --ignore-links - Got: {content}"
    )

    pin_after = link_pin(urc, link_repo.get_id())
    assert pin_before == pin_after

    urc.push()
    assert_in_sync(urc)


@pytest.mark.smoke
def test_link_merge_into_ignore_links(new_lore_repo):
    """`merge into <branch> <message> --ignore-links` skips link content and
    merges only the parent repo, with the auto-commit semantics of `merge into`.
    """

    link_path = "linked/repo"
    urc, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link base\n",
        },
        {
            "main-file.txt": "main base\n",
        },
    )

    # Capture main's link pin BEFORE branching — this is what `--ignore-links`
    # `merge into main` should leave unchanged on the main branch.
    main_pin_before = link_pin(urc, link_repo.get_id())

    urc.branch_create("feature-branch")
    urc.write_commit_push(
        "Feature changes",
        {
            "feature-only.txt": "feature only\n",
            f"{link_path}/feature-link.txt": "feature link\n",
        },
    )

    # `merge into main --ignore-links` from feature-branch — folds
    # feature-branch's parent changes into main without touching the link.
    urc.branch_merge_into(
        "main", "Merge feature into main, ignore links", ignore_links=True
    )

    # We're still on feature-branch (merge into pushes into the OTHER branch
    # without switching). Switch to main to verify what landed.
    urc.branch_switch("main")
    urc.sync()

    # Feature's parent file is on main
    assert urc.file_exists("feature-only.txt")

    # Link's source-side file is NOT realized at the mount path on main
    assert not urc.file_exists(f"{link_path}/feature-link.txt"), (
        "Feature-side link file should not appear with --ignore-links"
    )

    # Link pin on main is unchanged from its pre-branch state — `--ignore-links`
    # didn't merge any link revisions.
    main_pin_after = link_pin(urc, link_repo.get_id())
    assert main_pin_before == main_pin_after, (
        f"Main's link pin should be unchanged after --ignore-links merge_into.\n"
        f"Before: {main_pin_before}\nAfter: {main_pin_after}"
    )


@pytest.mark.smoke
def test_link_merge_start_ignore_links_link_mutex(new_lore_repo):
    """Clap rejects the `--ignore-links --link <path>` combination at the CLI
    layer."""
    link_path = "linked/repo"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link\n",
        },
        {
            "main-file.txt": "main\n",
        },
    )

    urc.branch_create("feature-branch")
    urc.write_commit_push("Feature change", {"f.txt": "f\n"})

    urc.branch_switch("main")

    # Clap rejects the two flags together before the merge starts.
    with pytest.raises(ImproperArgumentsError):
        urc.branch_merge_start(
            "feature-branch",
            message="Should fail",
            link=link_path,
            ignore_links=True,
        )


@pytest.mark.smoke
def test_link_merge_abort_all_then_resume_multiple_links(new_lore_repo):
    """Default abort with multiple links cleanly rolls everything back, and a
    subsequent re-attempted merge succeeds — exercises the abort-then-resume
    composition with N>1 links."""
    path_a = "libs/a"
    path_b = "libs/b"
    urc, _ = make_parent_with_links(
        new_lore_repo,
        {path_a: {"a-file.txt": "a base\n"}, path_b: {"b-file.txt": "b base\n"}},
        {"main-file.txt": "main base\n"},
    )

    diverge(
        urc,
        {
            "feature-main.txt": "feature main\n",
            f"{path_a}/feature-a.txt": "feature a\n",
            f"{path_b}/feature-b.txt": "feature b\n",
        },
        {
            "main-only.txt": "main only\n",
            f"{path_a}/main-a.txt": "main a\n",
            f"{path_b}/main-b.txt": "main b\n",
        },
    )

    # Start merge with --no-commit so we can abort
    urc.branch_merge_start(
        "feature-branch",
        message="First attempt",
        no_commit=True,
    )

    # Both links and main staged the feature files
    assert urc.file_exists("feature-main.txt")
    assert urc.file_exists(f"{path_a}/feature-a.txt")
    assert urc.file_exists(f"{path_b}/feature-b.txt")

    # Default abort — rolls back main and BOTH link pins
    urc.branch_merge_abort()

    # Feature files gone from main and both links
    assert not urc.file_exists("feature-main.txt"), (
        "Feature main file should be gone after abort"
    )
    assert not urc.file_exists(f"{path_a}/feature-a.txt"), (
        "Feature link A file should be gone after abort"
    )
    assert not urc.file_exists(f"{path_b}/feature-b.txt"), (
        "Feature link B file should be gone after abort"
    )

    # Main files still present in all three repos
    assert urc.file_exists("main-only.txt")
    assert urc.file_exists(f"{path_a}/main-a.txt")
    assert urc.file_exists(f"{path_b}/main-b.txt")

    # Re-attempt the merge — must succeed and produce the same end state
    urc.branch_merge_start("feature-branch", message="Second attempt")
    urc.push()

    for f in [
        "feature-main.txt",
        "main-only.txt",
        f"{path_a}/feature-a.txt",
        f"{path_a}/main-a.txt",
        f"{path_b}/feature-b.txt",
        f"{path_b}/main-b.txt",
    ]:
        assert urc.file_exists(f), f"{f} should be present after re-attempted merge"

    urc.sync()
    assert urc.file_exists(f"{path_a}/feature-a.txt"), (
        "Link A feature file should persist after sync (pin is correct)"
    )
    assert urc.file_exists(f"{path_b}/feature-b.txt"), (
        "Link B feature file should persist after sync (pin is correct)"
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "link_scoped, message_paths",
    [(False, MERGE_LINKS), (True, ["./linked/repo/"])],
    ids=["all-links", "link-scoped-unnormalized-path"],
)
def test_link_merge_per_link_message(new_lore_repo, link_scoped, message_paths):
    """An auto-committed merge gives each linked repository its own message."""
    urc, link_repos = diverged_link_branches(new_lore_repo)
    link_messages = {path: f"Merge into {path}" for path in message_paths}

    urc.branch_merge_start(
        "feature-branch",
        message="Merge parent",
        link=MERGE_LINKS[0] if link_scoped else None,
        link_messages=link_messages,
    )
    urc.push()

    assert urc.revision_info(check=True, no_pager=True).message == "Merge parent"
    for link_repo, message in zip(link_repos, link_messages.values()):
        link_repo.sync()
        assert link_repo.revision_info(check=True, no_pager=True).message == message
        assert link_repo.file_exists("feature.txt") and link_repo.file_exists(
            "main.txt"
        )


@pytest.mark.smoke
@pytest.mark.parametrize("message_path", ["not/a/link", "main.txt"])
def test_link_merge_rejects_unknown_link_message_path(new_lore_repo, message_path):
    """A per-link message for a path that is not a link fails before merging."""
    urc, _link_repos = diverged_link_branches(new_lore_repo)
    revision_before = urc.revision_info(check=True, no_pager=True).revision

    with pytest.raises(ImproperArgumentsError):
        urc.branch_merge_start(
            "feature-branch",
            message="Merge parent",
            link_messages={message_path: "Merge link"},
        )

    assert urc.revision_info(check=True, no_pager=True).revision == revision_before


@pytest.mark.smoke
@pytest.mark.parametrize("pinned", [False, True], ids=["tracking", "pinned"])
def test_link_merge_all_of_a_branch_moving_a_link_to_another_path_with_incoming_changes(
    new_lore_repo, pinned
):
    """A default merge of a branch that removes a link and links its repository at another
    path merges the repository there, so the link holds main's changes to the repository as
    well."""
    urc, link_repo = merge_a_branch_removing_a_link(new_lore_repo, True, pinned)
    urc.push()

    assert registered_links(urc) == {"libs/new": link_repo.get_id()}
    exposed = sorted(
        ["linked.txt", "main.txt", "shared.txt"] + ([] if pinned else ["feature.txt"])
    )
    for repo in [urc, urc.clone()]:
        assert not repo.path_exists("libs/old"), "the merge should remove the old mount"
        assert mount_listing(repo, "libs/new") == exposed, (
            "the added link should expose the revision the merged branch pins"
        )


@pytest.mark.smoke
@pytest.mark.parametrize("conflict", [None, "shared.txt"], ids=["clean", "conflicted"])
def test_link_merge_all_of_a_branch_removing_a_link_changed_here_takes_the_removal(
    new_lore_repo, conflict
):
    """A link the merged branch removes while this branch changed its repository through it
    conflicts at the mount, once a conflict inside it is resolved. Taking the merged side
    removes the link with its merge, which taking this branch's side again can't restore, and
    the merge commits."""
    urc, _ = merge_a_branch_removing_a_link(
        new_lore_repo, added=False, pinned=False, conflict=conflict
    )
    if conflict:
        resolve_the_conflict_inside_the_removed_link(urc)
    assert urc.unresolved_paths() == {"libs/old"}

    urc.branch_merge_resolve_theirs("libs/old")
    with pytest.raises(NotSupportedError, match="whose repository the merge merged"):
        urc.branch_merge_resolve_mine("libs/old")
    urc.commit("Merge feature-branch")
    urc.push()

    for repo in [urc, urc.clone()]:
        assert registered_links(repo) == {}
        assert not repo.path_exists("libs/old"), "the merge should remove the mount"


@pytest.mark.smoke
def test_link_merge_all_of_a_branch_removing_a_link_changed_here_keeps_the_link(
    new_lore_repo,
):
    """Keeping a link the merged branch removed, once a conflict inside it is resolved, keeps
    its repository's merge: the link holds both branches' changes to it, and its merge lands on
    linked main with the parent's."""
    urc, link_repo = merge_a_branch_removing_a_link(
        new_lore_repo, added=False, pinned=False, conflict="shared.txt"
    )
    resolve_the_conflict_inside_the_removed_link(urc)

    urc.branch_merge_resolve_mine("libs/old")
    urc.commit("Merge feature-branch")
    urc.push()

    exposed = ["feature.txt", "linked.txt", "main.txt", "shared.txt"]
    for repo in [urc, urc.clone()]:
        assert registered_links(repo) == {"libs/old": link_repo.get_id()}
        assert mount_listing(repo, "libs/old") == exposed
    link_repo.sync()
    assert link_repo.file_exists("feature.txt") and link_repo.file_exists("main.txt")


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("change", "into", "resolve", "removed"),
    [
        ("edit_inside", "main", "mine", "link"),
        ("edit_inside", "feature-branch", "theirs", "link"),
        ("edit_inside", "feature-branch", "bare", "link"),
        ("edit_inside", "main", "theirs", "directory"),
        ("edit_inside", "feature-branch", "theirs", "directory"),
        ("edit_inside_both", "main", "mine", "link"),
        ("edit_inside_both", "feature-branch", "theirs", "link"),
        ("pin_update", "main", "mine", "link"),
        ("pin_update", "feature-branch", "mine", "link"),
        ("branch_change", "feature-branch", "theirs", "link"),
        ("flag_change", "main", "theirs", "link"),
        ("flag_change", "feature-branch", "theirs", "link"),
    ],
)
def test_link_merge_of_a_link_removed_on_one_branch_and_changed_on_the_other_conflicts(
    new_lore_repo, change, into, resolve, removed
):
    """A link one branch removed, alone or with the directory holding it, and the other
    changed, through its mount or in its row, conflicts at the mount in both directions of the
    merge. The side holding the link keeps main's row with both branches' changes to its
    repository, which a following link lands on its linked branch with, and the removing side,
    bare resolve on it among them, leaves no link; the directory's other files go either way.
    The revision verifies, clones the same, and a merge after it has nothing left."""
    urc, link_repo, row, files = link_removed_on_feature_and_changed_on_main(
        new_lore_repo, change, removed
    )
    merged = "main" if into == "feature-branch" else "feature-branch"
    urc.branch_switch(into)
    urc.branch_merge_start(merged, message=f"Merge {merged}")
    assert urc.unresolved_paths() == {"libs/old"}

    if resolve == "bare":
        urc.branch_merge_resolve("libs/old")
    else:
        getattr(urc, f"branch_merge_resolve_{resolve}")("libs/old")
    urc.commit(f"Merge {merged}")

    holds_link = (into == "main") == (resolve != "theirs")

    def assert_holds_the_side_named(repo: Lore):
        if holds_link:
            assert merged_link_row(repo, "libs/old") == row
            assert mounted_files(repo, "libs/old") == files
        else:
            assert registered_links(repo) == {}
            assert not repo.path_exists("libs/old")
        if removed == "directory":
            assert not repo.path_exists("libs/readme.txt"), (
                "the removed directory's other files must go"
            )

    assert_merge_settled(urc, merged, assert_holds_the_side_named)
    if holds_link and row[2] is None:
        linked = link_repo.clone(branch=into)
        assert linked.branch_info().local_latest == link_pin(urc, link_repo.get_id()), (
            "the link must pin the latest of the linked branch it follows"
        )


@pytest.mark.smoke
@pytest.mark.parametrize("other", ["unrelated", "removed"])
def test_link_merge_of_a_link_removed_on_one_branch_and_left_or_removed_on_the_other_removes_it(
    new_lore_repo, other
):
    """A link one branch removed is removed by a merge with a branch that changed something
    else, or removed it too, and commits, leaving out a per-link message naming it."""
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        "libs/old",
        {"linked.txt": "linked base\n"},
        {"main-file.txt": "main base\n"},
    )
    urc.branch_create("feature-branch")
    remove_link(urc, "libs/old")
    urc.branch_switch("main")
    if other == "removed":
        remove_link(urc, "libs/old")
    else:
        urc.write_commit_push("Main changes the parent", {"main-file.txt": "main\n"})

    urc.branch_merge(
        "feature-branch",
        message="Merge feature-branch",
        link_messages={"libs/old": "Merge the removed link"} if other == "unrelated" else None,
    )

    assert_nothing_staged(urc, "the merge should commit")
    assert registered_links(urc) == {}
    assert not urc.path_exists("libs/old")


@pytest.mark.smoke
@pytest.mark.parametrize("pinned", [False, True], ids=["tracking", "pinned"])
@pytest.mark.parametrize(
    "added", [False, True], ids=["removed", "removed and added elsewhere"]
)
def test_link_merge_abort_all_of_a_branch_removing_a_link(new_lore_repo, pinned, added):
    """Aborting a merge that removes a link puts the link back where it was."""
    urc, link_repo = merge_a_branch_removing_a_link(
        new_lore_repo, added, pinned, conflict="main-file.txt"
    )

    urc.branch_merge_abort()

    assert registered_links(urc) == {"libs/old": link_repo.get_id()}
    assert sorted(os.listdir(os.path.join(urc.path, "libs"))) == ["old"]
    assert mount_listing(urc, "libs/old") == ["linked.txt", "main.txt", "shared.txt"]
    assert_nothing_staged(urc, "the abort should leave nothing staged")


@pytest.mark.smoke
def test_link_merge_all_resumed_after_the_merged_branch_removes_a_conflicted_link(
    new_lore_repo,
):
    """A merge stopped on a conflict in a link, resumed once the merged branch has removed that
    link, conflicts at the mount, and taking the merged side carries the removal."""
    urc, _, link_path = setup_link_merge_conflict(new_lore_repo, link_path="libs/old")
    urc.branch_merge_start("feature-branch", message="Merge feature-branch")
    remove_link(urc.clone(branch="feature-branch"), link_path)

    resolve_the_only_conflict(urc, f"{link_path}/data.txt")
    urc.branch_merge_start("feature-branch", message="Merge feature-branch")
    assert urc.unresolved_paths() == {link_path}

    urc.branch_merge_resolve_theirs(link_path)
    urc.commit("Merge feature-branch")

    assert registered_links(urc) == {}
    assert not urc.path_exists(link_path)
    assert_nothing_staged(urc, "the merge should commit with nothing left staged")


@pytest.mark.smoke
@pytest.mark.parametrize("side", ["mine", "theirs"])
def test_link_merge_all_of_a_branch_linking_another_repository_at_a_removed_link(
    new_lore_repo, side
):
    """A branch that removes a link this branch changed, and links another repository at its
    path, conflicts at the mount. Either side commits whole: the link with both branches'
    changes to its repository, or the other repository at the pin the merged branch gives it."""
    urc, link_repo = make_parent_with_link(
        new_lore_repo,
        "libs/old",
        {"linked.txt": "linked base\n"},
        {"main-file.txt": "main base\n"},
    )
    other_repo = make_repo(new_lore_repo, {"other.txt": "other\n"})

    urc.branch_create("feature-branch")
    urc.write_commit_push("Feature changes the link", {"libs/old/feature.txt": "f\n"})
    remount(urc, "libs/old", other_repo.get_id(), "/")
    other_pin = link_pin(urc, other_repo.get_id())

    urc.branch_switch("main")
    urc.write_commit_push("Main changes the link", {"libs/old/main.txt": "m\n"})
    urc.branch_merge("feature-branch", message="Merge feature-branch")
    assert urc.unresolved_paths() == {"libs/old"}

    getattr(urc, f"branch_merge_resolve_{side}")("libs/old")
    urc.commit("Merge feature-branch")
    urc.push()

    kept, exposed = (
        (link_repo, ["feature.txt", "linked.txt", "main.txt"])
        if side == "mine"
        else (other_repo, ["other.txt"])
    )
    assert registered_links(urc) == {"libs/old": kept.get_id()}
    if side == "theirs":
        assert link_pin(urc, other_repo.get_id()) == other_pin
    for repo in [urc, urc.clone()]:
        assert mount_listing(repo, "libs/old") == exposed


@pytest.mark.smoke
def test_link_merge_abort_of_a_merge_resumed_after_the_merged_branch_removes_a_link(
    new_lore_repo,
):
    """A merge resumed after the merged branch removed a conflicted link, which then stops on
    that removal and a conflict of the parent's own, aborts back to the link where it was."""
    urc, link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo, link_path="libs/old"
    )
    urc.write_commit_push("Main changes the parent", {"main-file.txt": "main\n"})
    remover = urc.clone(branch="feature-branch")
    remover.write_commit_push(
        "Feature changes the parent", {"main-file.txt": "feature\n"}
    )
    urc.branch_merge_start("feature-branch", message="Merge feature-branch")
    conflicted = f"{link_path}/data.txt"
    remove_link(remover, link_path)
    resolve_the_only_conflict(urc, conflicted)
    urc.branch_merge_start("feature-branch", message="Merge feature-branch")
    assert urc.unresolved_paths() == {link_path, "main-file.txt"}

    urc.branch_merge_abort()

    assert registered_links(urc) == {link_path: link_repo.get_id()}
    assert read_text(urc, conflicted) == "mine\n", (
        "the abort should restore the link's pre-merge content"
    )
    assert_nothing_staged(urc, "the abort should leave nothing staged")


@pytest.mark.smoke
def test_link_merge_all_resumed_after_a_failed_link_merges_the_links_merged_before_it(
    new_lore_repo,
):
    """A merge stopped on a conflict in its first link and resolved, resumed, merges a link the
    merged branch has changed since, conflicting, and fails at another. Resumed again once the
    merged branch has taken back the mount that failed it, it merges the conflicted link again and
    stops on its conflict, keeping the first link's resolution."""
    urc, nested = parent_with_a_link_merging_into_a_failure(new_lore_repo)
    urc.branch_merge_start("feature-branch", message="Merge feature-branch")
    resolve_the_only_conflict(urc, "libs/first/data.txt")

    feature = mount_part_inside_the_second_link_on_feature(urc, nested)
    feature.write_commit_push(
        "Feature changes the other link",
        {"libs/other/feature.txt": "feature\n", "libs/other/other.txt": "feature\n"},
    )
    start_the_merge_failing_at_the_second_link(urc)
    unmount_the_part_inside_the_second_link(feature)

    urc.branch_merge_start("feature-branch", message="Merge feature-branch")
    resolve_the_only_conflict(urc, "libs/other/other.txt")
    urc.branch_merge_start("feature-branch", message="Merge feature-branch")
    urc.push()

    for repo in [urc, urc.clone()]:
        assert_link_holds(
            repo,
            "libs/first",
            {
                "data.txt": "resolved\n",
                "feature.txt": "feature\n",
                "main.txt": "main\n",
            },
        )
        assert_link_holds(
            repo,
            "libs/other",
            {
                "feature.txt": "feature\n",
                "main.txt": "main\n",
                "other.txt": "resolved\n",
            },
        )


@pytest.mark.smoke
@pytest.mark.parametrize("pinned", [False, True], ids=["tracking", "pinned"])
@pytest.mark.parametrize("how", LINK_MOVES.keys())
def test_link_merge_all_of_a_branch_moving_a_link(new_lore_repo, pinned, how):
    """A link the merged branch renames in case, or carries along with a directory renamed in
    case, is merged in its own right where it moves to. The diff holds a directory moved elsewhere
    as a delete and an add, so the merge carries the removal of the link inside it, and merges
    the repository of the link the branch adds there."""
    moved, destination, exposed = LINK_MOVES[how]
    urc, link_repo = merge_a_branch_moving_a_link(new_lore_repo, pinned, moved)
    urc.push()

    assert registered_links(urc) == {destination: link_repo.get_id()}
    for repo in [urc, urc.clone()]:
        assert mount_listing(repo, destination) == exposed


@pytest.mark.smoke
@pytest.mark.parametrize("pinned", [False, True], ids=["tracking", "pinned"])
@pytest.mark.parametrize("how", LINK_MOVES.keys())
def test_link_merge_abort_of_a_branch_moving_a_link(new_lore_repo, pinned, how):
    """Aborting a merge that moves a link, or the directory holding it, puts the link back where
    it was."""
    moved = LINK_MOVES[how][0]
    urc, link_repo = merge_a_branch_moving_a_link(
        new_lore_repo, pinned, moved, conflict=True
    )
    assert urc.unresolved_paths() == {"main-file.txt"}

    urc.branch_merge_abort()

    assert registered_links(urc) == {"libs/old": link_repo.get_id()}
    root = os.listdir(urc.path)
    assert "libs" in root and "Libs" not in root and "vendor" not in root
    assert os.listdir(os.path.join(urc.path, "libs")) == ["old"]
    assert mount_listing(urc, "libs/old") == ["linked.txt", "main.txt"]
    assert_nothing_staged(urc, "the abort should leave nothing staged")


@pytest.mark.smoke
@pytest.mark.parametrize(
    "link",
    [None, "vendor/b", "mine", NESTED_LINK],
    ids=["all", "link", "mine", "nested"],
)
def test_link_merge_all_merges_a_nested_link(new_lore_repo, link):
    """A merge, of every link, of the outer link alone or of the nested link alone, merges the
    repository of a link nested inside another link, so each branch's changes inside the merged
    repositories arrive, each repository pins the merge of the one it links, and the merge pushes
    and verifies. Merging a link again changes nothing. A conflict in the outer link resolves to
    one side beside the nested link's merge."""
    urc, repo_b, repo_c, outer, nested = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "deps/c"
    )
    main_changes = {f"{nested}/main.txt": "main\n", f"{outer}/main.txt": "main\n"}
    if link == "mine":
        main_changes[f"{outer}/b-root.txt"] = "main\n"
    diverge(
        urc,
        {f"{nested}/c-data/inner.txt": "feature\n", f"{outer}/b-root.txt": "feature\n"},
        main_changes,
        branch="feature",
    )

    output = urc.branch_merge_start(
        "feature", message="Merge feature", link=None if link == "mine" else link, level="debug"
    )
    if link == "mine":
        assert urc.unresolved_paths() == {f"{outer}/b-root.txt"}
        urc.branch_merge_resolve_mine()
        urc.commit("Merge feature")
    urc.push()
    asked = {"vendor/b": [repo_b, repo_c], NESTED_LINK: [repo_c]}.get(link, [urc, repo_b, repo_c])
    assert queries_of_branch(output, urc.branch_info("feature").id) == {
        repo.get_id(): 1 for repo in asked
    }

    b_root = {"mine": "main\n", NESTED_LINK: "content from repository B\n"}
    for repo in [urc, urc.clone()]:
        assert_files_hold(
            repo,
            {
                "a-root.txt": "content from repository A\n",
                f"{nested}/c-data/inner.txt": "feature\n",
                f"{nested}/main.txt": "main\n",
                f"{outer}/b-root.txt": b_root.get(link, "feature\n"),
                f"{outer}/main.txt": "main\n",
            },
        )
    for linked in [repo_b, repo_c]:
        linked.sync()
        assert link_pins(urc, linked.get_id()) == [linked.branch_info().local_latest]
    assert_files_hold(repo_c, {"c-data/inner.txt": "feature\n", "main.txt": "main\n"})
    urc.repository_verify()

    if link in ["vendor/b", NESTED_LINK]:
        latest = urc.branch_info().local_latest
        urc.branch_merge_start("feature", message="Merge feature again", link=link)
        assert urc.branch_info().local_latest == latest
        assert_nothing_staged(urc)


@pytest.mark.smoke
@pytest.mark.parametrize(
    "link, through",
    [
        (None, None),
        ("vendor/b", None),
        (NESTED_LINK, None),
        (NESTED_LINK, NESTED_LINK),
        (NESTED_LINK, "vendor/b"),
    ],
    ids=["all", "link", "nested", "nested-commit-link", "nested-commit-outer-link"],
)
def test_link_merge_all_conflict_in_a_nested_link(new_lore_repo, link, through):
    """A conflict inside a link nested in another link, which a merge of every link, of the outer
    link alone or of the nested link alone marks, refuses a commit and a resolve to one side.
    Resolved with no path named, the merge commits, first through the link at `through` where it
    is set, and pushes. A merge of every link is refused while the nested link's merge alone is in
    progress."""
    merge = merge_with_a_conflict_in_a_nested_link(new_lore_repo, link)
    urc, conflicted = merge.urc, merge.conflicted
    with pytest.raises(UnresolvedConflictError):
        urc.commit("Merge feature")
    with pytest.raises(NotSupportedError):
        urc.branch_merge_resolve_mine(conflicted)
    urc.write_files({conflicted: "resolved\n"})
    urc.branch_merge_resolve()
    if link == NESTED_LINK:
        with pytest.raises(NotSupportedError):
            urc.branch_merge_start("feature", message="Merge feature")
    if through:
        urc.commit("Merge feature", link=through)
    urc.commit("Merge feature")
    urc.push()

    merged_beside = {} if link else {"vendor/a/feature.txt": "feature\n"}
    for repo in [urc, urc.clone()]:
        assert_files_hold(
            repo,
            {
                conflicted: "resolved\n",
                "vendor/a/main.txt": "main\n",
                **merged_beside,
                **merge.merged_outer,
            },
        )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "link, through",
    [
        (None, None),
        (NESTED_LINK, None),
        (NESTED_LINK, NESTED_LINK),
        (NESTED_LINK, "vendor/b"),
        ("vendor/b", NESTED_LINK),
    ],
    ids=["all", "nested", "nested-link", "nested-outer-link", "link-nested-link"],
)
def test_link_merge_all_abort_of_a_conflict_in_a_nested_link(new_lore_repo, link, through):
    """An abort of a merge holding a conflict inside a link nested in another link, once the
    conflict is resolved, restores the nested link and its pin, aborting the link at `through`
    first where it is set. The abort of either link ends a merge of the nested link alone."""
    merge = merge_with_a_conflict_in_a_nested_link(new_lore_repo, link)
    urc, conflicted = merge.urc, merge.conflicted
    urc.write_files({conflicted: "resolved\n"})
    urc.branch_merge_resolve(conflicted)
    if through:
        urc.branch_merge_abort(link=through)
        assert link_pin(urc, merge.nested_id) == merge.pins[merge.nested_id]
        assert_files_hold(urc, {conflicted: "main\n", **merge.merged_outer})
    if through and link == NESTED_LINK:
        with pytest.raises(NotInProgress):
            urc.branch_merge_abort()
    else:
        urc.branch_merge_abort()
    assert urc.branch_info().local_latest == merge.latest
    assert_nothing_staged(urc)
    assert {repo: link_pin(urc, repo) for repo in merge.pins} == merge.pins
    assert_files_hold(urc, {conflicted: "main\n"})


@pytest.mark.smoke
def test_link_merge_link_nested_two_links_deep(new_lore_repo):
    """A merge of a link nested two links deep merges its repository, which the links above it
    pin, and commits, pushes and verifies."""
    urc, deepest = build_link_chain(new_lore_repo, 3)
    diverge(
        urc,
        {f"{deepest}/a.txt": "feature\n"},
        {f"{deepest}/b.txt": "main\n", "l1/b.txt": "main\n"},
        branch="feature",
    )

    urc.branch_merge_start("feature", message="Merge feature", link=deepest)
    urc.push()

    for repo in [urc, urc.clone()]:
        assert_files_hold(
            repo,
            {
                f"{deepest}/a.txt": "feature\n",
                f"{deepest}/b.txt": "main\n",
                "l1/b.txt": "main\n",
            },
        )
    urc.repository_verify()


@pytest.mark.smoke
@pytest.mark.parametrize("finish", ["commit", "abort"])
def test_link_merge_link_nested_in_a_link_mounting_a_folder(new_lore_repo, finish):
    """A merge of a link nested in a link that mounts a folder of its repository, which holds the
    nested link below that folder, commits and pushes, or aborts back to its pin and files with
    nothing left staged."""
    repo_c = make_repo(new_lore_repo, {"c.txt": "base\n"})
    repo_b = make_repo(new_lore_repo, {"sub/b.txt": "b\n", "outside.txt": "outside\n"})
    add_a_link(repo_b, repo_c, link_path="sub/deps/c")
    urc = make_repo(new_lore_repo, {"main-file.txt": "main base\n"})
    add_a_link(urc, repo_b, "/sub", link_path="vendor/b")
    nested = "vendor/b/deps/c"
    diverge(
        urc,
        {f"{nested}/feature.txt": "feature\n"},
        {f"{nested}/main.txt": "main\n"},
        branch="feature",
    )
    pins = {repo.get_id(): link_pin(urc, repo.get_id()) for repo in [repo_b, repo_c]}

    urc.branch_merge_start(
        "feature", message="Merge feature", link=nested, no_commit=finish == "abort"
    )
    merged = {f"{nested}/feature.txt": "feature\n", f"{nested}/main.txt": "main\n"}
    assert_files_hold(urc, merged)
    if finish == "abort":
        urc.branch_merge_abort(link=nested)
        assert {repo: link_pin(urc, repo) for repo in pins} == pins
        assert mount_listing(urc, nested) == ["c.txt", "main.txt"]
        assert_nothing_staged(urc)
        return
    urc.push()
    for repo in [urc, urc.clone()]:
        assert_files_hold(repo, {**merged, "vendor/b/b.txt": "b\n"})
    urc.repository_verify()


@pytest.mark.smoke
@pytest.mark.parametrize(
    "outer, abort",
    [
        ("", "link"),
        ("", "all"),
        ("", "dry-run"),
        ("outer", "link"),
        ("outer", "all"),
        ("outer", "dry-run"),
        ("outer", "holder"),
    ],
    ids=[
        "top-level-link",
        "top-level-all",
        "top-level-dry-run",
        "nested-link",
        "nested-all",
        "nested-dry-run",
        "nested-holder",
    ],
)
def test_link_merge_abort_of_two_link_merges_in_one_repository(new_lore_repo, outer, abort):
    """Two merges of a link each, left uncommitted in the same repository, the main one or one a
    link mounts, abort back to each link's pin and files, link by link, at once or through the
    link holding them, leaving nothing staged. A dry run of either abort leaves both merges in
    place."""
    urc, prefix = repo_holding_links(new_lore_repo, outer)
    links = {
        f"{prefix}libs/{name}": make_repo(new_lore_repo, {"data.txt": "base\n"})
        for name in ["x", "y"]
    }
    for path, repo in links.items():
        urc.link_add(path, repo.get_id(), "/")
    urc.commit("Link two repositories")
    urc.push()
    diverge(
        urc,
        {f"{path}/feature.txt": "feature\n" for path in links},
        {f"{path}/main.txt": "main\n" for path in links},
        branch="feature",
    )
    pins = {repo.get_id(): link_pin(urc, repo.get_id()) for repo in links.values()}

    for path in links:
        urc.branch_merge_start("feature", message="Merge feature", link=path, no_commit=True)
    merged = {repo: link_pin(urc, repo) for repo in pins}
    if abort == "dry-run":
        urc.branch_merge_abort(link=next(iter(links)), dry_run=True)
        urc.branch_merge_abort(dry_run=True)
        assert {repo: link_pin(urc, repo) for repo in pins} == merged
        for path in links:
            assert mount_listing(urc, path) == ["data.txt", "feature.txt", "main.txt"]
        return
    if abort == "link":
        for path in links:
            urc.branch_merge_abort(link=path)
    elif abort == "holder":
        urc.branch_merge_abort(link=outer)
    else:
        urc.branch_merge_abort()

    assert {repo: link_pin(urc, repo) for repo in pins} == pins
    for path in links:
        assert mount_listing(urc, path) == ["data.txt", "main.txt"]
    assert_nothing_staged(urc)
    with pytest.raises(NotInProgress):
        urc.branch_merge_abort()


@pytest.mark.smoke
@pytest.mark.parametrize(
    "staged, abort",
    [
        ("main-file", "all"),
        ("main-file-and-conflict", "all"),
        ("main-file", "link"),
        ("during-a-conflict-after-a-merge-commit", "all"),
        ("during-a-conflict-of-every-link-after-a-merge-commit", "all"),
        ("in-the-holding-link", "link"),
        ("in-the-holding-link-during-the-merge", "link"),
        ("link-pin", "link"),
    ],
)
def test_link_merge_abort_keeps_what_else_is_staged(new_lore_repo, staged, abort):
    """An abort of a merge of a link alone, whole or of the link, keeps what was staged beside
    it, before the merge or during it: a change of the main repository's, with the merge in
    conflict or not and on a merge commit or not, a change of the repository holding the link, and
    a pin of the link itself, which leaves the link staged. The abort ends the merge."""
    outer = "outer" if staged.startswith("in-the-holding-link") else ""
    conflict = "conflict" in staged
    urc, prefix = repo_holding_links(new_lore_repo, outer)
    path = f"{prefix}libs/x"
    linked = make_repo(new_lore_repo, {"data.txt": "base\n"})
    add_a_link(urc, linked, link_path=path)
    urc.branch_create("side")
    urc.write_commit_push("Side", {"side.txt": "side\n"})
    urc.branch_switch("main")
    urc.branch_create("feature")
    urc.write_commit_push("Feature", {f"{path}/data.txt": "feature\n"})
    urc.branch_switch("main")
    first = link_pin(urc, linked.get_id())
    changed = "data.txt" if conflict else "main.txt"
    urc.write_commit_push("Main", {f"{path}/{changed}": "main\n"})
    if "merge-commit" in staged:
        urc.branch_merge_start("side", message="Merge side")
    pin = link_pin(urc, linked.get_id())
    beside = f"{prefix}main-file.txt"
    during = "during" in staged
    if staged == "link-pin":
        urc.link_update(path, pin=first)
        pin = first
    elif not during:
        urc.write_files({beside: "staged\n"})
        urc.stage(beside)

    urc.branch_merge_start(
        "feature",
        message="Merge feature",
        link=None if "every-link" in staged else path,
        no_commit=True,
        check=not conflict,
    )
    if during:
        urc.write_files({beside: "staged\n"})
        urc.stage(beside)
    if abort == "all":
        urc.branch_merge_abort()
    else:
        urc.branch_merge_abort(link=path)

    assert link_pin(urc, linked.get_id()) == pin
    with pytest.raises(NotInProgress):
        urc.branch_merge_abort()
    listed = {entry["path"] for entry in parse_status_json(urc.status(json=True))}
    if staged == "link-pin":
        assert listed == {path}
        return
    assert beside in listed
    assert path not in listed
    data = "main\n" if conflict else "base\n"
    assert_files_hold(urc, {beside: "staged\n", f"{path}/data.txt": data})


@pytest.mark.smoke
def test_link_merge_on_a_merge_revision_commits_one_parent(new_lore_repo):
    """A merge of a link alone on a merge revision commits a revision whose one parent is that
    merge revision."""
    path = "libs/x"
    urc, _ = make_parent_with_link(
        new_lore_repo, path, {"data.txt": "base\n"}, {"main-file.txt": "main base\n"}
    )
    for branch in ["side", "feature"]:
        urc.branch_create(branch)
        urc.write_commit_push(branch, {f"{path}/{branch}.txt": f"{branch}\n"})
        urc.branch_switch("main")
    urc.write_commit_push("Main", {"main-file.txt": "main\n"})
    urc.branch_merge_start("side", message="Merge side")
    merged = urc.branch_info().local_latest
    assert urc.revision_info(merged).merge

    urc.branch_merge_start("feature", message="Merge feature", link=path)

    committed = urc.revision_info()
    assert committed.signature != merged
    assert committed.parent == merged
    assert not committed.merge


@pytest.mark.smoke
def test_link_merge_abort_of_a_nested_link_keeps_the_merge_of_the_link_holding_it(
    new_lore_repo,
):
    """An abort of the merge of a link nested in a link merged in its own right, whose merge
    changes nothing beside the nested link, keeps the merge of the link holding it."""
    urc, _, repo_c, _, nested = build_nested_link_repos_at(new_lore_repo, "vendor/b", "deps/c")
    diverge(
        urc,
        {f"{nested}/feature.txt": "feature\n"},
        {f"{nested}/main.txt": "main\n"},
        branch="feature",
    )
    pin = link_pin(urc, repo_c.get_id())

    urc.branch_merge_start("feature", message="Merge feature", link="vendor/b", no_commit=True)
    urc.branch_merge_abort(link=nested)

    assert link_pin(urc, repo_c.get_id()) == pin
    assert mount_listing(urc, nested) == ["c-data", "main.txt"]
    urc.branch_merge_abort()
    assert_nothing_staged(urc)


@pytest.mark.smoke
@pytest.mark.parametrize(
    "outer, abort",
    [("", "libs/x"), ("outer", "outer/libs/x"), ("outer", "outer")],
    ids=["top-level", "nested", "nested-holder"],
)
def test_link_merge_commit_link_ends_the_merge_it_commits(new_lore_repo, outer, abort):
    """`commit --link` of a link whose merge alone is in progress, the main repository's own or
    nested in a link, commits the merge and ends it. `branch merge abort`, with `--link` of the
    link or of the link holding it, or with `--ignore-links`, finds no merge, so the pins the
    commit made stay for the next commit to take."""
    urc, prefix = repo_holding_links(new_lore_repo, outer)
    path = f"{prefix}libs/x"
    add_a_link(urc, make_repo(new_lore_repo, {"data.txt": "base\n"}), link_path=path)
    diverge(
        urc,
        {f"{path}/feature.txt": "feature\n"},
        {f"{path}/main.txt": "main\n"},
        branch="feature",
    )
    links = [path, outer] if outer else [path]
    before = {link: link_pin_at(urc, link) for link in links}

    urc.branch_merge_start("feature", message="Merge feature", link=path, no_commit=True)
    urc.commit("Merge feature", link=path)
    pins = {link: link_pin_at(urc, link) for link in links}
    assert all(pins[link] != before[link] for link in links)

    with pytest.raises(NotInProgress):
        urc.branch_merge_abort(link=abort)
    with pytest.raises(NotInProgress):
        urc.branch_merge_abort()
    with pytest.raises(NotInProgress):
        urc.branch_merge_abort(ignore_links=True)
    assert {link: link_pin_at(urc, link) for link in links} == pins
    urc.commit("Take the merged link")
    urc.push()
    merged = {f"{path}/feature.txt": "feature\n", f"{path}/main.txt": "main\n"}
    for repo in [urc, urc.clone()]:
        assert_files_hold(repo, merged)


@pytest.mark.smoke
@pytest.mark.parametrize("abort", ["link", "all", "dry-run"])
def test_link_merge_commit_link_of_one_of_two_link_merges(new_lore_repo, abort):
    """`commit --link` of one of two links whose merges alone are in progress leaves the other's
    merge in progress. An abort of the other link's merge, or of the merge, rolls that link back
    and keeps the committed pin. A dry run of the commit leaves the link's merge to abort."""
    links = ["libs/x", "libs/y"]
    urc, _ = make_parent_with_links(
        new_lore_repo,
        {path: {"data.txt": "base\n"} for path in links},
        {"main-file.txt": "main base\n"},
    )
    diverge(
        urc,
        {f"{path}/feature.txt": "feature\n" for path in links},
        {f"{path}/main.txt": "main\n" for path in links},
        branch="feature",
    )
    before = {path: link_pin_at(urc, path) for path in links}
    for path in links:
        urc.branch_merge_start("feature", message="Merge feature", link=path, no_commit=True)
    merged = {path: link_pin_at(urc, path) for path in links}

    if abort == "dry-run":
        urc.commit("Merge feature", link="libs/x", dry_run=True)
        urc.branch_merge_abort(link="libs/x")
        assert link_pin_at(urc, "libs/x") == before["libs/x"]
        return
    urc.commit("Merge feature", link="libs/x")
    committed = link_pin_at(urc, "libs/x")
    assert committed not in [before["libs/x"], merged["libs/x"]]
    urc.branch_merge_abort(link="libs/y" if abort == "link" else None)

    assert {path: link_pin_at(urc, path) for path in links} == {
        "libs/x": committed,
        "libs/y": before["libs/y"],
    }
    with pytest.raises(NotInProgress):
        urc.branch_merge_abort()


@pytest.mark.smoke
@pytest.mark.parametrize("finish", ["commit", "ignore-links", "link", "all"])
def test_link_merge_all_commit_link_during_the_main_repositorys_merge(new_lore_repo, finish):
    """`commit --link` of a link a merge of every link merged, while the main repository's merge
    holds a conflict, leaves that merge in progress. Its commit, with both parents, its abort but
    for the links and the abort of the link keep the pin the link's commit made. Its whole abort
    puts the pin of the current revision back."""
    path = "libs/x"
    urc, _ = make_parent_with_link(
        new_lore_repo, path, {"data.txt": "base\n"}, {"main-file.txt": "main base\n"}
    )
    urc.branch_create("feature")
    feature = push_revision(
        urc,
        "Feature",
        {f"{path}/feature.txt": "feature\n", "main-file.txt": "feature\n"},
    )
    urc.branch_switch("main")
    latest = push_revision(
        urc, "Main", {f"{path}/main.txt": "main\n", "main-file.txt": "main\n"}
    )
    before = link_pin_at(urc, path)

    urc.branch_merge_start("feature", message="Merge feature", check=False)
    assert urc.unresolved_paths() == {"main-file.txt"}
    urc.commit("Merge the link", link=path)
    committed = link_pin_at(urc, path)

    if finish == "link":
        urc.branch_merge_abort(link=path)
        assert link_pin_at(urc, path) == committed
        assert urc.unresolved_paths() == {"main-file.txt"}
        return
    if finish != "commit":
        urc.branch_merge_abort(ignore_links=finish == "ignore-links")
        assert link_pin_at(urc, path) == (committed if finish == "ignore-links" else before)
        assert_files_hold(urc, {"main-file.txt": "main\n"})
        return
    urc.write_files({"main-file.txt": "resolved\n"})
    urc.branch_merge_resolve()
    urc.commit("Merge feature")
    assert urc.revision_info().merge.split() == [latest, feature]
    assert link_pin_at(urc, path) == committed


@pytest.mark.smoke
def test_link_commit_link_of_a_link_nested_in_a_fixed_link_commits_on_its_branch(new_lore_repo):
    """`commit --link` of a link following the branch of a fixed link it is nested in commits on
    that link's branch, not on the main repository's."""
    repo_c = make_repo(new_lore_repo, {"c.txt": "c\n"})
    repo_b = make_repo(new_lore_repo, {"b.txt": "b\n"})
    urc = make_repo(new_lore_repo, {"a.txt": "a\n"})
    urc.link_add("outer", repo_b.get_id(), "/", disable_branching=True)
    urc.commit("Link B on its main branch")
    urc.link_add("outer/c", repo_c.get_id(), "/")
    urc.commit("Link C inside B")
    urc.push()
    urc.branch_create("feature")

    urc.write_files({"outer/c/new.txt": "new\n"})
    urc.stage("outer/c/new.txt")
    urc.commit("Change C", link="outer/c")
    urc.commit("Take the link's commit")
    urc.push()

    repo_c.sync()
    assert repo_c.branch_info().local_latest == link_pin_at(urc, "outer/c")
    assert_files_hold(repo_c, {"new.txt": "new\n"})


@pytest.mark.smoke
def test_link_merge_commit_link_refuses_a_conflict_in_the_link_holding_it(new_lore_repo):
    """`commit --link` of a link nested in a link whose merge holds a pin both branches moved, of
    another link nested beside it, is refused before it commits anything, naming that link."""
    urc, _ = make_parent_with_link(new_lore_repo, "outer", {"b.txt": "b\n"})
    path = "outer/libs/x"
    fixed = make_repo(new_lore_repo, {"f.txt": "one\n"})
    urc.link_add(path, make_repo(new_lore_repo, {"data.txt": "base\n"}).get_id(), "/")
    urc.link_add("outer/libs/fixed", fixed.get_id(), "/", disable_branching=True)
    urc.commit("Link two repositories inside the link")
    urc.push()
    pins = {}
    for content in ("two", "three"):
        pins[content] = push_revision(fixed, content, {"f.txt": f"{content}\n"})
    for branch, pin in [("feature", "three"), ("main", "two")]:
        if branch == "feature":
            urc.branch_create(branch)
        else:
            urc.branch_switch(branch)
        urc.link_update("outer/libs/fixed", pin=pins[pin])
        urc.write_commit_push(branch, {f"{path}/{branch}.txt": f"{branch}\n"})

    urc.branch_merge_start("feature", message="Merge feature", link="outer", check=False)
    assert "Link conflict: outer/libs/fixed" in urc.branch_merge_conflicts_list()
    with pytest.raises(UnresolvedConflictError) as refused:
        urc.commit("Merge feature", link=path)
    assert "outer/libs/fixed" in str(refused.value)


@pytest.mark.smoke
def test_link_merge_abort_of_a_link_two_links_deep_keeps_work_in_the_first(
    new_lore_repo,
):
    """An abort of the merge of a link nested two links deep, whose outermost linked repository
    holds work staged beside the merge, restores the links below that repository to their pins
    and leaves them unstaged, keeping the work."""
    urc, deepest = build_link_chain(new_lore_repo, 3)
    diverge(
        urc,
        {f"{deepest}/feature.txt": "feature\n"},
        {f"{deepest}/main.txt": "main\n"},
        branch="feature",
    )
    pins = {path: link_pin_at(urc, path) for path in ["l1/l2", deepest]}
    urc.write_files({"l1/a.txt": "staged\n"})
    urc.stage("l1/a.txt")

    urc.branch_merge_start(
        "feature", message="Merge feature", link=deepest, no_commit=True
    )
    urc.branch_merge_abort(link=deepest)

    assert {path: link_pin_at(urc, path) for path in pins} == pins
    assert mount_listing(urc, deepest) == ["a.txt", "b.txt", "main.txt"]
    listed = {entry["path"] for entry in parse_status_json(urc.status(json=True))}
    assert "l1/a.txt" in listed
    assert not listed & set(pins)
    with pytest.raises(NotInProgress):
        urc.branch_merge_abort()


@pytest.mark.smoke
@pytest.mark.parametrize("finish", ["resume", "abort"])
def test_link_merge_all_failing_partway_on_a_merge_revision(new_lore_repo, finish):
    """A merge of every link on a merge revision, which fails at a link once it merged one before
    it, resumes to a merge whose parents are that merge revision and the merged branch, or aborts
    back to it with nothing staged."""
    urc, _ = make_parent_with_links(
        new_lore_repo,
        {f"libs/{name}": {"data.txt": "base\n"} for name in ["first", "second"]},
        {"main-file.txt": "main base\n"},
    )
    nested = make_repo(new_lore_repo, {"sub/nested.txt": "nested\n"})
    for branch in ["side", "feature-branch"]:
        urc.branch_create(branch)
        urc.write_commit_push(branch, {f"libs/first/{branch}.txt": f"{branch}\n"})
        urc.branch_switch("main")
    urc.write_commit_push("Main", {"libs/first/main.txt": "main\n"})
    add_a_link(urc, nested, link_path="libs/second/whole")
    urc.branch_merge_start("side", message="Merge side")
    merged = urc.branch_info().local_latest
    assert urc.revision_info(merged).merge
    feature = mount_part_inside_the_second_link_on_feature(urc, nested)

    start_the_merge_failing_at_the_second_link(urc)

    if finish == "abort":
        urc.branch_merge_abort()
        assert urc.branch_info().local_latest == merged
        assert_nothing_staged(urc)
        assert mount_listing(urc, "libs/first") == ["data.txt", "main.txt", "side.txt"]
        with pytest.raises(NotInProgress):
            urc.branch_merge_abort()
        return
    unmount_the_part_inside_the_second_link(feature)
    urc.branch_merge_start("feature-branch", message="Merge feature-branch")
    parents = urc.revision_info().merge.split()
    assert parents == [merged, feature.branch_info().local_latest]
    urc.push()
    assert_files_hold(
        urc.clone(),
        {
            "libs/first/feature-branch.txt": "feature-branch\n",
            "libs/first/main.txt": "main\n",
            "libs/first/side.txt": "side\n",
        },
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "how", ["removed-and-added-elsewhere", "link-in-case", "directory-in-case", "removed"]
)
def test_link_merge_all_of_a_branch_removing_or_moving_a_nested_link(new_lore_repo, how):
    """A link nested in a link, which the merged branch removes and adds elsewhere, renames in
    case, or carries along with a directory it renames in case, is merged where it ends up, as a
    link of the main repository is. One it removes while this branch changed it is removed, as
    a removal inside a linked repository still stands."""
    if how == "removed":
        urc, _ = merge_a_branch_removing_a_link(
            new_lore_repo, added=False, pinned=False, outer="outer"
        )
        urc.push()
        for repo in [urc, urc.clone()]:
            assert set(registered_links(repo)) == {"outer"}
            assert mount_listing(repo, "outer/libs") == []
        return
    if how in LINK_MOVES:
        moved, destination, exposed = LINK_MOVES[how]
        urc, link_repo = merge_a_branch_moving_a_link(
            new_lore_repo, pinned=False, moved=moved, outer="outer"
        )
    else:
        urc, link_repo = merge_a_branch_removing_a_link(
            new_lore_repo, added=True, pinned=False, outer="outer"
        )
        destination = "libs/new"
        exposed = ["feature.txt", "linked.txt", "main.txt", "shared.txt"]
    urc.push()

    assert registered_links(urc)[f"outer/{destination}"] == link_repo.get_id()
    for repo in [urc, urc.clone()]:
        assert mount_listing(repo, f"outer/{destination}") == exposed


@pytest.mark.smoke
@pytest.mark.parametrize(
    "side, link, file_conflict",
    [
        ("mine", None, False),
        ("theirs", None, False),
        ("mine", "outer", False),
        (None, None, True),
    ],
    ids=["mine", "theirs", "link", "with-a-file-conflict"],
)
def test_link_merge_all_pin_conflict_in_a_nested_link(
    new_lore_repo, side, link, file_conflict
):
    """A pin both branches moved, of a fixed link nested in a link, is listed as a link conflict
    and refuses a commit, of every link or of the outer one, while the main repository's merge
    lands. Resolved to either side, or with a conflict in the outer link in one plain resolve,
    the merge commits and pushes that side's pin and the resolution."""
    urc, _ = make_parent_with_link(new_lore_repo, "outer", {"b.txt": "b\n"})
    fixed = make_repo(new_lore_repo, {"f.txt": "one\n"})
    nested = "outer/linked/fixed"
    add_a_link(urc, fixed, link_path=nested, disable_branching=True)
    pins = {}
    for content in ("two", "three"):
        pins[content] = push_revision(fixed, content, {"f.txt": f"{content}\n"})
    urc.branch_create("feature")
    urc.link_update(nested, pin=pins["three"])
    urc.write_commit_push(
        "Pin the nested link to three",
        {"main-feature.txt": "feature\n", "outer/b.txt": "feature\n"},
    )
    urc.branch_switch("main")
    urc.link_update(nested, pin=pins["two"])
    urc.write_commit_push(
        "Pin the nested link to two", {"outer/b.txt": "main\n"} if file_conflict else {}
    )

    output = urc.branch_merge_start("feature", message="Merge feature", link=link)
    assert f"Link conflict: {nested}" in output
    assert f"Link conflict: {nested}" in urc.branch_merge_conflicts_list()
    with pytest.raises(UnresolvedConflictError):
        urc.commit("Merge feature", link=link)
    with pytest.raises(UnresolvedConflictError):
        urc.commit("Merge feature", link=nested)

    if file_conflict:
        urc.write_files({"outer/b.txt": "resolved\n"})
        urc.branch_merge_resolve()
    else:
        getattr(urc, f"branch_merge_resolve_{side}")(nested)
    urc.commit("Merge feature")
    urc.push()

    expected = {
        nested + "/f.txt": "three\n" if side == "theirs" else "two\n",
        "outer/b.txt": "resolved\n" if file_conflict else "feature\n",
    }
    if not link and not file_conflict:
        expected["main-feature.txt"] = "feature\n"
    for repo in [urc, urc.clone()]:
        assert_files_hold(repo, expected)


@pytest.mark.smoke
@pytest.mark.parametrize("shape", LINKS_TO_ONE_REPOSITORY)
def test_link_merge_all_merges_a_repository_two_links_reach_once(new_lore_repo, shape):
    """A repository two links reach at one pin is merged once, asked for the merged branch once:
    its main takes one merge revision, which both links pin and both mounts hold, in a clone too,
    and a second merge leaves it as it is."""
    urc, d, holders = links_to_one_repository(new_lore_repo, shape)
    first, second = LINKS_TO_ONE_REPOSITORY[shape]
    diverge_one_repository_two_links_reach(urc, shape)
    d_main = d.branch_info("main").remote_latest

    output = urc.branch_merge_start("feature", message="Merge feature", level="debug")
    urc.push()

    assert queries_of_branch(output, urc.branch_info("feature").id) == {
        repo.get_id(): 1 for repo in (urc, d, *holders)
    }
    d.branch_switch("main")
    merged = d.revision_info()
    assert merged.merge.split()[0] == d_main
    assert [link_pin_at(urc, first), link_pin_at(urc, second)] == [merged.signature] * 2
    urc.repository_verify()
    merged_files = {"d.txt": "feature\n", "feature.txt": "feature\n", "main.txt": "main\n"}
    holds = {
        first: merged_files,
        second: {"d.txt": "base\n"} if shape == "subtrees" else merged_files,
    }
    for repo in [urc, urc.clone()]:
        for mount, files in holds.items():
            assert_link_holds(repo, mount, files)
    urc.branch_merge_start("feature", message="Merge feature again")
    assert d.branch_info("main").remote_latest == merged.signature
    assert [link_pin_at(urc, first), link_pin_at(urc, second)] == [merged.signature] * 2


@pytest.mark.smoke
def test_link_merge_abort_of_a_repository_two_links_reach(new_lore_repo):
    """An abort of a merge that pins two links at one merge of their repository restores both
    links' pins and mounts."""
    shape = "subtrees"
    urc, _, _ = links_to_one_repository(new_lore_repo, shape)
    mounts = LINKS_TO_ONE_REPOSITORY[shape]
    diverge_one_repository_two_links_reach(urc, shape, a_conflict=True)
    pins = [link_pin_at(urc, mount) for mount in mounts]

    urc.branch_merge_start("feature", message="Merge feature")
    assert urc.unresolved_paths() == {"a.txt"}
    staged = {link_pin_at(urc, mount) for mount in mounts}
    assert len(staged) == 1 and staged.isdisjoint(pins)
    urc.branch_merge_abort()

    assert [link_pin_at(urc, mount) for mount in mounts] == pins
    assert_nothing_staged(urc)
    assert_link_holds(urc, mounts[0], {"d.txt": "base\n", "main.txt": "main\n"})
    assert_link_holds(urc, mounts[1], {"d.txt": "base\n"})


@pytest.mark.smoke
@pytest.mark.parametrize(
    "shape, refused",
    [
        ("nested", "pins"),
        ("nested", "conflict"),
    ],
)
def test_link_merge_all_refuses_a_repository_two_links_reach_unless_it_merges_alike(
    new_lore_repo, shape, refused
):
    """A merge of a repository links in two repositories reach at different pins, or whose merge
    conflicts, is refused before anything is written: nothing is staged and no branch moves."""
    urc, d, holders = links_to_one_repository(new_lore_repo, shape)
    first, _ = LINKS_TO_ONE_REPOSITORY[shape]
    urc.branch_create("feature")
    change_through_both_links(urc, shape, {"d.txt": "feature\n"})
    urc.branch_switch("main")
    if refused == "pins":
        urc.write_commit_push("Change d through one link", {f"{first}/main.txt": "main\n"})
    else:
        change_through_both_links(urc, shape, {"d.txt": "main\n"})
    repos = [urc, d, *holders]
    latests = [repo.branch_info(b).remote_latest for repo in repos for b in ("main", "feature")]

    error = ImproperArgumentsError if refused == "pins" else NotSupportedError
    with pytest.raises(error):
        urc.branch_merge_start("feature", message="Merge feature")

    assert_nothing_staged(urc)
    assert [
        repo.branch_info(b).remote_latest for repo in repos for b in ("main", "feature")
    ] == latests


@pytest.mark.smoke
def test_link_merge_all_of_a_repository_moving_from_one_mount_to_another(new_lore_repo):
    """A merged branch replacing one of two mounts of a repository both branches changed with a
    third mounts the merge at the two mounts left, which its repository's main takes once."""
    urc, d, _ = links_to_one_repository(new_lore_repo, "subtrees")
    urc.branch_create("feature")
    urc.write_commit_push("Change d on feature", {"libs/b/d.txt": "feature\n"})
    remove_link(urc, "libs/a")
    add_a_link(urc, d, "c", "libs/c")
    urc.branch_switch("main")
    urc.write_commit_push("Change d on main", {"libs/b/main.txt": "main\n"})

    urc.branch_merge_start("feature", message="Merge feature")
    urc.push()

    d.branch_switch("main")
    assert {link_pin_at(urc, mount) for mount in ("libs/b", "libs/c")} == {
        d.revision_info().signature
    }
    assert not os.path.exists(os.path.join(urc.path, "libs/a"))
    assert_link_holds(urc.clone(), "libs/b", {"d.txt": "feature\n", "main.txt": "main\n"})


@pytest.mark.smoke
def test_link_merge_all_refuses_a_link_the_merged_branch_adds_on_another_branch(new_lore_repo):
    """A link the merged branch adds to a repository two mounts pin on another branch is refused
    before anything is written."""
    urc, d, _ = links_to_one_repository(new_lore_repo, "subtrees")
    urc.branch_create("feature")
    urc.write_commit_push("Change d on feature", {"libs/a/d.txt": "feature\n"})
    add_a_link(urc, d, "c", "libs/c", message="Link d a third time")
    d.branch_switch("feature")
    urc.branch_switch("main")
    update_link(urc, "libs/a", pin=d.revision_info().signature)
    latests = [d.branch_info(b).remote_latest for b in ("main", "feature")]

    with pytest.raises(ImproperArgumentsError):
        urc.branch_merge_start("feature", message="Merge feature")

    assert_nothing_staged(urc)
    assert [d.branch_info(b).remote_latest for b in ("main", "feature")] == latests


@pytest.mark.smoke
def test_link_merge_all_lands_a_link_added_beside_a_pin_the_target_chose(new_lore_repo):
    """Main rolls back the links to a repository with `link update --pin`, and the merged branch,
    which left them, adds another link to it. The added link lands at main's rolled-back pin, with
    no merge of the repository, and the merge commits and pushes all three mounts there."""
    urc, d, _ = links_to_one_repository(new_lore_repo, "subtrees")
    rolled_back = link_pin(urc, d.get_id())
    newer = push_revision(d, "Newer d", {"a/d.txt": "newer\n"})
    update_link(urc, "libs/a", pin=newer)
    urc.branch_create("feature")
    add_a_link(urc, d, "c", "libs/c", message="Link d a third time")
    urc.branch_switch("main")
    update_link(urc, "libs/a", pin=rolled_back)
    latest = d.branch_info("main").remote_latest

    urc.branch_merge_start("feature", message="Merge feature")
    urc.push()

    assert d.branch_info("main").remote_latest == latest
    for repo in [urc, urc.clone()]:
        assert [link_pin_at(repo, mount) for mount in ("libs/a", "libs/b", "libs/c")] == [
            rolled_back
        ] * 3
        assert_files_hold(
            repo, {"libs/a/d.txt": "base\n", "libs/b/d.txt": "base\n", "libs/c/d.txt": "base\n"}
        )


@pytest.mark.smoke
@pytest.mark.parametrize("main", ["leaves", "moves"])
def test_link_merge_all_refuses_a_link_added_to_a_repository_whose_pin_a_branch_chose(
    new_lore_repo, main
):
    """The merged branch rolls back the links to a repository with `link update --pin` and adds
    another link to it. The added link can't land beside the other links' rows, which name their
    branch, so the merge is refused before anything is written."""
    urc, d, _ = links_to_one_repository(new_lore_repo, "subtrees")
    rolled_back = link_pin(urc, d.get_id())
    newer = push_revision(d, "Newer d", {"a/d.txt": "newer\n"})
    update_link(urc, "libs/a", pin=newer)
    urc.branch_create("feature")
    update_link(urc, "libs/a", pin=rolled_back)
    add_a_link(urc, d, "c", "libs/c", message="Link d a third time")
    urc.branch_switch("main")
    if main == "moves":
        urc.write_commit_push("Change d on main", {"libs/a/main.txt": "main\n"})
    pin = link_pin(urc, d.get_id())
    latest = d.branch_info("main").remote_latest

    with pytest.raises(LinkPinsDivergeError):
        urc.branch_merge_start("feature", message="Merge feature")

    assert_nothing_staged(urc)
    assert link_pin(urc, d.get_id()) == pin
    assert d.branch_info("main").remote_latest == latest


@pytest.mark.smoke
def test_link_merge_all_refuses_a_pin_chosen_under_one_holder_and_worked_under_another(
    new_lore_repo,
):
    """Two holders link one repository. The merged branch rolls the pin back under one and works
    through the other, so one link would take a merge of the repository and the other its row's
    pin. The merge is refused before anything is written."""
    urc, d, _ = links_to_one_repository(new_lore_repo, "nested")
    first, second = LINKS_TO_ONE_REPOSITORY["nested"]
    rolled_back = link_pin_at(urc, first)
    change_through_both_links(urc, "nested", {"d.txt": "newer\n"})
    urc.branch_create("feature")
    update_link(urc, first, pin=rolled_back)
    urc.write_commit_push(
        "Change d through the second link", {f"{second}/feature.txt": "feature\n"}
    )
    urc.branch_switch("main")
    change_through_both_links(urc, "nested", {"main.txt": "main\n"})
    latest = d.branch_info("main").remote_latest

    with pytest.raises(ImproperArgumentsError):
        urc.branch_merge_start("feature", message="Merge feature")

    assert_nothing_staged(urc)
    assert d.branch_info("main").remote_latest == latest


@pytest.mark.smoke
def test_link_merge_all_of_a_repository_two_links_reach_takes_one_message_for_both(new_lore_repo):
    """The links pinning one merge of a repository take the same per-link message: a message at
    one of them alone is refused before the merge commits, and one given at both is the message
    of the repository's merge revision."""
    shape = "nested"
    urc, d, _ = links_to_one_repository(new_lore_repo, shape)
    first, second = LINKS_TO_ONE_REPOSITORY[shape]
    diverge_one_repository_two_links_reach(urc, shape)
    d_main = d.branch_info("main").remote_latest

    with pytest.raises(ImproperArgumentsError):
        urc.branch_merge_start(
            "feature", message="Merge feature", link_messages={first: "Merge d"}
        )
    assert d.branch_info("main").remote_latest == d_main

    urc.commit("Merge feature", link_messages={first: "Merge d", second: "Merge d"})
    urc.push()
    d.branch_switch("main")
    assert d.revision_info().message == "Merge d"


@pytest.mark.smoke
def test_link_commit_of_one_link_to_a_repository_two_links_reach_commits_both(new_lore_repo):
    """A commit of one link alone, of two links that pin one merge of their repository, commits
    the merge once, which both links pin."""
    shape = "subtrees"
    urc, d, _ = links_to_one_repository(new_lore_repo, shape)
    first, second = LINKS_TO_ONE_REPOSITORY[shape]
    diverge_one_repository_two_links_reach(urc, shape)
    d_main = d.branch_info("main").remote_latest
    urc.branch_merge_start("feature", message="Merge feature", no_commit=True)

    urc.commit("Merge d alone", link=first)
    urc.commit("Merge feature")
    urc.push()

    d.branch_switch("main")
    merged = d.revision_info()
    assert merged.merge.split()[0] == d_main
    assert [link_pin_at(urc, first), link_pin_at(urc, second)] == [merged.signature] * 2
@pytest.mark.smoke
@pytest.mark.parametrize(
    "conflicted, resolution",
    [
        (["libs/a"], "mine"),
        (["libs/a"], "theirs"),
        (["libs/a"], "in-place"),
        (["libs/a", "libs/b"], "theirs"),
    ],
    ids=["mine", "theirs", "in-place", "both-mounts"],
)
def test_link_merge_all_conflict_in_a_repository_two_mounts_reach(
    new_lore_repo, conflicted, resolution
):
    """A repository two mounts in one repository reach, whose merge conflicts, is merged once:
    each conflict is marked at the mount that holds it, every resolve keeps both mounts at one
    pin, and the commit gives one merge revision of the repository, which both mounts pin, in a
    clone too. A second merge leaves it as it is."""
    shape = "subtrees"
    urc, d, _ = links_to_one_repository(new_lore_repo, shape)
    first, second = LINKS_TO_ONE_REPOSITORY[shape]
    paths = diverge_both_mounts(urc, conflicted)
    d_main = d.branch_info("main").remote_latest

    urc.branch_merge_start("feature", message="Merge feature")
    assert urc.unresolved_paths() == set(paths)
    for path in paths:
        assert_conflict_marked(urc, path)
    assert_pinned_alike(urc)

    if resolution == "in-place":
        urc.write_files(dict.fromkeys(paths, "resolved\n"))
        urc.branch_merge_resolve(".")
    else:
        getattr(urc, f"branch_merge_resolve_{resolution}")(paths)
    assert urc.unresolved_paths() == set()
    assert_pinned_alike(urc)
    urc.commit("Merge feature")
    urc.push()

    d.branch_switch("main")
    merged = d.revision_info()
    assert merged.merge.split()[0] == d_main
    assert assert_pinned_alike(urc) == merged.signature
    resolved = {"mine": "main\n", "theirs": "feature\n", "in-place": "resolved\n"}[
        resolution
    ]
    holds = {
        first: {"d.txt": resolved, "feature.txt": "feature\n"},
        second: {"d.txt": resolved if second in conflicted else "base\n"},
    }
    for repo in [urc, urc.clone()]:
        for mount, files in holds.items():
            assert_link_holds(repo, mount, files)
    urc.branch_merge_start("feature", message="Merge feature again")
    assert d.branch_info("main").remote_latest == merged.signature
    assert assert_pinned_alike(urc) == merged.signature


@pytest.mark.smoke
@pytest.mark.parametrize(
    "abort_link", [None, "libs/a", "libs/b"], ids=["all", "conflicted-link", "other-link"]
)
def test_link_merge_abort_and_resume_of_a_conflict_in_a_repository_two_mounts_reach(
    new_lore_repo, abort_link
):
    """An abort of a merge whose repository, reached by two mounts, conflicts restores both
    mounts' pins and contents, aborting all or through either mount. A merge started again and
    resolved keeps both mounts at one pin."""
    shape = "subtrees"
    urc, _, _ = links_to_one_repository(new_lore_repo, shape)
    first, second = LINKS_TO_ONE_REPOSITORY[shape]
    paths = diverge_both_mounts(urc, [first])
    pins = [link_pin_at(urc, mount) for mount in (first, second)]

    urc.branch_merge_start("feature", message="Merge feature")
    urc.branch_merge_abort(link=abort_link)

    assert [link_pin_at(urc, mount) for mount in (first, second)] == pins
    assert_link_holds(urc, first, {"d.txt": "main\n"})
    assert_link_holds(urc, second, {"d.txt": "base\n"})

    urc.branch_merge_start("feature", message="Merge feature")
    urc.branch_merge_resolve_theirs(paths)
    assert assert_pinned_alike(urc) not in pins
    urc.commit("Merge feature")
    assert_link_holds(urc, first, {"d.txt": "feature\n", "feature.txt": "feature\n"})


@pytest.mark.smoke
def test_link_merge_link_of_a_repository_two_mounts_reach(new_lore_repo):
    """A merge through one of two mounts of a repository merges it once for both, which pin the
    merge, and a merge of every link afterwards leaves it as it is."""
    shape = "subtrees"
    urc, d, _ = links_to_one_repository(new_lore_repo, shape)
    first, second = LINKS_TO_ONE_REPOSITORY[shape]
    paths = diverge_both_mounts(urc, [first])

    urc.branch_merge_start("feature", message="Merge feature", link=first)
    assert urc.unresolved_paths() == set(paths)
    assert_pinned_alike(urc)
    urc.branch_merge_resolve_theirs(paths)
    urc.commit("Merge d", link=second)
    urc.commit("Pin the merge of d")
    urc.push()

    d.branch_switch("main")
    merged = d.revision_info()
    assert assert_pinned_alike(urc) == merged.signature
    urc.branch_merge_start("feature", message="Merge feature")
    assert d.branch_info("main").remote_latest == merged.signature
    assert assert_pinned_alike(urc) == merged.signature


@pytest.mark.smoke
def test_link_merge_all_commit_link_of_one_of_two_mounts_of_a_conflicting_repository(
    new_lore_repo,
):
    """A commit through one mount of a repository two mounts reach, whose merge conflicted, while
    the merge of every link goes on, commits the merge once, which both mounts pin, and the
    merge's commit keeps."""
    urc, d, _ = links_to_one_repository(new_lore_repo, "subtrees")
    first, second = LINKS_TO_ONE_REPOSITORY["subtrees"]
    paths = diverge_both_mounts(urc, [first])

    urc.branch_merge_start("feature", message="Merge feature")
    urc.branch_merge_resolve_theirs(paths)
    urc.commit("Merge d", link=second)
    committed = assert_pinned_alike(urc)
    urc.commit("Merge feature")
    urc.push()

    d.branch_switch("main")
    assert assert_pinned_alike(urc) == committed == d.revision_info().signature
    assert_link_holds(urc.clone(), first, {"d.txt": "feature\n", "feature.txt": "feature\n"})


@pytest.mark.smoke
@pytest.mark.parametrize("second_on_main", [False, True], ids=["both-branches", "added-on-main"])
def test_link_merge_all_pin_conflict_of_a_repository_two_mounts_reach(
    new_lore_repo, second_on_main
):
    """Both branches moving the pin of a fixed repository two mounts reach list a link conflict at
    each mount, the one main adds too, which one resolve through either mount settles for both,
    and the commit pins both at the side it took."""
    urc, pins = diverge_pins_of_both_mounts(new_lore_repo, second_on_main)
    first, second = LINKS_TO_ONE_REPOSITORY["subtrees"]

    urc.branch_merge_start("feature", message="Merge feature")
    assert sorted(link_row_conflicts(urc)) == [first, second]
    urc.branch_merge_resolve_theirs(second)
    assert assert_pinned_alike(urc) == pins["three"]
    urc.commit("Merge feature")
    urc.push()

    assert assert_pinned_alike(urc.clone()) == pins["three"]
    assert_link_holds(urc, first, {"d.txt": "three\n"})


@pytest.mark.smoke
@pytest.mark.parametrize("through", LINKS_TO_ONE_REPOSITORY["subtrees"])
def test_link_merge_abort_link_of_a_pin_conflict_of_a_repository_two_mounts_reach(
    new_lore_repo, through
):
    """An abort through either mount of a fixed repository whose pin both branches moved settles
    the link conflict at both mounts, which keep the pin they had."""
    urc, pins = diverge_pins_of_both_mounts(new_lore_repo)

    urc.branch_merge_start("feature", message="Merge feature")
    urc.branch_merge_abort(link=through)

    assert link_row_conflicts(urc) == []
    assert assert_pinned_alike(urc) == pins["two"]


@pytest.mark.smoke
@pytest.mark.parametrize("abort", [False, True], ids=["commit", "abort-link"])
def test_link_merge_all_of_a_repository_two_mounts_reach_adding_a_third(new_lore_repo, abort):
    """A link the merged branch adds to a repository two mounts reach, while that repository
    merges, lands at the merge both mounts pin, which its repository's main takes once. An abort
    through one mount rolls all three back to the pin the mounts had."""
    shape = "subtrees"
    urc, d, _ = links_to_one_repository(new_lore_repo, shape)
    diverge_one_repository_two_links_reach(urc, shape)
    urc.branch_switch("feature")
    add_a_link(urc, d, "c", "libs/c", message="Link d a third time")
    urc.branch_switch("main")
    pinned = link_pin_at(urc, "libs/a")

    urc.branch_merge_start("feature", message="Merge feature", no_commit=True)
    staged = {link_pin_at(urc, mount) for mount in ("libs/a", "libs/b", "libs/c")}
    assert len(staged) == 1
    if abort:
        urc.branch_merge_abort(link="libs/a")
        assert {link_pin_at(urc, mount) for mount in ("libs/a", "libs/b", "libs/c")} == {
            pinned
        }
        return
    urc.commit("Merge feature")
    urc.push()

    d.branch_switch("main")
    merged = d.revision_info()
    assert {link_pin_at(urc, mount) for mount in ("libs/a", "libs/b", "libs/c")} == {
        merged.signature
    }
    assert_link_holds(urc.clone(), "libs/c", {"d.txt": "base\n"})


@pytest.mark.smoke
def test_link_merge_all_of_an_unchanged_repository_two_mounts_reach_adding_a_third(
    new_lore_repo,
):
    """A link the merged branch adds to a repository two mounts reach, which neither branch
    changed, lands at the pin the mounts keep."""
    urc, d, _ = links_to_one_repository(new_lore_repo, "subtrees")
    pinned = link_pin_at(urc, "libs/a")
    urc.branch_create("feature")
    add_a_link(urc, d, "c", "libs/c", message="Link d a third time")
    urc.branch_switch("main")
    urc.write_commit_push("Change urc on main", {"main.txt": "main\n"})

    urc.branch_merge_start("feature", message="Merge feature")
    urc.push()

    assert {link_pin_at(urc, mount) for mount in ("libs/a", "libs/b", "libs/c")} == {pinned}
    assert_link_holds(urc.clone(), "libs/c", {"d.txt": "base\n"})


@pytest.mark.smoke
def test_link_merge_all_conflict_in_mapped_links_of_a_mapped_link(new_lore_repo):
    """A repository two mounts of a repository itself mounted twice reach is merged once: each
    conflict is marked at the mount that holds it, one resolve settles both, and the commit pins
    the merge at both of its rows and the merge of the repository holding them at both of its
    own, in a clone too."""
    urc, n, pn = mapped_links_in_mapped_links(new_lore_repo)
    paths = ["n1/pn/pn.txt", "n2/pn/pn.txt"]
    urc.branch_create("feature")
    urc.write_commit_push("Change pn on feature", dict.fromkeys(paths, "feature\n"))
    urc.branch_switch("main")
    urc.write_commit_push("Change pn on main", dict.fromkeys(paths, "main\n"))

    urc.branch_merge_start("feature", message="Merge feature")
    assert urc.unresolved_paths() == set(paths)
    urc.write_files(dict.fromkeys(paths, "resolved\n"))
    urc.branch_merge_resolve(".")
    assert urc.unresolved_paths() == set()
    urc.commit("Merge feature")
    urc.push()

    n.branch_switch("main")
    pn.branch_switch("main")
    assert {link_pin_at(urc, mount) for mount in ("n1", "n2")} == {n.revision_info().signature}
    assert {link_pin_at(n, mount) for mount in ("f1/pn", "f2/pn")} == {
        pn.revision_info().signature
    }
    assert len(pn.revision_info().merge.split()) == 2
    for mount in ("n1/pn", "n2/pn"):
        assert_link_holds(urc.clone(), mount, {"pn.txt": "resolved\n"})


@pytest.mark.smoke
def test_link_merge_link_through_a_repository_mounted_twice_is_refused(new_lore_repo):
    """A merge of a link alone through a repository mounted twice, which would repin one of its
    mounts, is refused before anything is written, and the merge of every link merges it."""
    urc, _, pn = mapped_links_in_mapped_links(new_lore_repo)
    urc.branch_create("feature")
    urc.write_commit_push("Change pn on feature", {"n1/pn/pn.txt": "feature\n"})
    urc.branch_switch("main")
    urc.write_commit_push("Change pn on main", {"n2/pn/pn.txt": "main\n"})

    with pytest.raises(NotSupportedError):
        urc.branch_merge_start("feature", message="Merge feature", link="n1/pn")
    assert_nothing_staged(urc)

    urc.branch_merge_start("feature", message="Merge feature")
    urc.push()
    pn.branch_switch("main")
    assert len(pn.revision_info().merge.split()) == 2
    assert_link_holds(urc, "n1/pn", {"pn.txt": "feature\n"})
    assert_link_holds(urc, "n2/pn", {"pn.txt": "main\n"})


@pytest.mark.smoke
def test_link_merge_all_refuses_a_conflicting_repository_another_holder_brings_in(
    new_lore_repo,
):
    """A link the merged branch adds to a repository a link in another repository reaches, whose
    merge conflicts, is refused before anything is written."""
    d = make_repo(new_lore_repo, {"d.txt": "base\n"})
    holder = make_repo(new_lore_repo, {"holder.txt": "base\n"})
    urc = make_repo(new_lore_repo, {"a.txt": "base\n"})
    add_a_link(urc, holder, link_path="vendor/h")
    add_a_link(urc, d, link_path="vendor/h/deps/d")
    urc.branch_create("feature")
    urc.write_commit_push("Change d on feature", {"vendor/h/deps/d/d.txt": "feature\n"})
    add_a_link(urc, d, link_path="libs/d", pin=link_pin_at(urc, "vendor/h/deps/d"))
    urc.branch_switch("main")
    urc.write_commit_push("Change d on main", {"vendor/h/deps/d/d.txt": "main\n"})
    latests = [
        repo.branch_info(b).remote_latest
        for repo in (d, holder)
        for b in ("main", "feature")
    ]

    with pytest.raises(NotSupportedError):
        urc.branch_merge_start("feature", message="Merge feature")

    assert_nothing_staged(urc)
    assert [
        repo.branch_info(b).remote_latest
        for repo in (d, holder)
        for b in ("main", "feature")
    ] == latests


@pytest.mark.smoke
def test_link_merge_all_pin_conflict_in_mapped_links_of_a_mapped_link(new_lore_repo):
    """Both branches moving the pin of a fixed repository mounted twice inside a repository itself
    mounted twice list a link conflict at each mount, which one resolve through either mount
    settles for both rows, realized at both mounts."""
    urc, n, pn = mapped_links_in_mapped_links(new_lore_repo, fixed=True)
    pins = {}
    for content in ("two", "three"):
        pins[content] = push_revision(
            pn, content, {"x/pn.txt": f"{content}\n", "y/pn.txt": f"{content}\n"}
        )
    urc.branch_create("feature")
    update_link(urc, "n1/pn", pin=pins["three"])
    urc.branch_switch("main")
    update_link(urc, "n1/pn", pin=pins["two"])

    started = urc.branch_merge_start("feature", message="Merge feature")
    assert "Link conflict: n1/pn" in started and "Link conflict: n2/pn" in started
    assert sorted(link_row_conflicts(urc)) == ["n1/pn", "n2/pn"]
    urc.branch_merge_resolve_theirs("n1/pn")
    for mount in ("n1/pn", "n2/pn"):
        assert_link_holds(urc, mount, {"pn.txt": "three\n"})
    urc.commit("Merge feature")
    urc.push()

    n.branch_switch("main")
    assert {link_pin_at(n, mount) for mount in ("f1/pn", "f2/pn")} == {pins["three"]}


@pytest.mark.smoke
def test_link_merge_all_of_repositories_mounted_twice_works_out_each_diff_as_for_one_mount(
    new_lore_repo,
):
    """A merge of three repositories each mounted twice, one conflicting, one changed under one
    mount and holding a nested link, and one moved on main alone, merges each once: both mounts of
    each pin one revision, every mount holds both branches' changes, the conflict is marked at its
    mount, and a clone of the pushed merge holds the same. Each repository's diff is worked out
    three times, as that of the repository mounted once. Local changes under mounts the merge
    changes refuse it at the first such link, the second mount of a repository included, starting
    no merge and keeping the changes and the pins."""
    urc = make_repo(new_lore_repo, {"a.txt": "base\n"})
    shape = repositories_mounted_twice(
        lambda files: make_repo(new_lore_repo, files, "Initial linked content"), urc
    )
    sources = {
        name: linked.branch_info("main").remote_latest
        for name, linked in shape.linked.items()
    } | {"nested": shape.nested.branch_info("main").remote_latest}
    pins = shape.pins(urc)
    urc.write_files({"conflicting/a/d.txt": "local\n", "main-only/b/d.txt": "local\n"})

    with pytest.raises(LocalChanges, match="conflicting/a/d.txt"):
        urc.branch_merge_start("main", message="Merge main")
    urc.write_files({"conflicting/a/d.txt": "feature\n"})
    with pytest.raises(LocalChanges, match="main-only/b/d.txt"):
        urc.branch_merge_start("main", message="Merge main")

    assert not has_pending_merge(urc)
    assert read_text(urc, "main-only/b/d.txt") == "local\n"
    assert shape.pins(urc) == pins
    urc.write_files({"main-only/b/d.txt": "base\n"})

    output = urc.branch_merge_start("main", message="Merge main", level="debug")

    diffs = diff3_pairs(output)
    worked_out = {
        name: sum(n for (diffed, _), n in diffs.items() if diffed == source)
        for name, source in sources.items()
    }
    assert worked_out == dict.fromkeys([*MOUNTED_TWICE, "nested"], 3)
    assert urc.unresolved_paths() == {"conflicting/a/d.txt"}
    assert_conflict_marked(urc, "conflicting/a/d.txt")
    urc.branch_merge_resolve_theirs(["conflicting/a/d.txt"])
    urc.commit("Merge main")
    urc.push()
    for repo in (urc, urc.clone(branch="feature")):
        pins = shape.pins(repo)
        assert all(len(pinned) == 1 for pinned in pins.values()), pins
        assert_mounted_twice_merged(repo)


@pytest.mark.smoke
@pytest.mark.parametrize("link", [None, DEFAULT_LINK_MOUNT], ids=["whole", "link alone"])
def test_link_merge_sets_the_metadata_on_the_linked_merge_revision(new_lore_repo, link):
    """--metadata reaches the revision a merge creates in a linked repository and the parent's
    revision, as a commit with metadata sets it on each revision it creates."""
    parent, link_repo = make_parent_with_link(new_lore_repo)
    diverge(
        parent,
        {f"{DEFAULT_LINK_MOUNT}/feature.txt": "feature\n"},
        {f"{DEFAULT_LINK_MOUNT}/main.txt": "main\n"},
    )

    parent.branch_merge_start(
        "feature-branch",
        message="Merge feature",
        link=link,
        metadata={"merged-by": "caller.merger@example.com", "change-request": "CR-9"},
    )
    parent.push()

    for repo in (link_repo.clone(), parent):
        for key, value in (
            ("merged-by", "caller.merger@example.com"),
            ("change-request", "CR-9"),
        ):
            got = metadata_value(repo.revision_metadata_get(key))
            assert got == value, f"{key}: expected {value!r}, got {got!r}"


def diverged_link_alone(new_lore_repo, stop: str) -> tuple[Lore, Lore, str]:
    """A parent and its linked repository whose branches diverge inside the link, so that a merge
    of the link alone stops on a conflict where `stop` is "conflict" and merges cleanly otherwise.
    Returns (parent, link_repo, link_path)."""
    if stop == "conflict":
        return setup_link_merge_conflict(new_lore_repo, files=SHARED_LINK_FILE_CONFLICT)
    parent, link_repo = make_parent_with_link(new_lore_repo)
    diverge(
        parent,
        {f"{DEFAULT_LINK_MOUNT}/feature.txt": "feature\n"},
        {f"{DEFAULT_LINK_MOUNT}/main.txt": "main\n"},
    )
    return parent, link_repo, DEFAULT_LINK_MOUNT


@pytest.mark.smoke
@pytest.mark.parametrize("stop", ["conflict", "no-commit"])
def test_link_merge_of_a_link_alone_that_does_not_commit_leaves_no_metadata_on_the_parent(
    new_lore_repo, stop
):
    """`branch merge start --link` with --metadata that stops on a conflict or runs with
    --no-commit leaves none of the entries on the parent's staged state, and after
    `merge abort --link` a following commit in the parent records none of them."""
    parent, _link_repo, link_path = diverged_link_alone(new_lore_repo, stop)

    parent.branch_merge_start(
        "feature-branch",
        message="Merge feature",
        link=link_path,
        no_commit=stop == "no-commit",
        metadata={"change-request": "CR-9"},
    )

    assert "change-request" not in revision_metadata_keys(parent)
    parent.branch_merge_abort(link=link_path)
    parent.write_commit_push("Unrelated change", {"unrelated.txt": "unrelated\n"})
    assert "change-request" not in revision_metadata_keys(parent)


@pytest.mark.smoke
@pytest.mark.parametrize("given", [False, True], ids=["plain", "with metadata"])
@pytest.mark.parametrize("stop", ["conflict", "no-commit"])
def test_link_merge_of_a_link_alone_that_does_not_commit_records_the_metadata_only_when_the_commit_is_given_it(
    new_lore_repo, stop, given
):
    """After `branch merge start --link` with --metadata that stops on a conflict or runs with
    --no-commit, the commit of the whole instance that finishes the merge records the entries on
    the parent's revision and on the linked revision only when it is given them."""
    parent, link_repo, link_path = diverged_link_alone(new_lore_repo, stop)
    entries = {"change-request": "CR-9"}

    parent.branch_merge_start(
        "feature-branch",
        message="Merge feature",
        link=link_path,
        no_commit=stop == "no-commit",
        metadata=entries,
    )
    if stop == "conflict":
        conflict_file = f"{link_path}/{SHARED_LINK_FILE_CONFLICT[0]['path']}"
        parent.write_files({conflict_file: "resolved content\n"})
        parent.branch_merge_resolve(conflict_file)
    parent.commit("Finish the link merge", metadata=entries if given else None)
    parent.push()

    for repo in (link_repo.clone(), parent):
        message = repo.revision_metadata_get("message").strip()
        assert message == "Finish the link merge", message
        if given:
            got = metadata_value(repo.revision_metadata_get("change-request"))
            assert got == "CR-9", got
        else:
            assert "change-request" not in revision_metadata_keys(repo)


@pytest.mark.smoke
def test_link_merge_of_a_link_alone_refuses_metadata_the_parent_cannot_hold(
    new_lore_repo,
):
    """`branch merge start --link` refuses --metadata that fits on the linked merge revision but
    takes the parent's staged metadata over the size limit, leaving the working tree and the
    staged state as they were."""
    parent, _link_repo = make_parent_with_link(new_lore_repo)
    diverge(
        parent,
        {f"{DEFAULT_LINK_MOUNT}/feature.txt": "feature\n"},
        {f"{DEFAULT_LINK_MOUNT}/main.txt": "main\n"},
    )
    hold_large_metadata(parent)
    staged = staged_revision(parent)

    with pytest.raises(LoreException) as refused:
        parent.branch_merge_start(
            "feature-branch",
            message="Merge feature",
            link=DEFAULT_LINK_MOUNT,
            metadata={"caller": "c" * CALLER_ENTRY_SIZE},
        )

    assert refused.value.returncode == OVERSIZED, refused.value
    assert staged_revision(parent) == staged
    assert not os.path.exists(
        os.path.join(parent.path, DEFAULT_LINK_MOUNT, "feature.txt")
    )
    assert read_text(parent, f"{DEFAULT_LINK_MOUNT}/main.txt") == "main\n"


@pytest.mark.smoke
def test_link_merge_of_a_link_alone_with_nothing_to_merge_ignores_metadata_the_parent_cannot_hold(
    new_lore_repo,
):
    """`branch merge start --link` of a link that already holds the merged branch changes nothing
    and succeeds with --metadata that would take the parent's staged metadata over the size limit,
    since it creates no parent revision."""
    parent, _link_repo = make_parent_with_link(new_lore_repo)
    diverge(
        parent,
        {f"{DEFAULT_LINK_MOUNT}/feature.txt": "feature\n"},
        {f"{DEFAULT_LINK_MOUNT}/main.txt": "main\n"},
    )
    parent.branch_merge_start(
        "feature-branch", message="Merge feature", link=DEFAULT_LINK_MOUNT
    )
    parent.push()
    hold_large_metadata(parent)
    staged = staged_revision(parent)

    parent.branch_merge_start(
        "feature-branch",
        message="Merge feature again",
        link=DEFAULT_LINK_MOUNT,
        metadata={"caller": "c" * CALLER_ENTRY_SIZE},
    )

    assert staged_revision(parent) == staged


@pytest.mark.smoke
def test_link_merge_refuses_metadata_over_the_size_limit_before_writing_a_link(
    new_lore_repo,
):
    """A whole merge whose parent revision's metadata would exceed the size limit, while the
    linked merge revision's fits, refuses before it writes the linked repository's merge, which it
    writes ahead of the parent's, leaving the working tree and the staged state as they were."""
    parent, _link_repo = make_parent_with_link(new_lore_repo)
    parent.branch_create("feature-branch")
    parent.write_commit_push(
        "Feature link change", {f"{DEFAULT_LINK_MOUNT}/feature.txt": "feature\n"}
    )
    hold_large_metadata(parent)
    parent.write_commit_push("Feature parent change", {"feature.txt": "feature\n"})
    parent.branch_switch("main")
    parent.write_commit_push(
        "Main changes", {f"{DEFAULT_LINK_MOUNT}/main.txt": "main\n"}
    )
    staged = staged_revision(parent)

    with pytest.raises(LoreException) as refused:
        parent.branch_merge_start(
            "feature-branch",
            message="Merge feature",
            inherit_metadata=["*"],
            metadata={"caller": "c" * CALLER_ENTRY_SIZE},
        )

    assert refused.value.returncode == OVERSIZED, refused.value
    assert staged_revision(parent) == staged
    assert not os.path.exists(
        os.path.join(parent.path, DEFAULT_LINK_MOUNT, "feature.txt")
    )
    assert not os.path.exists(os.path.join(parent.path, "feature.txt"))


@pytest.mark.smoke
def test_link_merge_stopped_by_a_conflict_in_a_link_keeps_the_metadata_for_the_commit(
    new_lore_repo,
):
    """A whole merge with --metadata that stops on a conflict in a linked repository keeps the
    entries, and the commit that finishes it records them on the parent's revision and on the
    linked revision it creates."""
    urc, link_repo, link_path = setup_link_merge_conflict(
        new_lore_repo, files=SHARED_LINK_FILE_CONFLICT
    )
    urc.branch_merge_start(
        "feature-branch", message="Merge feature", metadata={"change-request": "CR-9"}
    )
    conflict_file = f"{link_path}/shared-link-file.txt"
    urc.write_files({conflict_file: "resolved content\n"})
    urc.branch_merge_resolve(conflict_file)
    urc.commit("Merge feature with the link conflict resolved")
    urc.push()

    for repo in (link_repo.clone(), urc):
        got = metadata_value(repo.revision_metadata_get("change-request"))
        assert got == "CR-9", got


@pytest.mark.smoke
def test_link_merge_refuses_a_link_message_taking_the_linked_revision_over_the_size_limit(
    new_lore_repo,
):
    """A whole merge whose commit gives the linked revision the parent's metadata with a per-link
    message that takes it over the size limit, while the parent's revision fits with its own
    message, refuses before it writes, leaving the working tree and the staged state as they
    were."""
    parent, _link_repo = make_parent_with_link(new_lore_repo)
    parent.branch_create("feature-branch")
    parent.write_commit_push(
        "Feature link change", {f"{DEFAULT_LINK_MOUNT}/feature.txt": "feature\n"}
    )
    hold_large_metadata(parent)
    parent.write_commit_push("Feature parent change", {"feature.txt": "feature\n"})
    parent.branch_switch("main")
    parent.write_commit_push(
        "Main changes", {f"{DEFAULT_LINK_MOUNT}/main.txt": "main\n"}
    )
    staged = staged_revision(parent)

    with pytest.raises(LoreException) as refused:
        parent.branch_merge_start(
            "feature-branch",
            message="Merge feature",
            inherit_metadata=["*"],
            link_messages={DEFAULT_LINK_MOUNT: "l" * CALLER_ENTRY_SIZE},
        )

    assert refused.value.returncode == OVERSIZED, refused.value
    assert staged_revision(parent) == staged
    assert not os.path.exists(
        os.path.join(parent.path, DEFAULT_LINK_MOUNT, "feature.txt")
    )
    assert not os.path.exists(os.path.join(parent.path, "feature.txt"))


@pytest.mark.smoke
def test_link_merge_into_a_link_alone_sets_the_metadata_on_the_target_revision(new_lore_repo):
    """`branch merge into --link` sets --metadata on the revision it creates on the target
    branch."""
    parent, _link_repo = make_parent_with_link(new_lore_repo)
    parent.branch_create("feature-branch")
    parent.write_commit_push(
        "Feature changes", {f"{DEFAULT_LINK_MOUNT}/feature.txt": "feature\n"}
    )

    parent.branch_merge_into(
        "main",
        "Merge feature into main",
        link=DEFAULT_LINK_MOUNT,
        metadata={"change-request": "CR-9"},
    )

    got = metadata_value(
        parent.revision_metadata_get("change-request", revision="main@LATEST")
    )
    assert got == "CR-9", got


@pytest.mark.smoke
def test_link_merge_into_sets_the_metadata_on_the_linked_merge_revision(new_lore_repo):
    """`branch merge into` sets --metadata on the merge revision it creates in a linked
    repository, as on the revision it creates on the target branch."""
    repo, outer, inner = link_holding_a_link_added_on_branch(
        new_lore_repo, LINK_FILE_EDITS[1], {}
    )
    merge_main_into_feature(repo)
    move_linked_main_inside(outer, {"c.txt": LINK_FILE_EDITS[2]})

    repo.branch_merge_into(
        "main", "Merge feature into main", metadata={"change-request": "CR-9"}
    )

    for holder, revision in ((repo, "main@LATEST"), (inner.clone(), None)):
        got = metadata_value(
            holder.revision_metadata_get("change-request", revision=revision)
        )
        assert got == "CR-9", got


@pytest.mark.smoke
def test_link_merge_into_refuses_metadata_over_the_size_limit_before_committing(new_lore_repo):
    """`branch merge into` whose revision on the target branch would hold metadata over the size
    limit, while the merge revisions it commits ahead of it in linked repositories fit, refuses
    before it commits any, leaving the target branch and each linked repository's branch as they
    were."""
    repo, outer, inner = link_holding_a_link_added_on_branch(
        new_lore_repo, LINK_FILE_EDITS[1], {}
    )
    merge_main_into_feature(repo)
    move_linked_main_inside(outer, {"c.txt": LINK_FILE_EDITS[2]})
    hold_large_metadata(repo)
    repo.write_commit_push("Feature parent change", {"feature.txt": "feature\n"})
    latest = {
        name: holder.branch_info("main").remote_latest
        for name, holder in (("parent", repo), ("outer", outer), ("inner", inner))
    }

    with pytest.raises(LoreException) as refused:
        repo.branch_merge_into(
            "main",
            "Merge feature into main",
            inherit_metadata=["*"],
            metadata={"caller": "c" * CALLER_ENTRY_SIZE},
        )

    assert refused.value.returncode == OVERSIZED, refused.value
    assert {
        name: holder.branch_info("main").remote_latest
        for name, holder in (("parent", repo), ("outer", outer), ("inner", inner))
    } == latest


@pytest.mark.smoke
def test_link_merge_all_takes_link_changes_out_of_view(new_lore_repo, scratch_dir):
    """A merge under a view merges a link whose incoming changes are all at paths the view
    excludes, rather than skipping it as holding no content divergence."""
    link_path = "linked"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"x.bat": "base\n", "keep.txt": "base\n"},
        {"top.txt": "base\n"},
    )
    view_filter = scratch_dir("viewfilter", create=True) / "view_filter.txt"
    view_filter.write_text("*.bat\n")
    clone = urc.clone(view=str(view_filter))

    diverge(urc, {f"{link_path}/x.bat": "feature\n"}, {"top.txt": "main\n"})
    clone.revision_sync()
    clone.branch_merge_start("feature-branch", message="Merge feature-branch")
    clone.push()
    assert not clone.path_exists(f"{link_path}/x.bat")

    verify = urc.clone()
    assert verify.read_files()[f"{link_path}/x.bat"] == "feature\n"


@pytest.mark.smoke
def test_link_merge_folder_conflict_in_a_nested_link_is_resolved_with_the_last_file_below_it(
    new_lore_repo,
):
    """A folder of the repository linked inside a linked repository, which main deletes and the
    merged branch renames only in case, editing each file in it, conflicts inside that link at the
    folder and at each file. Marking the files resolved one by one leaves the folder in conflict
    until the last of them, which resolves it, and the merge of every link commits. A resolve
    taking a side inside a link nested in another is refused, so the files are marked resolved."""
    urc, _, repo_c, _, nested = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "deps/c"
    )
    urc.write_commit_push(
        "Add Dir/Sub",
        {f"{nested}/Dir/Sub/c.txt": "c\n", f"{nested}/Dir/Sub/d.txt": "d\n"},
    )
    renamed = f"{nested}/Dir/sub"
    urc.branch_create("feature")
    repo_c.branch_switch("feature")
    repo_c.move("Dir/Sub", "Dir/sub")
    repo_c.stage_move("Dir/Sub", "Dir/sub")
    repo_c.write_files({"Dir/sub/c.txt": "feature\n", "Dir/sub/d.txt": "feature\n"})
    repo_c.stage(["Dir/sub/c.txt", "Dir/sub/d.txt"])
    repo_c.commit("Rename Dir/Sub in case and edit its files")
    repo_c.push()
    update_link(urc, nested)
    urc.branch_switch("main")
    delete_commit_push(urc, f"{nested}/Dir/Sub", "Delete Dir/Sub")

    urc.branch_merge_start("feature", no_commit=True, check=False)
    assert urc.unresolved_paths() == {renamed, f"{renamed}/c.txt", f"{renamed}/d.txt"}

    urc.branch_merge_resolve(f"{renamed}/c.txt")
    assert urc.unresolved_paths() == {renamed, f"{renamed}/d.txt"}
    urc.branch_merge_resolve(f"{renamed}/d.txt")
    assert urc.unresolved_paths() == set(), "the resolve must settle the folder"
    urc.commit("Merge")


@pytest.mark.smoke
def test_link_merge_folder_conflict_in_a_nested_link_is_resolved_by_naming_it(
    new_lore_repo,
):
    """A folder of the repository linked inside a linked repository, which main deletes and the
    merged branch renames only in case, adding a file to it, conflicts inside that link at the
    folder alone. Marking the folder resolved, with nothing in conflict below it, resolves it
    with the file the merge added, and the merge of every link commits that."""
    urc, _, repo_c, _, nested = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "deps/c"
    )
    urc.write_commit_push("Add Dir/Sub", {f"{nested}/Dir/Sub/c.txt": "c\n"})
    renamed = f"{nested}/Dir/sub"
    urc.branch_create("feature")
    repo_c.branch_switch("feature")
    repo_c.move("Dir/Sub", "Dir/sub")
    repo_c.stage_move("Dir/Sub", "Dir/sub")
    repo_c.write_files({"Dir/sub/n.txt": "added\n"})
    repo_c.stage("Dir/sub/n.txt")
    repo_c.commit("Rename Dir/Sub in case and add a file to it")
    repo_c.push()
    update_link(urc, nested)
    urc.branch_switch("main")
    delete_commit_push(urc, f"{nested}/Dir/Sub", "Delete Dir/Sub")

    urc.branch_merge_start("feature", no_commit=True, check=False)
    assert urc.unresolved_paths() == {renamed}
    urc.branch_merge_resolve(renamed)
    assert urc.unresolved_paths() == set()
    urc.commit("Merge")
    assert urc.file_exists(f"{renamed}/n.txt")
