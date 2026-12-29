# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import json
import os
import stat
import sys

import pytest
from error_types import (
    ImproperArgumentsError,
    LocalChanges,
    LoreException,
    NotInProgress,
    NotSupportedError,
    UnresolvedConflictError,
)
from link_helpers import (
    DEFAULT_PARENT_FILE,
    DISABLE_AUTO_FOLLOW,
    FOLDER_CHANGES,
    FOLDER_SOURCES,
    LINK_FILE_EDITS,
    MERGED_EDITS,
    NESTED_FOLDER,
    NESTED_LINK,
    OTHER_FILE_EDITS,
    OTHER_FOLDER,
    SHARED_FOLDER,
    add_a_link,
    assert_conflict_marked,
    assert_crr_clean,
    assert_holds_folder,
    assert_holds_link,
    assert_holds_side,
    assert_holds_side_in_merge,
    assert_link_carries,
    assert_link_holds,
    assert_link_on_branch,
    assert_links_carry,
    assert_mains_hold_the_merge,
    assert_merge_settled,
    assert_merge_settled_carrying,
    assert_merge_settled_on_side,
    assert_mount_conflict,
    assert_mount_exposes,
    assert_mount_source,
    assert_nested_link_carries,
    assert_nothing_staged,
    assert_pinned_at_linked_main,
    assert_warns_once,
    change_actions,
    change_inside_the_folder,
    commit_through_mount,
    committed_link_pin,
    conflicted_count,
    delete_commit_push,
    diverge,
    diverge_link_pins,
    fail_unless_holds,
    fixed_link_pinned_on_main,
    folder_beside_a_link_nesting_its_repository,
    folder_changed_beside_its_link,
    folder_in_a_link_replaced_by_a_nested_link,
    folder_replaced_by_a_link,
    folders_changed_beside_links_to_one_repository,
    folders_replaced_by_links_to_one_repository,
    in_the_linked_repository,
    in_the_shared_mount,
    link_added_on_branch_and_main_moved,
    link_added_on_feature_branch,
    link_edited_on_both_sides,
    link_flags,
    link_holding_a_link_added_on_branch,
    link_pin,
    link_pin_at,
    link_pins,
    link_readded_fixed_on_feature,
    link_replaced_by_its_folder,
    link_row_conflicts,
    make_parent_with_link,
    make_parent_with_links,
    make_parent_with_remount,
    make_repo,
    make_repo_renumbering_folder,
    merge_main_into_feature,
    mount_conflict,
    mount_conflict_branches,
    mount_listing,
    mounted_files,
    move_linked_main_inside,
    parent_linking_at,
    push_revision,
    remote_branch_entries,
    remote_branch_names,
    remount,
    remove_link,
    replace_folder_with_a_link,
    replace_link_with_folder,
    rework_inside_the_folder,
    shared_link_row,
    sorted_by_name,
    update_link,
)
from lore_parsers import find_status_entry, parse_jsonl, parse_status_json
from test_utils import (
    assert_merges_agree,
    assert_verifies,
    is_executable,
    link_entries,
    links_by_path,
    read_text,
    registered_links,
    source_paths_by_link_path,
    status_paths,
    unstaged_entries,
    view_file,
    working_tree_files,
)

from lore import Lore

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)

# ---------------------------------------------------------------------------
# Links crossing branches: the link registry travels with the merge.
#
# A link lives both as a link node in the tree and as a `LinkReference` in the
# state's link registry. A merge that carries the node has to carry the entry,
# or the link lands in a state whose registry never mentions it.
# ---------------------------------------------------------------------------


@pytest.mark.smoke
def test_link_add_on_branch_merge_start(new_lore_repo):
    """A link added on a branch survives `branch merge start` into main."""
    link_path = "linked/repo"
    repo, source_repo = link_added_on_feature_branch(new_lore_repo, link_path)

    repo.branch_switch("main")
    assert not repo.path_exists(link_path), (
        "Link path should not exist on main before the merge"
    )

    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    repo.push()

    assert_crr_clean(
        repo,
        expected_files_present=["main-file.txt", f"{link_path}/link-file.txt"],
        expected_files_absent=[],
        expected_links={link_path: source_repo.get_id()},
    )

    assert_link_on_branch(repo, link_path, source_repo, "main")

    # A fresh clone of main resolves the same link.
    clone = repo.clone()
    assert registered_links(clone) == {link_path: source_repo.get_id()}, (
        "Merged link should be listed in a fresh clone"
    )
    assert clone.file_exists(f"{link_path}/link-file.txt"), (
        "Linked content should be cloned from the merged revision"
    )

    # Without a registry entry the merged link node is unreachable: staging under
    # the mount path fails with `Link not found`.
    pin_before = link_pin(repo, source_repo.get_id())

    linked_file = f"{link_path}/link-file.txt"
    repo.write_files({linked_file: "changed through the mount path after the merge\n"})
    repo.stage(scan=True)
    repo.commit("Change inside the merged link")
    repo.push()

    assert "changed through the mount path after the merge" in read_text(
        repo, linked_file
    ), "Committed content should remain on disk"

    pin_after = link_pin(repo, source_repo.get_id())
    assert pin_after != pin_before, (
        "Committing into the merged link should advance its pin"
    )

    assert_crr_clean(
        repo,
        expected_files_present=[linked_file],
        expected_files_absent=[],
        expected_links={link_path: source_repo.get_id()},
    )


@pytest.mark.smoke
def test_link_add_on_branch_merge_into(new_lore_repo):
    """A link added on a branch survives `branch merge into` main."""
    link_path = "linked/repo"
    repo, source_repo = link_added_on_feature_branch(new_lore_repo, link_path)

    repo.branch_merge_into("main", message="Merge feature-branch into main")
    repo.branch_switch("main")

    assert_crr_clean(
        repo,
        expected_files_present=["main-file.txt", f"{link_path}/link-file.txt"],
        expected_files_absent=[],
        expected_links={link_path: source_repo.get_id()},
    )


@pytest.mark.smoke
@pytest.mark.parametrize("merge_into", [False, True])
def test_link_add_merged_into_another_branch_pushes(new_lore_repo, merge_into):
    """A link merged onto a branch it was not added on follows that branch and pushes.

    The link follows its parent's branch, which only `link add` and `branch create` give a
    counterpart in the linked repository, so the merge has to give it one.
    """
    link_path = "linked/repo"
    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})
    source_repo = make_repo(
        new_lore_repo, {"shared/link-file.txt": "link source content\n"}
    )

    repo.branch_create("release")
    repo.write_commit_push("Release change", {"release-file.txt": "release\n"})
    repo.branch_switch("main")
    repo.branch_create("feature-branch")
    add_a_link(repo, source_repo, "shared", link_path=link_path)

    if merge_into:
        repo.branch_merge_start("release", message="Merge release into feature-branch")
        repo.push()
        repo.branch_merge_into("release", message="Merge feature-branch into release")
        repo.branch_switch("release")
    else:
        repo.branch_switch("release")
        repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    repo.write_commit_push("Change on release", {"after-merge.txt": "after\n"})

    assert_link_on_branch(repo, link_path, source_repo, "release")
    clone = repo.clone(branch="release")
    assert clone.file_exists(f"{link_path}/link-file.txt"), (
        "A fresh clone of the merged branch should expose the linked content"
    )


@pytest.mark.smoke
def test_link_add_merged_with_ignore_links_leaves_linked_branches(new_lore_repo):
    """`--ignore-links` creates no branch in a linked repository a merge brings in, and warns
    that the repository was left unmerged."""
    source_repo = make_repo(new_lore_repo, {"link-file.txt": "link source content\n"})
    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})

    repo.branch_create("feature-branch")
    repo.write_commit_push("Feature change", {"feature-file.txt": "feature\n"})
    repo.branch_switch("main")
    add_a_link(repo, source_repo, link_path="linked/repo")

    repo.branch_switch("feature-branch")
    output = repo.branch_merge_start("main", message="Merge main", ignore_links=True)

    branches = remote_branch_names(source_repo)
    assert branches == ["main"], (
        f"The linked repository should still hold only 'main'.\nGot: {branches}"
    )
    assert_warns_once(output)


@pytest.mark.smoke
def test_link_add_merged_into_with_ignore_links_leaves_its_repository(new_lore_repo):
    """`merge into --ignore-links` leaves the repository of a link it brings in unmerged, and
    warns of it."""
    repo, source_repo = link_added_on_feature_branch(new_lore_repo, "linked/repo")
    repo.write_commit_push(
        "Edit inside the link", {"linked/repo/link-file.txt": "edit\n"}
    )
    linked_main = source_repo.branch_info("main").remote_latest

    output = repo.branch_merge_into("main", message="Merge", ignore_links=True)

    assert source_repo.branch_info("main").remote_latest == linked_main
    assert_warns_once(output)


def _unresolved_rows(repo: Lore, path: str | None = None) -> list[str]:
    """The unresolved conflicts `status` lists below `path`, each as often as it lists it."""
    return sorted(
        entry["path"]
        for entry in parse_status_json(repo.status(path, json=True))
        if entry["flagConflictUnresolved"]
    )


def _assert_status_and_conflicts_list_name(repo: Lore, paths: list[str]):
    """`status` and `merge conflicts list` both name `paths` as the unresolved conflicts, once
    each."""
    listed = repo.branch_merge_conflicts_list(json=True)
    named = [
        entry["path"] for entry in parse_jsonl(listed, "branchMergeConflictFile")
    ] + [
        entry["linkPath"] for entry in parse_jsonl(listed, "branchMergeLinkPinConflict")
    ]
    assert sorted(named) == sorted(paths), f"conflicts list - Got:\n{listed}"
    assert _unresolved_rows(repo) == sorted(paths)


@pytest.mark.smoke
@pytest.mark.parametrize(
    "merge_into, feature_edit, linked_main_files, outer",
    [
        (False, "edited on feature\n", {}, ""),
        (False, None, {"main-only.txt": "main\n"}, ""),
        (True, "edited on feature\n", {"main-only.txt": "main\n"}, ""),
        (False, "edited on feature\n", {"main-only.txt": "main\n"}, "outer"),
    ],
    ids=["edited", "linked main moved", "merge into", "nested"],
)
def test_link_added_on_branch_merges_its_repository(
    new_lore_repo, merge_into, feature_edit, linked_main_files, outer
):
    """A following link a merged branch adds is merged in its repository's own branch, which the
    link lands pinned at, so a commit inside the link afterwards pushes. `outer` adds the link in
    a link mounted there."""
    link_path = f"{outer}/linked/repo".lstrip("/")
    repo, source_repo = link_added_on_branch_and_main_moved(
        new_lore_repo,
        link_path,
        feature_edit,
        {} if merge_into else linked_main_files,
        outer,
    )

    if merge_into:
        merge_main_into_feature(repo)
        source_repo.write_commit_push("Linked main moves on", linked_main_files)
        repo.branch_merge_into("main", message="Merge feature-branch into main")
        repo.branch_switch("main")
    else:
        repo.branch_merge_start("feature-branch", message="Merge feature-branch")
        repo.push()

    assert_pinned_at_linked_main(repo, source_repo)
    assert mounted_files(repo, link_path) == {
        "link-file.txt": feature_edit or "link source content\n",
        **linked_main_files,
    }

    repo.write_commit_push(
        "Edit inside the link on main", {f"{link_path}/link-file.txt": "on main\n"}
    )
    assert_pinned_at_linked_main(repo, source_repo)


@pytest.mark.smoke
@pytest.mark.parametrize("case", ["merge start", "merge into", "merge into subtree"])
def test_link_added_on_branch_merges_the_links_it_holds(new_lore_repo, case):
    """A following link a merged branch adds is merged with the links its repository holds, level
    by level, so an edit the branch made inside a nested link merges with the nested repository's
    own `main`, each `main` holds the merge, and merging again changes nothing. `merge into`
    merges the text of a file both edited, also where the added link mounts a subtree leaving it
    out."""
    merge_into = case != "merge start"
    main_edit = (
        {"c.txt": LINK_FILE_EDITS[2]} if merge_into else {"c-main.txt": "main\n"}
    )
    repo, outer, inner = link_holding_a_link_added_on_branch(
        new_lore_repo,
        LINK_FILE_EDITS[1],
        {} if merge_into else main_edit,
        {"vendor/b": "sub"} if case == "merge into subtree" else None,
    )
    if merge_into:
        merge_main_into_feature(repo)
        move_linked_main_inside(outer, main_edit)
        repo.branch_merge_into("main", message="Merge feature-branch into main")
        repo.branch_switch("main")
    else:
        repo.branch_merge_start("feature-branch", message="Merge feature-branch")
        repo.push()

    merged = (
        {"c.txt": "feature\ntwo\nmain\n"}
        if merge_into
        else {"c.txt": LINK_FILE_EDITS[1], **main_edit}
    )
    assert_mains_hold_the_merge(repo, outer, inner)
    assert mounted_files(outer.clone(), "deps/c") == merged
    if case != "merge into subtree":
        assert mounted_files(repo, NESTED_LINK) == merged

    linked_mains = [r.branch_info("main").remote_latest for r in (outer, inner)]
    repo.branch_merge_start("feature-branch", message="Merge feature-branch again")
    repo.push()
    assert [r.branch_info("main").remote_latest for r in (outer, inner)] == linked_mains
    assert link_pin(repo, outer.get_id()) == linked_mains[0]


@pytest.mark.smoke
@pytest.mark.parametrize("finish", ["resolve", "subtree", "merge into"])
def test_link_added_on_branch_with_conflicting_edits_in_a_link_it_holds(
    new_lore_repo, finish
):
    """A conflict inside a link nested in a link the merged branch adds is marked at its mount, and
    named by `status` and `merge conflicts list`. Resolved, the merge commits and pushes every level. `merge into` refuses it, as does a merge
    whose added link mounts a subtree that leaves out the conflict, leaving the linked
    repositories' branches."""
    main_edit = {"c.txt": "edited on linked main\n"}
    merge_into = finish == "merge into"
    mounts = {"subtree": {"vendor/b": "sub"}}.get(finish)
    repo, outer, inner = link_holding_a_link_added_on_branch(
        new_lore_repo, "edited on feature\n", {} if merge_into else main_edit, mounts
    )
    if merge_into:
        merge_main_into_feature(repo)
        move_linked_main_inside(outer, main_edit)
    branches = [sorted_by_name(remote_branch_entries(r)) for r in (outer, inner)]
    conflicted = f"{NESTED_LINK}/c.txt"

    def assert_nothing_merged():
        assert not repo.path_exists("vendor/b")
        assert_nothing_staged(repo)
        assert [sorted_by_name(remote_branch_entries(r)) for r in (outer, inner)] == (
            branches
        )

    if merge_into:
        with pytest.raises(NotSupportedError):
            repo.branch_merge_into("main", message="Merge feature-branch into main")
        assert [sorted_by_name(remote_branch_entries(r)) for r in (outer, inner)] == (
            branches
        )
        return
    if finish == "subtree":
        with pytest.raises(NotSupportedError):
            repo.branch_merge_start("feature-branch", message="Merge feature-branch")
        assert_nothing_merged()
        return

    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    assert_conflict_marked(repo, conflicted)
    _assert_status_and_conflicts_list_name(repo, [conflicted])

    repo.write_files({conflicted: "resolved\n"})
    repo.branch_merge_resolve(conflicted)
    repo.commit("Merge feature-branch")
    repo.push()

    assert_mains_hold_the_merge(repo, outer, inner)
    assert mounted_files(repo.clone(), NESTED_LINK) == {"c.txt": "resolved\n"}


@pytest.mark.smoke
def test_link_added_inside_a_subtree_link_conflicting_out_of_the_subtree_is_refused(
    new_lore_repo,
):
    """A link a merged branch adds inside a link it adds mounting a subtree, whose merge conflicts
    outside that subtree, where nothing would mark the conflict, refuses the merge."""
    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})
    outer = make_repo(new_lore_repo, {"sub/s.txt": "s\n"})
    inner = make_repo(new_lore_repo, {"x.txt": "x base\n"})
    repo.branch_create("feature-branch")
    feature_id = repo.branch_info("feature-branch").id
    inner.branch_create("feature-branch", id=feature_id)
    inner.write_commit_push("Edit on feature branch", {"x.txt": "feature\n"})
    inner.branch_switch("main")
    inner.write_commit_push("Edit on main", {"x.txt": "main\n"})
    outer.branch_create("feature-branch", id=feature_id)
    add_a_link(outer, inner, link_path="deps/x")
    add_a_link(repo, outer, "sub", link_path="vendor/b")
    repo.branch_switch("main")
    repo.write_commit_push("Change on main", {"root.txt": "root\n"})

    with pytest.raises(NotSupportedError):
        repo.branch_merge_start("feature-branch", message="Merge feature-branch")

    assert not repo.path_exists("vendor/b")
    assert_nothing_staged(repo)


@pytest.mark.smoke
@pytest.mark.parametrize("merge_into", [False, True], ids=["merge start", "merge into"])
def test_links_in_a_link_added_on_branch_reaching_one_repository(new_lore_repo, merge_into):
    """Two links inside a link the merged branch adds reaching one repository take one merge of
    it, at both mounts. `merge into`, which commits each merge on its own, refuses them."""
    repo, outer, inner = link_holding_a_link_added_on_branch(
        new_lore_repo,
        LINK_FILE_EDITS[1],
        {},
        inner_mounts={"deps/c": "/x", "deps/c2": "/y"},
    )
    if merge_into:
        merge_main_into_feature(repo)
    move_linked_main_inside(outer, {"c-main.txt": "main\n"})
    linked_mains = [r.branch_info("main").remote_latest for r in (outer, inner)]

    if merge_into:
        with pytest.raises(NotSupportedError):
            repo.branch_merge_into("main", message="Merge feature-branch into main")
        assert [r.branch_info("main").remote_latest for r in (outer, inner)] == linked_mains
        return

    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    repo.push()

    assert_mains_hold_the_merge(repo, outer, inner)
    assert mounted_files(repo, "vendor/b/deps/c") == {
        "c.txt": LINK_FILE_EDITS[1],
        "c-main.txt": "main\n",
    }
    assert mounted_files(repo, "vendor/b/deps/c2") == {"c.txt": LINK_FILE_EDITS[0]}


@pytest.mark.smoke
def test_links_a_merged_branch_adds_to_one_repository_at_two_levels_are_refused(
    new_lore_repo,
):
    """Links the merged branch adds to one repository, at the root and inside a link it adds,
    which would merge the repository twice, refuse the merge."""
    inner = make_repo(new_lore_repo, {"c.txt": "c base\n"})
    outer = make_repo(new_lore_repo, {"b.txt": "b base\n"})
    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})
    repo.branch_create("feature-branch")
    feature_id = repo.branch_info("feature-branch").id
    for linked in (outer, inner):
        linked.branch_create("feature-branch", id=feature_id)
    inner.write_commit_push("Edit on feature branch", {"c.txt": "feature\n"})
    add_a_link(outer, inner, link_path="deps/c")
    repo.link_add("vendor/b", outer.get_id(), "/")
    repo.link_add("vendor/c", inner.get_id(), "/")
    repo.commit("Add links to both repositories on feature branch")
    repo.push()
    for linked in (outer, inner):
        linked.branch_switch("main")
        linked.write_commit_push("Edit on main", {"main.txt": "main\n"})
    repo.branch_switch("main")
    repo.write_commit_push("Change on main", {"root.txt": "root\n"})

    with pytest.raises(NotSupportedError):
        repo.branch_merge_start("feature-branch", message="Merge feature-branch")

    assert not repo.path_exists("vendor/b")
    assert_nothing_staged(repo)


@pytest.mark.smoke
def test_link_added_on_branch_whose_repository_both_branches_link_alike_merges_the_link(
    new_lore_repo,
):
    """A link both branches add at one path inside a link the merged branch adds, pinned on each
    branch, merges the branch's edits inside it, though nothing else in the added repository
    differs."""
    inner = make_repo(new_lore_repo, {"c.txt": LINK_FILE_EDITS[0]})
    outer = make_repo(new_lore_repo, {"deps/readme.txt": "deps\n"})
    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})
    repo.branch_create("feature-branch")
    feature_id = repo.branch_info("feature-branch").id
    for linked in (outer, inner):
        linked.branch_create("feature-branch", id=feature_id)
    inner.write_commit_push("Edit on feature branch", {"c.txt": LINK_FILE_EDITS[1]})
    add_a_link(outer, inner, link_path="deps/c")
    add_a_link(repo, outer, link_path="vendor/b")
    inner.branch_switch("main")
    inner.write_commit_push("Edit on main", {"c-main.txt": "main\n"})
    outer.branch_switch("main")
    add_a_link(outer, inner, link_path="deps/c")
    repo.branch_switch("main")
    repo.write_commit_push("Change on main", {"root.txt": "root\n"})

    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    repo.push()

    assert mounted_files(repo, NESTED_LINK) == {
        "c.txt": LINK_FILE_EDITS[1],
        "c-main.txt": "main\n",
    }
    assert_mains_hold_the_merge(repo, outer, inner)


@pytest.mark.smoke
def test_link_added_on_branch_with_a_pin_both_branches_moved_inside_is_refused(new_lore_repo):
    """A link both branches repinned inside a link the merged branch adds, which the working tree
    holds none of to settle the row in, refuses the merge."""
    inner = make_repo(new_lore_repo, {"c.txt": "c base\n"})
    outer = make_repo(new_lore_repo, {"b.txt": "b base\n"})
    add_a_link(outer, inner, link_path="deps/c", disable_branching=True)
    pins = [
        push_revision(inner, f"Revision for {side}", {"c.txt": f"{side}\n"})
        for side in ("feature", "main")
    ]
    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})
    repo.branch_create("feature-branch")
    outer.branch_create("feature-branch", id=repo.branch_info("feature-branch").id)
    for branch, pin in zip(("feature-branch", "main"), pins):
        outer.branch_switch(branch)
        update_link(outer, "deps/c", pin=pin)
    add_a_link(repo, outer, link_path="vendor/b")
    repo.branch_switch("main")
    repo.write_commit_push("Change on main", {"root.txt": "root\n"})

    with pytest.raises(NotSupportedError):
        repo.branch_merge_start("feature-branch", message="Merge feature-branch")

    assert not repo.path_exists("vendor/b")
    assert_nothing_staged(repo)


@pytest.mark.smoke
@pytest.mark.parametrize("merge_into", [False, True], ids=["merge start", "merge into"])
def test_links_a_merged_branch_adds_inside_each_other_take_the_branch_they_land_on(
    new_lore_repo, merge_into
):
    """Links a merged branch adds, each inside the one before, land merged, and the last two, to
    repositories with no branch for them to land on, with that branch created, so a commit inside
    the innermost afterwards pushes."""
    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})
    holders = [make_repo(new_lore_repo, {"holder.txt": "base\n"}) for _ in range(3)]
    innermost = make_repo(new_lore_repo, {"d.txt": "d base\n"})
    repo.branch_create("release")
    for holder in [repo, *holders[:2]]:
        if holder is not repo:
            holder.branch_create("release", id=repo.branch_info("release").id)
        holder.write_commit_push("Change on release", {"release.txt": "release\n"})
    repo.branch_create("feature-branch")
    feature_id = repo.branch_info("feature-branch").id
    linked = innermost
    for holder in reversed(holders):
        holder.branch_create("feature-branch", id=feature_id)
        add_a_link(holder, linked, link_path="deps/linked")
        linked = holder
    add_a_link(repo, linked, link_path="vendor/b")

    if merge_into:
        repo.branch_merge_into("release", message="Merge feature-branch into release")
        repo.branch_switch("release")
    else:
        repo.branch_switch("release")
        repo.branch_merge_start("feature-branch", message="Merge feature-branch")
        repo.push()
    mount = "vendor/b/deps/linked/deps/linked/deps/linked"
    repo.write_commit_push(
        "Edit inside the innermost link", {f"{mount}/d.txt": "on release\n"}
    )

    for missing in [holders[2], innermost]:
        assert "release" in {entry["name"] for entry in remote_branch_entries(missing)}
    assert mounted_files(repo.clone(branch="release"), mount) == {
        "d.txt": "on release\n"
    }


@pytest.mark.smoke
def test_link_added_on_branch_to_a_repository_linked_already_shares_its_pin(
    new_lore_repo,
):
    """A following link a merged branch adds to a repository the target links already lands at
    the pin of the target's link, which one repository's links share, however the repository's
    own branch moved on."""
    repo, source_repo = make_parent_with_link(
        new_lore_repo,
        "linked/a",
        link_files={"a/linked.txt": "linked content\n", "b/linked.txt": "linked content\n"},
        source_path="/a",
    )
    pin = link_pin(repo, source_repo.get_id())
    repo.branch_create("feature-branch")
    add_a_link(repo, source_repo, "/b", link_path="linked/b")
    source_repo.write_commit_push("Linked main moves on", {"main-only.txt": "main\n"})
    repo.branch_switch("main")
    repo.write_commit_push("Change on main", {"root.txt": "root\n"})

    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    repo.push()

    assert link_pins(repo.clone(), source_repo.get_id()) == [pin, pin]
    assert mounted_files(repo, "linked/b") == {"linked.txt": "linked content\n"}


@pytest.mark.smoke
@pytest.mark.parametrize(
    "outer, outside",
    [("", "main-file.txt"), ("outer", DEFAULT_PARENT_FILE)],
    ids=["top", "nested"],
)
def test_link_added_on_branch_with_conflicting_edits_merges_once_resolved(
    new_lore_repo, outer, outside
):
    """Edits a merged branch makes inside a link it adds stop the merge where they conflict with
    the linked repository's own branch, which `status` and `merge conflicts list` name. Once
    resolved, starting the merge again is refused, and the merge pushes the linked repository's
    merge with it. `outer` adds the link in a link mounted there."""
    link_path = f"{outer}/linked/repo".lstrip("/")
    repo, source_repo = link_added_on_branch_and_main_moved(
        new_lore_repo,
        link_path,
        "edited on feature\n",
        {"link-file.txt": "edited on linked main\n"},
        outer,
    )

    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    conflicted = f"{link_path}/link-file.txt"
    assert_conflict_marked(repo, conflicted)
    _assert_status_and_conflicts_list_name(repo, [conflicted])
    assert _unresolved_rows(repo, conflicted) == [conflicted]
    assert [path.lower() for path in _unresolved_rows(repo, link_path.upper())] == [conflicted]
    assert _unresolved_rows(repo, outside) == []
    checked = parse_status_json(repo.status(check_dirty=True, json=True))
    assert [e["path"] for e in checked if e["flagConflictUnresolved"]] == [conflicted]

    repo.write_files({conflicted: "resolved\n"})
    repo.branch_merge_resolve(conflicted)
    resolved = find_status_entry(parse_status_json(repo.status(json=True)), conflicted)
    assert resolved and resolved["flagConflict"] and resolved["flagStaged"], (
        f"The resolved file should stay listed, staged - Got: {resolved}"
    )
    _assert_status_and_conflicts_list_name(repo, [])
    # A restart inside a nested link gets past the refusal, a bug tracked apart from this test.
    if not outer:
        with pytest.raises(NotSupportedError):
            repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    repo.commit("Merge feature-branch")
    assert parse_status_json(repo.status(json=True)) == []
    repo.push()

    assert_pinned_at_linked_main(repo, source_repo)
    assert mounted_files(repo.clone(), link_path) == {"link-file.txt": "resolved\n"}


@pytest.mark.smoke
@pytest.mark.parametrize(
    "executable_on",
    [
        (),
        *(
            pytest.param(
                sides,
                marks=pytest.mark.skipif(
                    sys.platform == "win32", reason="Windows holds no executable bit"
                ),
            )
            for sides in [("feature",), ("linked main",)]
        ),
    ],
    ids=["text", "executable bit on feature", "executable bit on linked main"],
)
def test_link_added_on_branch_with_edits_that_merge_cleanly_merges_into(
    new_lore_repo, executable_on
):
    """`merge into` merges each file both sides changed in a linked repository the merged branch
    adds where its text merges cleanly, with the executable bit either side gives it, and pins
    the merge on the target. A dry run of it pushes neither repository."""
    link_path = "linked/repo"
    repo, source_repo = link_edited_on_both_sides(
        new_lore_repo,
        {"link-file.txt": LINK_FILE_EDITS, "other.txt": OTHER_FILE_EDITS},
        executable_on,
    )
    feature_files = mounted_files(repo, link_path)
    if not executable_on:
        parent_main = repo.branch_info("main").remote_latest
        linked_main = source_repo.branch_info("main").remote_latest
        repo.branch_merge_into(
            "main", message="Merge feature-branch into main", dry_run=True
        )
        assert repo.branch_info("main").remote_latest == parent_main
        assert source_repo.branch_info("main").remote_latest == linked_main

    repo.branch_merge_into("main", message="Merge feature-branch into main")

    assert mounted_files(repo, link_path) == feature_files
    source_repo.sync()
    assert source_repo.revision_info().merge, "Linked main should take a merge"
    assert mounted_files(source_repo, "") == MERGED_EDITS
    clone = repo.clone(branch="main")
    assert_pinned_at_linked_main(clone, source_repo)
    assert mounted_files(clone, link_path) == MERGED_EDITS
    assert is_executable(clone, f"{link_path}/link-file.txt") == bool(executable_on)

    repo.branch_switch("main")
    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    assert_nothing_staged(repo)
    assert mounted_files(repo, link_path) == MERGED_EDITS


@pytest.mark.smoke
@pytest.mark.parametrize(
    "sides",
    [
        {
            "link-file.txt": (
                "source\n",
                "edited on feature\n",
                "edited on linked main\n",
            )
        },
        {
            "link-file.txt": (
                b"{\\rtf1\none\ntwo\nthree\n",
                b"{\\rtf1\nfeature\ntwo\nthree\n",
                b"{\\rtf1\none\ntwo\nmain\n",
            )
        },
        {
            "link-file.txt": (
                b"{\\rtf1\none\ntwo\nthree\nfour\nfive\n",
                b"text\none\nfeature\nthree\nfour\nfive\n",
                b"text\none\ntwo\nthree\nmain\nfive\n",
            )
        },
        {
            "link-file.txt": LINK_FILE_EDITS,
            "other.txt": ("a\nb\nc\n", "feature\nb\nc\n", "main\nb\nc\n"),
        },
    ],
    ids=[
        "same line",
        "not text",
        "base not text",
        "one of two on the same line",
    ],
)
def test_link_added_on_branch_with_conflicting_edits_refuses_merge_into(
    new_lore_repo, sides
):
    """`merge into` refuses a merge whose linked repository holds a conflict it does not merge as
    text, though another merges cleanly, before pushing either."""
    repo, source_repo = link_edited_on_both_sides(new_lore_repo, sides)
    parent_main = repo.branch_info("main").remote_latest
    linked_main = source_repo.branch_info("main").remote_latest

    with pytest.raises(NotSupportedError):
        repo.branch_merge_into("main", message="Merge feature-branch into main")

    assert repo.branch_info("main").remote_latest == parent_main
    assert source_repo.branch_info("main").remote_latest == linked_main


@pytest.mark.smoke
def test_link_added_on_branch_merge_dry_run_writes_nothing(new_lore_repo):
    """A dry run of a merge bringing in a following link leaves the working tree, the staged
    state and the linked repository as they were."""
    link_path = "linked/repo"
    repo, source_repo = link_added_on_branch_and_main_moved(
        new_lore_repo, link_path, "edited on feature\n", {"main-only.txt": "main\n"}
    )
    linked_branches = sorted_by_name(remote_branch_entries(source_repo))
    linked_main = source_repo.branch_info("main").remote_latest

    repo.branch_merge_start(
        "feature-branch", message="Merge feature-branch", dry_run=True
    )

    assert not repo.path_exists(link_path)
    assert_nothing_staged(repo)
    assert sorted_by_name(remote_branch_entries(source_repo)) == linked_branches
    assert source_repo.branch_info("main").remote_latest == linked_main


@pytest.mark.smoke
@pytest.mark.parametrize("ignore_links", [False, True])
def test_link_added_on_branch_merge_abort_restores_the_working_tree(
    new_lore_repo, ignore_links
):
    """Aborting a merge stopped on a conflict inside a link the merged branch adds removes the
    link with the merge."""
    link_path = "linked/repo"
    repo, _source_repo = link_added_on_branch_and_main_moved(
        new_lore_repo,
        link_path,
        "edited on feature\n",
        {"link-file.txt": "edited on linked main\n"},
    )
    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    assert_conflict_marked(repo, f"{link_path}/link-file.txt")

    repo.branch_merge_abort(ignore_links=ignore_links)

    assert registered_links(repo) == {}
    assert not repo.path_exists(link_path)
    assert_nothing_staged(repo)


@pytest.mark.smoke
def test_link_added_on_branch_merge_abort_of_the_link_lands_it_on_linked_main(
    new_lore_repo,
):
    """Aborting only the merge of a link the merged branch adds leaves the link at the latest of
    the linked repository's own branch, which the merge was staged on."""
    link_path = "linked/repo"
    repo, source_repo = link_added_on_branch_and_main_moved(
        new_lore_repo,
        link_path,
        "edited on feature\n",
        {"link-file.txt": "edited on linked main\n"},
    )
    repo.branch_merge_start("feature-branch", message="Merge feature-branch")

    repo.branch_merge_abort(link=link_path)

    assert mounted_files(repo, link_path) == {
        "link-file.txt": "edited on linked main\n"
    }
    assert_pinned_at_linked_main(repo, source_repo)


@pytest.mark.smoke
@pytest.mark.parametrize("merge_into", [False, True])
def test_link_remount_on_branch_merge(new_lore_repo, merge_into):
    """A remount made on a branch lands on main through `branch merge start` and `into`."""
    link_path = "linked/repo"
    repo, _source_repo = make_parent_with_remount(
        new_lore_repo,
        {"first/first.txt": "first\n", "second/second.txt": "second\n"},
        "first",
        "second",
        link_path,
    )

    if merge_into:
        repo.branch_merge_into("main", message="Merge feature-branch into main")
        repo.branch_switch("main")
    else:
        repo.branch_switch("main")
        repo.branch_merge_start("feature-branch", message="Merge feature-branch")
        repo.push()

    assert_mount_exposes(repo, link_path, "second", ["second.txt"])
    assert_mount_exposes(repo.clone(), link_path, "second", ["second.txt"])


@pytest.mark.smoke
def test_link_remount_with_content_change_on_branch_merge_start(new_lore_repo):
    """A remount lands even where the link's own merge owns the pin.

    Committing inside the link makes it eligible for `merge_repository`, which settles the pin
    before the parent's link rows are compared. The remount has to reach the parent anyway.
    """
    link_path = "linked/repo"
    repo, _source_repo = make_parent_with_remount(
        new_lore_repo,
        {"first/first.txt": "first\n", "second/second.txt": "second\n"},
        "first",
        "second",
        link_path,
    )

    repo.write_commit_push(
        "Edit inside the link on feature branch",
        {f"{link_path}/second.txt": "edited through the remounted subtree\n"},
    )

    repo.branch_switch("main")
    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    repo.push()

    assert_mount_source(repo, link_path, "second")
    assert_mount_exposes(repo.clone(), link_path, "second", ["second.txt"])


@pytest.mark.smoke
def test_status_lists_a_conflict_staged_for_deletion_inside_an_added_link_as_a_delete(
    new_lore_repo,
):
    """A file in conflict inside a link the merge adds, deleted and staged since, is listed as
    a deletion still unresolved."""
    link_path = "linked/repo"
    repo, _source_repo = link_added_on_branch_and_main_moved(
        new_lore_repo,
        link_path,
        "edited on feature\n",
        {"link-file.txt": "edited on linked main\n"},
    )
    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    conflicted = f"{link_path}/link-file.txt"
    os.remove(os.path.join(repo.path, conflicted))
    repo.stage([conflicted])

    [entry] = [
        entry
        for entry in parse_status_json(repo.status(json=True))
        if entry["path"] == conflicted
    ]
    assert entry["action"] == "delete" and entry["flagConflictUnresolved"], f"Got: {entry}"


@pytest.mark.smoke
@pytest.mark.parametrize("link_scoped", [False, True])
def test_link_remount_with_content_change_undone_by_branch_merge_abort(
    new_lore_repo, link_scoped
):
    """Aborting a merge that remounted a link returns it to the mount it had before.

    The remount targets a subtree the merged link content introduces, which the pin the abort
    returns to does not hold, so the mount has to return with the pin.
    """
    link_path = "linked/repo"
    repo, _source_repo = make_parent_with_remount(
        new_lore_repo,
        {"first/a.txt": "a\n"},
        "/",
        "second",
        link_path,
        link_changes={"second/b.txt": "b\n"},
    )

    repo.branch_switch("main")
    repo.write_commit_push(
        "Change inside the link on main", {f"{link_path}/first/x.txt": "x\n"}
    )
    repo.branch_merge_start("feature-branch", no_commit=True)
    assert_mount_exposes(repo, link_path, "second", ["b.txt"])

    repo.branch_merge_abort(link=link_path if link_scoped else None)

    assert_mount_exposes(repo, link_path, "/", ["first"])
    assert repo.file_exists(f"{link_path}/first/x.txt"), (
        "the abort should restore main's link content"
    )
    assert unstaged_entries(repo) == [], "the working tree should match the mount"


@pytest.mark.smoke
def test_link_add_on_branch_merge_start_preserves_link_flags(new_lore_repo):
    """A merged-in fixed link keeps its `DisableAutoFollow` flag and branch."""
    link_path = "linked/fixed"
    repo, source_repo = link_added_on_feature_branch(
        new_lore_repo, link_path, disable_branching=True
    )

    repo.branch_switch("main")
    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    repo.push()

    assert link_flags(repo, link_path) == DISABLE_AUTO_FOLLOW, (
        "Merged link should keep the DisableAutoFollow flag"
    )
    assert_link_on_branch(repo, link_path, source_repo, "main")


@pytest.mark.smoke
def test_link_remove_on_branch_merge_start(new_lore_repo):
    """A link removed on a branch is gone from the registry after merging."""
    link_path = "linked/repo"
    repo, source_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"link-file.txt": "link source content\n"},
        {"main-file.txt": "initial content\n"},
    )

    repo.branch_create("feature-branch")
    remove_link(repo, link_path)

    repo.branch_switch("main")
    assert repo.file_exists(f"{link_path}/link-file.txt"), (
        "Linked content should still be on main before the merge"
    )

    repo.branch_merge_start("feature-branch", message="Merge link removal")
    repo.push()

    assert_crr_clean(
        repo,
        expected_files_present=["main-file.txt"],
        expected_files_absent=[f"{link_path}/link-file.txt"],
        expected_links={},
    )


@pytest.mark.smoke
def test_link_pin_update_on_branch_merge_start(new_lore_repo):
    """A pin-only `link update` on a branch survives `branch merge start`."""
    link_path = "linked/repo"
    repo, source_repo, pin_base = fixed_link_pinned_on_main(new_lore_repo, link_path)
    linked_file = f"{link_path}/link-file.txt"

    repo.branch_create("feature-branch")
    update_link(repo, link_path)

    pin_feature = link_pin(repo, source_repo.get_id())
    assert pin_feature != pin_base, "link update should have moved the pin"

    repo.branch_switch("main")
    assert link_pin(repo, source_repo.get_id()) == pin_base, (
        "Main should still hold the original pin before the merge"
    )

    repo.branch_merge_start("feature-branch", message="Merge link pin update")
    repo.push()

    assert link_pin(repo, source_repo.get_id()) == pin_feature, (
        "Merge should carry the pin the merged branch moved"
    )
    assert "revision two" in read_text(repo, linked_file), (
        "Mount path should hold the content of the newly pinned revision"
    )

    assert_crr_clean(
        repo,
        expected_files_present=["main-file.txt", linked_file],
        expected_files_absent=[],
        expected_links={link_path: source_repo.get_id()},
    )


@pytest.mark.smoke
@pytest.mark.parametrize("remount_too", [False, True])
def test_link_pin_move_on_a_subtree_link_merges_into_the_registry(
    new_lore_repo, remount_too
):
    """A subtree link's pin move reaches the registry before the merge commits.

    Covers the folder being renumbered at the new pin, and the move remounting the link as well.
    """
    link_path = "linked/repo"
    source_repo, pin_one, pin_two = make_repo_renumbering_folder(new_lore_repo)
    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})
    add_a_link(repo, source_repo, "sub", link_path=link_path, pin=pin_one)

    repo.branch_create("feature-branch")
    if remount_too:
        remount(repo, link_path, source_repo.get_id(), "other", pin=pin_two)
    else:
        update_link(repo, link_path, pin=pin_two)

    repo.branch_switch("main")
    repo.write_commit_push("Change on main", {"main-only.txt": "main\n"})
    repo.branch_merge_start("feature-branch", no_commit=True)

    assert link_pin(repo, source_repo.get_id()) == pin_two, (
        "The merge should stage the pin the merged branch moved"
    )
    if remount_too:
        assert_mount_exposes(repo, link_path, "other", ["z.txt"])
    else:
        assert_mount_exposes(repo, link_path, "sub", ["a.txt"])
        assert read_text(repo, f"{link_path}/a.txt") == "two\n", (
            "The mount should hold the newly pinned revision"
        )


@pytest.mark.smoke
def test_link_pin_update_on_branch_merge_into(new_lore_repo):
    """A pin-only update reaches main through `branch merge into`.

    The link's own files must stay in the linked repository: realizing them into
    the parent tree overwrites the link node's child pointer and drops the
    linked content out of the parent's tree.
    """
    link_path = "linked/repo"
    repo, source_repo, _pin_base = fixed_link_pinned_on_main(new_lore_repo, link_path)
    linked_file = f"{link_path}/link-file.txt"

    repo.branch_create("feature-branch")
    update_link(repo, link_path)
    pin_feature = link_pin(repo, source_repo.get_id())

    repo.branch_merge_into("main", message="Merge link pin update into main")
    repo.branch_switch("main")

    assert link_pin(repo, source_repo.get_id()) == pin_feature, (
        "merge into should carry the pin onto the target branch"
    )

    sources = [
        entry["sourcePath"]
        for entry in link_entries(repo)
        if entry["link"] == source_repo.get_id()
    ]
    assert sources == ["/"], (
        f"Merged link should still mount the linked repository root, mounts {sources}"
    )

    assert "revision two" in read_text(repo, linked_file), (
        "Mount path should hold the content of the newly pinned revision"
    )

    # A fresh clone proves the linked content is reachable through the link node
    # in the committed tree rather than only present on this working copy.
    clone = repo.clone()
    assert "revision two" in read_text(clone, linked_file), (
        "Fresh clone should realize the newly pinned linked content"
    )


@pytest.mark.smoke
def test_link_autofollow_pin_not_carried_by_merge_into(new_lore_repo):
    """`merge into` leaves an auto-following link's pin on the target branch.

    Such a pin points into the branch of the linked repository that mirrors the
    parent branch, so writing it onto another parent branch leaves the parent
    pinned off the mirror its row resolves to, and the next commit into the link
    builds on the wrong mirror and fails to push.
    """
    link_path = "linked/repo"
    repo, source_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"link-file.txt": "link source content\n"},
        {"main-file.txt": "initial content\n"},
    )
    pin_main = link_pin(repo, source_repo.get_id())

    # Advance the link through the mount path, which moves its pin onto the
    # linked repository's mirror of the feature branch.
    repo.branch_create("feature-branch")
    repo.write_commit_push(
        "Add a file inside the link on feature branch",
        {f"{link_path}/feature-file.txt": "feature content\n"},
    )
    assert link_pin(repo, source_repo.get_id()) != pin_main, (
        "Committing into the link should have moved its pin on the feature branch"
    )

    repo.branch_merge_into("main", message="Merge feature branch into main")
    repo.branch_switch("main")

    assert link_pin(repo, source_repo.get_id()) == pin_main, (
        "merge into should not move an auto-following link's pin across branches"
    )

    # The link stays usable on the target branch: its pin is still on main's own
    # mirror, so committing into it and pushing succeed.
    repo.write_files(
        {f"{link_path}/link-file.txt": "changed on main after merge into\n"}
    )
    repo.stage(scan=True)
    repo.commit("Change inside the link on main")
    repo.push()
    source_repo.sync()
    assert (
        read_text(source_repo, "link-file.txt") == "changed on main after merge into\n"
    )


_REVISION_TWO_CONTENT = "link source revision two\n"
_REVISION_THREE_CONTENT = "link source revision three\n"


@pytest.mark.smoke
def test_link_pin_conflict_resolve_theirs_takes_merged_branch_pin(new_lore_repo):
    """A divergent link pin holds the merge open until `theirs` settles it.

    The merge names the row, on a dry run too, the commit before the resolve is
    refused, and the one after it carries the merged branch's pin and nothing more,
    which a clone reads and realizes.
    """
    link_path = "linked/repo"
    repo, source_repo, _revision_two, revision_three = diverge_link_pins(
        new_lore_repo, link_path
    )

    output = repo.branch_merge_start(
        "feature-branch", message="Merge divergent link pins", dry_run=True
    )
    assert f"Link conflict: {link_path}" in output, (
        f"A dry run should name the divergent row - Got:\n{output}"
    )

    output = repo.branch_merge_start(
        "feature-branch", message="Merge divergent link pins"
    )
    assert f"Link conflict: {link_path}" in output, (
        f"The merge should name the divergent row - Got:\n{output}"
    )

    with pytest.raises(UnresolvedConflictError):
        repo.commit("Commit with the link pin still in conflict")

    output = repo.branch_merge_resolve_theirs(link_path)
    assert f"{link_path} (theirs)" in output, (
        f"The resolve should report the side it settled the row to - Got:\n{output}"
    )
    assert read_text(repo, f"{link_path}/link-file.txt") == _REVISION_THREE_CONTENT, (
        "Resolving theirs should realize the merged branch's revision at the mount"
    )

    repo.commit("Merge divergent link pins")
    assert_nothing_staged(repo, "the merge must commit")
    assert link_pin(repo, source_repo.get_id()) == revision_three, (
        "The committed pin should be the revision the merged branch held"
    )
    repo.push()

    clone = repo.clone()
    assert link_pin(clone, source_repo.get_id()) == revision_three, (
        "A clone should read the resolved pin from the pushed revision"
    )
    assert read_text(clone, f"{link_path}/link-file.txt") == _REVISION_THREE_CONTENT, (
        "A clone should realize the resolved revision at the mount"
    )
    assert "No conflicts" in clone.branch_merge_conflicts_list(), (
        "A clone should find no merge state in the revision"
    )


@pytest.mark.smoke
def test_link_pin_conflict_is_not_read_as_an_already_merged_link(new_lore_repo):
    """A recorded pin conflict is outstanding work, not a link a prior pass merged.

    `--ignore-links` records the divergent row and leaves the merge open. A
    following `merge start` has to report that merge rather than read the row as
    a link it already merged and skip it.
    """
    link_path = "linked/repo"
    repo, source_repo, revision_two, _revision_three = diverge_link_pins(
        new_lore_repo, link_path
    )

    repo.branch_merge_start(
        "feature-branch", message="Merge divergent link pins", ignore_links=True
    )

    output = repo.branch_merge_start(
        "feature-branch", message="Merge again", check=False
    )
    assert "already in progress" in output, (
        f"A second merge start should report the open merge - Got:\n{output}"
    )

    repo.branch_merge_resolve_mine(link_path)
    repo.commit("Merge divergent link pins")
    assert_nothing_staged(repo, "the merge must commit")
    assert link_pin(repo, source_repo.get_id()) == revision_two, (
        "The committed pin should be the row this branch held"
    )


@pytest.mark.smoke
def test_merge_conflicts_list_names_a_branch_change(new_lore_repo):
    """Sides tracking different branches of the linked repository read as that."""
    repo = _diverge_link_branches(new_lore_repo, "linked/repo")

    repo.branch_merge_start("feature-branch", message="Merge divergent link rows")
    output = repo.branch_merge_conflicts_list()

    assert "branch change" in output, (
        f"The kind should name the branch change - Got:\n{output}"
    )
    assert "Branch: other" in output, (
        f"The branch the merged side tracks should be listed - Got:\n{output}"
    )
    assert "Branch: main" in output, (
        f"The branch this side tracks should be listed - Got:\n{output}"
    )


def _diverge_link_branches(new_lore_repo, link_path: str) -> Lore:
    """Feature branch tracks another branch of the linked repository, main pins a revision."""
    repo, source_repo, _pin_base = fixed_link_pinned_on_main(new_lore_repo, link_path)
    revision_two = source_repo.branch_info().local_latest

    source_repo.branch_create("other")
    source_repo.write_commit_push(
        "Source revision on another branch",
        {"link-file.txt": "link source on another branch\n"},
    )

    repo.branch_create("feature-branch")
    update_link(repo, link_path, pin="other@LATEST")

    repo.branch_switch("main")
    update_link(repo, link_path, pin=f"{revision_two}")
    return repo


@pytest.mark.smoke
def test_merge_conflicts_list_follows_file_and_link_conflicts_until_settled(
    new_lore_repo,
):
    """`merge conflicts list` describes each conflict until a resolve settles it.

    The file conflict stays listed while the link row is settled through the
    folder holding its mount, so the row leaving the list is that resolve landing
    rather than a walk that found nothing. Plain `merge resolve` keeps the side a
    row was settled to, and a row can be settled again the other way.
    """
    link_path = "linked/repo"
    repo, source_repo, revision_two, revision_three = diverge_link_pins(
        new_lore_repo, link_path
    )

    repo.branch_switch("feature-branch")
    repo.write_commit_push("Feature edits shared.txt", {"shared.txt": "feature\n"})

    repo.branch_switch("main")
    repo.write_commit_push("Main edits shared.txt", {"shared.txt": "main\n"})

    repo.branch_merge_start(
        "feature-branch", message="Merge divergent link pins", no_commit=True
    )

    output = repo.branch_merge_conflicts_list()
    assert "shared.txt" in output, (
        f"The conflicted file should be listed - Got:\n{output}"
    )
    assert f"Link conflict: {link_path} (revision divergence)" in output, (
        f"The link row should be listed with its kind - Got:\n{output}"
    )
    assert revision_two in output and revision_three in output, (
        f"Both sides' revisions should be listed - Got:\n{output}"
    )
    assert "Second source revision" in output and "Third source revision" in output, (
        f"The message of the revision each side pins should be listed - Got:\n{output}"
    )

    events = [
        json.loads(line)
        for line in repo.branch_merge_conflicts_list(json=True).strip().splitlines()
    ]
    assert [
        event["data"]["linkPath"]
        for event in events
        if event["tagName"] == "branchMergeLinkPinConflict"
    ] == [link_path], f"JSON output should carry the link row alone - Got:\n{events}"

    output = repo.branch_merge_resolve_theirs("linked")
    assert f"{link_path} (theirs)" in output, (
        f"A folder holding the mount should settle its row - Got:\n{output}"
    )

    output = repo.branch_merge_conflicts_list()
    assert "shared.txt" in output, (
        f"The file still needing a side should stay listed - Got:\n{output}"
    )
    assert link_path not in output, (
        f"The settled link row should have left the list - Got:\n{output}"
    )

    repo.write_files({"shared.txt": "resolved by hand\n"})
    repo.branch_merge_resolve(["shared.txt", link_path])
    assert read_text(repo, f"{link_path}/link-file.txt") == _REVISION_THREE_CONTENT, (
        "A plain resolve should keep the side the row was settled to"
    )

    output = repo.branch_merge_resolve_mine(link_path)
    assert f"{link_path} (mine)" in output, (
        f"The resolve should report the side it settled the row to - Got:\n{output}"
    )
    assert read_text(repo, f"{link_path}/link-file.txt") == _REVISION_TWO_CONTENT, (
        "Settling again should realize this branch's revision at the mount"
    )

    repo.commit("Merge divergent link pins")
    assert_nothing_staged(repo, "the merge must commit")
    assert link_pin(repo, source_repo.get_id()) == revision_two, (
        "The committed pin should be the one the last resolve chose"
    )
    assert read_text(repo, "shared.txt") == "resolved by hand\n", (
        "The file should keep the content the resolve settled on"
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("fixed", "flags"),
    [(True, DISABLE_AUTO_FOLLOW), (False, 0)],
    ids=["fixed", "unfixed"],
)
def test_link_row_flags_travel_with_a_one_sided_merge(new_lore_repo, fixed, flags):
    """A row only the merged branch changed lands with its flags, not just its pin,
    whether the merged branch made the link fixed or following."""
    link_path = "linked/repo"
    repo, source_repo, revision_two = link_readded_fixed_on_feature(
        new_lore_repo, link_path, fixed
    )

    repo.branch_merge_start(
        "feature-branch", message="Merge the re-added link", non_interactive=True
    )

    assert link_pin(repo, source_repo.get_id()) == revision_two, (
        "The merge should carry the merged branch's pin"
    )
    assert link_flags(repo, link_path) == flags, (
        "The merge should carry the merged branch's flags with its pin"
    )


@pytest.mark.smoke
def test_link_conflict_abort_of_one_link_keeps_the_others(new_lore_repo):
    """Aborting one link of a merge restores that link and leaves the other rows to settle."""
    paths = ("linked/first", "linked/second")
    repo, link_repos = make_parent_with_links(
        new_lore_repo,
        {path: {"file.txt": "one\n"} for path in paths},
        {"main-file.txt": "main\n"},
        disable_branching=True,
    )
    sources = dict(zip(paths, link_repos))
    pins = {
        path: (
            push_revision(source, "Second revision", {"file.txt": "two\n"}),
            push_revision(source, "Third revision", {"file.txt": "three\n"}),
        )
        for path, source in sources.items()
    }

    repo.branch_create("feature-branch")
    for path, (_two, three) in pins.items():
        repo.link_update(path, pin=three)
    repo.commit("Pin the links to their third revisions")
    repo.push()
    repo.branch_switch("main")
    for path, (two, _three) in pins.items():
        repo.link_update(path, pin=two)
    repo.commit("Pin the links to their second revisions")
    repo.push()
    repo.branch_merge_start("feature-branch", message="Merge feature-branch")

    repo.branch_merge_abort(link="linked/first")

    assert (
        link_pin(repo, sources["linked/first"].get_id()) == pins["linked/first"][0]
    ), "Aborting the first link should restore the row this branch held"
    listed = repo.branch_merge_conflicts_list()
    assert "Link conflict: linked/second" in listed, (
        f"The other link's row should stay listed - Got:\n{listed}"
    )
    with pytest.raises(UnresolvedConflictError):
        repo.commit("Merge feature-branch")

    repo.branch_merge_resolve_theirs("linked/second")
    repo.commit("Merge feature-branch")
    assert_nothing_staged(repo, "the merge must commit")
    assert (
        link_pin(repo, sources["linked/second"].get_id()) == pins["linked/second"][1]
    ), "The committed row should be the one the merged branch held"


@pytest.mark.smoke
@pytest.mark.parametrize("link_only", [False, True], ids=["merge", "link"])
@pytest.mark.parametrize(
    ("mount", "view", "kept"),
    [
        ("linked/repo", ["/linked/repo/"], []),
        (
            "linked/repo",
            ["/linked/repo/conflicted.txt"],
            ["linked/repo", "linked/repo/sibling.txt"],
        ),
        (
            "linked/repo",
            ["/linked/repo/", "!/linked/repo/sibling.txt"],
            ["linked/repo", "linked/repo/sibling.txt"],
        ),
        (
            "linked/repo/inner",
            ["/linked/repo/inner/"],
            ["linked/repo", "linked/repo/outer.txt"],
        ),
    ],
    ids=["mount", "file", "reinclude", "nested-mount"],
)
def test_link_conflict_abort_keeps_to_the_view(
    new_lore_repo, scratch_dir, mount, view, kept, link_only
):
    """Aborting a merge, or only its link's merge, that conflicts inside a link restores the
    files of the link the view keeps and the pin, and writes none the view excludes, as the
    merge start did, leaving nothing staged and the merge ended. Widening the view then realizes
    the pre-merge content."""
    repo, source = parent_linking_at(new_lore_repo, mount)
    conflicted = f"{mount}/conflicted.txt"
    repo.branch_create("feature-branch")
    repo.clone(branch="main").write_commit_push("Theirs", {conflicted: "theirs\n"})
    repo.write_files({conflicted: "mine\n"})
    repo.stage([conflicted])
    repo.commit("Mine")
    pin_before = link_pin(repo, source.get_id())
    repo.sync(view=view_file(scratch_dir, "narrow", view))

    repo.branch_merge_start("main", message="Merge main", check=False)
    assert repo.unresolved_paths() == {conflicted}, (
        "the merge must conflict on the file both branches changed inside the link"
    )
    assert working_tree_files(repo, "linked", directories=True) == kept, (
        "the merge must write only what the view keeps"
    )

    repo.branch_merge_abort(link="linked/repo" if link_only else None)

    assert working_tree_files(repo, "linked", directories=True) == kept, (
        "aborting the merge must restore only what the view keeps"
    )
    assert_nothing_staged(repo, "aborting the merge must leave nothing staged")
    assert link_pin(repo, source.get_id()) == pin_before, (
        "aborting the merge must restore the link's pin"
    )
    with pytest.raises(NotInProgress):
        repo.branch_merge_abort()
    repo.sync(view=view_file(scratch_dir, "wide", []))
    fail_unless_holds(repo, conflicted, "mine\n")


@pytest.mark.smoke
def test_link_fixed_on_the_merged_branch_holds_its_row_open(new_lore_repo):
    """A link both branches changed inside, which the merged branch also made fixed, holds this
    branch's row against the merged branch's fixed row with no merge of its repository, which
    would land on the linked branch this branch follows, and abort restores the pre-merge row and
    the files inside the link."""
    link_path = "linked/repo"
    repo = make_repo(new_lore_repo, {"main-file.txt": "main\n"})
    source_repo = make_repo(
        new_lore_repo, {"link-file.txt": "one\n", "other.txt": "other\n"}
    )
    repo.link_add(link_path, source_repo.get_id(), "/")
    repo.commit("Add a following link", non_interactive=True)
    repo.push()

    def commit_inside_the_link(path, content, message):
        repo.write_files({f"{link_path}/{path}": content})
        repo.stage(scan=True)
        repo.commit(message, non_interactive=True)
        repo.push()

    repo.branch_create("feature-branch")
    commit_inside_the_link(
        "link-file.txt", "feature\n", "Feature edits inside the link"
    )
    feature_pin = link_pin(repo, source_repo.get_id())
    repo.branch_switch("main")
    commit_inside_the_link("other.txt", "main\n", "Main edits inside the link")
    repo.link_remove(link_path)
    repo.commit("Remove the link", non_interactive=True)
    repo.push()
    repo.link_add(link_path, source_repo.get_id(), "/", disable_branching=True)
    repo.commit("Add the link back fixed", non_interactive=True)
    repo.push()
    main_pin = link_pin(repo, source_repo.get_id())

    repo.branch_switch("feature-branch")
    output = repo.branch_merge_start("main", message="Merge main", non_interactive=True)
    assert f"Link conflict: {link_path}" in output, (
        f"The merge should hold the row open - Got:\n{output}"
    )

    repo.branch_merge_resolve_theirs(link_path)
    assert link_flags(repo, link_path) == DISABLE_AUTO_FOLLOW
    assert link_pin(repo, source_repo.get_id()) == main_pin, (
        "Theirs should be the merged branch's row with its own pin"
    )

    repo.branch_merge_abort()
    assert link_flags(repo, link_path) == 0
    assert link_pin(repo, source_repo.get_id()) == feature_pin, (
        "Abort should restore the row this branch held"
    )
    assert mounted_files(repo, link_path) == {
        "link-file.txt": "feature\n",
        "other.txt": "other\n",
    }


@pytest.mark.smoke
def test_link_pin_conflict_resolve_keeps_work_staged_in_the_link(new_lore_repo):
    """Work staged inside a divergent link during the merge is this branch's side: settling to
    mine keeps it, and taking theirs is refused rather than discard it."""
    link_path = "linked/repo"
    repo, _source_repo, _revision_two, _revision_three = diverge_link_pins(
        new_lore_repo, link_path
    )
    repo.branch_merge_start("feature-branch", message="Merge divergent link pins")

    repo.write_files({f"{link_path}/link-file.txt": "staged during the merge\n"})
    repo.stage(f"{link_path}/link-file.txt")

    repo.branch_merge_resolve()
    assert (
        read_text(repo, f"{link_path}/link-file.txt") == "staged during the merge\n"
    ), "Settling to mine should keep the work staged inside the link"
    with pytest.raises(ImproperArgumentsError):
        repo.branch_merge_resolve_theirs(link_path)
    assert (
        read_text(repo, f"{link_path}/link-file.txt") == "staged during the merge\n"
    ), "A refused resolve should leave the work staged inside the link"


@pytest.mark.smoke
def test_link_remount_kept_where_the_merged_pin_lacks_it_is_a_conflict(new_lore_repo):
    """This branch remounting a link the merged branch repinned to a revision without that folder
    holds the merge open, and theirs takes the merged branch's row whole."""
    link_path = "linked/repo"
    source_repo = make_repo(new_lore_repo, {"first/a.txt": "a\n", "top.txt": "top\n"})
    pin_with_folder = source_repo.branch_info().local_latest
    delete_commit_push(source_repo, "first")
    pin_without_folder = source_repo.branch_info().local_latest

    repo = make_repo(new_lore_repo, {"main-file.txt": "main\n"})
    add_a_link(
        repo,
        source_repo,
        link_path=link_path,
        disable_branching=True,
        pin=pin_with_folder,
    )

    repo.branch_create("feature-branch")
    update_link(repo, link_path, pin=pin_without_folder)

    repo.branch_switch("main")
    repo.link_remove(link_path)
    repo.commit("Remove the link")
    repo.link_add(
        link_path,
        source_repo.get_id(),
        "first",
        disable_branching=True,
        pin=pin_with_folder,
    )
    repo.commit("Mount first/")
    repo.push()

    output = repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    assert f"Link conflict: {link_path} (mount change)" in output, (
        f"The merge should hold the row open - Got:\n{output}"
    )

    repo.branch_merge_resolve_theirs(link_path)
    assert link_pin(repo, source_repo.get_id()) == pin_without_folder
    assert_mount_exposes(repo, link_path, "/", ["top.txt"])


@pytest.mark.smoke
def test_link_pin_conflict_stays_unsettled_when_the_resolve_is_refused(new_lore_repo):
    """A resolve naming a divergent row and a conflict it refuses to settle settles neither."""
    repo = make_repo(
        new_lore_repo, {"main-file.txt": "main\n", "shared/a.txt": "a original\n"}
    )
    source_repo = make_repo(new_lore_repo, {"link-file.txt": "one\n"})
    folder_repo = make_repo(new_lore_repo, {"a.txt": "a original\n"})
    add_a_link(repo, source_repo, link_path="linked/repo", disable_branching=True)
    revision_two = push_revision(
        source_repo, "Second source revision", {"link-file.txt": "two\n"}
    )
    revision_three = push_revision(
        source_repo, "Third source revision", {"link-file.txt": "three\n"}
    )

    repo.branch_create("feature-branch")
    repo.link_update("linked/repo", pin=revision_three)
    repo.rmtree("shared")
    repo.stage("shared", scan=True)
    repo.link_add("shared", folder_repo.get_id(), "/", disable_branching=True)
    repo.commit("Repin the link and replace shared/ with a link")
    repo.push()

    repo.branch_switch("main")
    repo.link_update("linked/repo", pin=revision_two)
    repo.write_commit_push("Repin the link and change shared/", {"shared/a.txt": "a\n"})
    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    repo.write_files({"shared/a.txt": "a edited\n"})

    with pytest.raises(LocalChanges):
        repo.branch_merge_resolve_theirs(["linked/repo", "shared"])

    listed = repo.branch_merge_conflicts_list()
    assert "Link conflict: linked/repo" in listed, (
        f"The row a refused resolve named should stay listed - Got:\n{listed}"
    )
    assert link_pin(repo, source_repo.get_id()) == revision_two, (
        "A refused resolve should leave the row this branch holds"
    )
    assert repo.unresolved_paths() == {"shared", "linked/repo"}
    assert read_text(repo, "shared/a.txt") == "a edited\n", (
        "the edit must stay in the working tree"
    )


@pytest.mark.smoke
def test_link_pin_conflict_follows_a_branch_created_while_the_merge_is_open(
    new_lore_repo,
):
    """A branch created during the merge moves its divergent rows onto it, as it moves the
    links themselves, so the row a resolve writes back follows the new branch."""
    link_path = "linked/repo"
    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})
    source_repo = make_repo(new_lore_repo, {"link-file.txt": "one\n"})
    repo.link_add(link_path, source_repo.get_id(), "/")
    repo.commit("Add a following link", non_interactive=True)
    repo.push()
    source_repo.branch_create("other")
    revision_two = push_revision(
        source_repo, "Second source revision", {"link-file.txt": "two\n"}
    )
    source_repo.write_commit_push("Third source revision", {"link-file.txt": "three\n"})

    repo.branch_create("feature-branch")
    repo.link_update(link_path, pin=source_repo.branch_info().local_latest)
    repo.commit("Pin the link to the other branch's latest", non_interactive=True)
    repo.push()
    repo.branch_switch("main")
    repo.link_update(link_path, pin=revision_two)
    repo.commit("Pin the link to an earlier revision", non_interactive=True)
    repo.push()
    repo.branch_merge_start(
        "feature-branch", message="Merge divergent link pins", non_interactive=True
    )

    repo.branch_create("followed")
    repo.branch_merge_resolve_mine(link_path)
    repo.commit("Merge divergent link pins", non_interactive=True)
    assert_nothing_staged(repo, "the merge must commit")

    assert_link_on_branch(repo, link_path, source_repo, "followed")
    assert link_pin(repo, source_repo.get_id()) == revision_two, (
        "The settled row should keep the pin this branch held"
    )


@pytest.mark.smoke
def test_link_pin_conflict_creates_the_branch_for_a_merged_in_link(new_lore_repo):
    """A merge held open by a divergent pin still brings in the links the merged branch adds,
    with the branch they follow created in their own repository."""
    repo, _source_repo, _revision_two, _revision_three = diverge_link_pins(
        new_lore_repo, "linked/repo"
    )
    other_repo = make_repo(new_lore_repo, {"other.txt": "other\n"})
    add_a_link(repo, other_repo, link_path="linked/other")

    repo.branch_switch("feature-branch")
    repo.branch_merge_start("main", message="Merge divergent link pins")

    listed = repo.branch_merge_conflicts_list()
    assert "Link conflict: linked/repo" in listed, (
        f"The divergent row should be listed - Got:\n{listed}"
    )
    branches = remote_branch_names(other_repo)
    assert branches == ["feature-branch", "main"], (
        f"The merged-in link should follow a branch of its own.\nGot: {branches}"
    )


def _diverge_link_flags(new_lore_repo, link_path: str) -> Lore:
    """Both branches pin the same revision, fixed on feature branch and following on main."""
    repo, _source_repo, revision_two = link_readded_fixed_on_feature(
        new_lore_repo, link_path
    )
    repo.link_update(link_path, pin=revision_two)
    repo.commit("Pin the link to the same revision", non_interactive=True)
    repo.push()
    return repo


@pytest.mark.smoke
def test_link_pin_conflict_resolve_writes_the_chosen_rows_flags(new_lore_repo):
    """Rows pinning the same revision but carrying different flags are a conflict,
    and settling it writes the flags of the side chosen.
    """
    link_path = "linked/repo"
    repo = _diverge_link_flags(new_lore_repo, link_path)

    output = repo.branch_merge_start(
        "feature-branch", message="Merge divergent link rows", non_interactive=True
    )
    assert f"Link conflict: {link_path} (flag change)" in output, (
        f"The merge should name the flag change - Got:\n{output}"
    )

    repo.branch_merge_resolve_mine(link_path)
    assert link_flags(repo, link_path) == 0, (
        "Resolving mine should keep this branch's flags"
    )

    repo.branch_merge_resolve_theirs(link_path)
    assert link_flags(repo, link_path) == DISABLE_AUTO_FOLLOW, (
        "Resolving theirs should write the merged branch's flags"
    )

    repo.commit("Merge divergent link rows", non_interactive=True)
    assert_nothing_staged(repo, "the merge must commit")
    repo.push()
    assert link_flags(repo.clone(), link_path) == DISABLE_AUTO_FOLLOW, (
        "The committed row should carry the flags of the side chosen"
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("abort_options", "kept"),
    [
        ({}, "mine"),
        ({"link": "linked/repo"}, "mine"),
        ({"ignore_links": True}, "theirs"),
    ],
    ids=["abort", "abort-link", "abort-ignore-links"],
)
def test_link_pin_conflict_abort_restores_the_whole_row(
    new_lore_repo, abort_options, kept
):
    """Abort after a resolve realized the other side puts this branch's row back whole:
    its pin, its flags and the content at the mount.

    `--ignore-links` keeps the link rows the merge produced, so it keeps the side chosen.
    """
    link_path = "linked/repo"
    repo, source_repo, revision_two = link_readded_fixed_on_feature(
        new_lore_repo, link_path
    )
    revision_three = push_revision(
        source_repo, "Third source revision", {"link-file.txt": "three\n"}
    )
    repo.link_update(link_path, pin=revision_three)
    repo.commit("Pin the link to a newer revision", non_interactive=True)
    repo.push()

    repo.branch_merge_start(
        "feature-branch", message="Merge divergent link rows", non_interactive=True
    )
    repo.branch_merge_resolve_theirs(link_path)
    repo.branch_merge_abort(**abort_options)

    flags, pin, content = {
        "mine": (0, revision_three, "three\n"),
        "theirs": (DISABLE_AUTO_FOLLOW, revision_two, "two\n"),
    }[kept]
    assert link_flags(repo, link_path) == flags
    assert link_pin(repo, source_repo.get_id()) == pin
    assert read_text(repo, f"{link_path}/link-file.txt") == content


@pytest.mark.smoke
def test_link_pin_update_merge_ignore_links_keeps_pin(new_lore_repo):
    """`--ignore-links` leaves a one-sided pin move where the target has it.

    Carrying the row would have to realize the linked content at the mount,
    which is the link content work this flag suppresses.
    """
    link_path = "linked/repo"
    repo, source_repo, pin_base = fixed_link_pinned_on_main(new_lore_repo, link_path)

    repo.branch_create("feature-branch")
    repo.link_update(link_path)
    repo.write_files({"feature-file.txt": "feature content\n"})
    repo.stage(scan=True)
    repo.commit("Move link pin and add a file on feature branch")
    repo.push()

    repo.branch_switch("main")
    repo.branch_merge_start(
        "feature-branch", message="Merge without links", ignore_links=True
    )
    repo.push()

    assert repo.file_exists("feature-file.txt"), (
        "Parent changes should still merge with --ignore-links"
    )
    assert link_pin(repo, source_repo.get_id()) == pin_base, (
        "--ignore-links should not move the link pin"
    )


@pytest.mark.smoke
def test_link_remount_on_the_target_survives_a_merged_pin_move(new_lore_repo):
    """The target's own remount stays when the merged branch only moved the pin."""
    link_path = "linked/repo"
    source_repo = make_repo(
        new_lore_repo, {"first/a.txt": "a\n", "second/b.txt": "b\n"}
    )
    pin_one = source_repo.branch_info().local_latest
    pin_two = push_revision(source_repo, "Second revision", {"second/c.txt": "c\n"})
    repo = make_repo(new_lore_repo, {"main-file.txt": "initial content\n"})
    add_a_link(repo, source_repo, "first", link_path=link_path, pin=pin_one)

    repo.branch_create("feature-branch")
    update_link(repo, link_path, pin=pin_two)

    repo.branch_switch("main")
    remount(repo, link_path, source_repo.get_id(), "second", pin=pin_one)
    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    repo.push()

    assert link_pin(repo, source_repo.get_id()) == pin_two, (
        "The merge should carry the pin the merged branch moved"
    )
    assert_mount_exposes(repo, link_path, "second", ["b.txt", "c.txt"])


def _diverge_link_mounts(new_lore_repo, link_path: str) -> Lore:
    """Feature branch remounts the link onto `second`, main onto `first`."""
    repo, source_repo = make_parent_with_remount(
        new_lore_repo,
        {"first/a.txt": "a\n", "second/b.txt": "b\n"},
        "/",
        "second",
        link_path,
    )
    repo.branch_switch("main")
    remount(repo, link_path, source_repo.get_id(), "first")
    return repo


@pytest.mark.smoke
@pytest.mark.parametrize(
    "diverge",
    [
        lambda new_lore_repo, path: diverge_link_pins(new_lore_repo, path)[0],
        _diverge_link_branches,
        _diverge_link_flags,
        _diverge_link_mounts,
    ],
    ids=["revision", "branch", "flags", "mount"],
)
def test_status_lists_a_divergent_link_row_until_settled(new_lore_repo, diverge):
    """`status` lists a divergent link row in conflict at its mount, as `merge conflicts list`
    does, until a resolve settles it."""
    link_path = "linked/repo"
    repo = diverge(new_lore_repo, link_path)

    repo.branch_merge_start(
        "feature-branch", message="Merge divergent link rows", non_interactive=True
    )
    _assert_status_and_conflicts_list_name(repo, [link_path])
    [row] = [
        entry
        for entry in parse_status_json(repo.status("linked", json=True))
        if entry["path"] == link_path
    ]
    assert row["type"] == "link" and row["flagStaged"], f"Got: {row}"

    repo.branch_merge_resolve_theirs(link_path)
    _assert_status_and_conflicts_list_name(repo, [])
    output = repo.commit("Merge divergent link rows", non_interactive=True)
    assert "Commit succeeded" in output, f"Commit did not succeed - Got:\n{output}"


@pytest.mark.smoke
def test_link_remount_divergent_is_a_conflict_either_side_settles(new_lore_repo):
    """Both branches remounting a link holds the merge open on the mount each side chose,
    and settling it mounts the chosen side's folder.

    The mount is the one part of a link its pin cannot express, so a side that moved it is
    invisible to the pin comparison and has to be judged on its own.
    """
    link_path = "linked/repo"
    repo = _diverge_link_mounts(new_lore_repo, link_path)

    output = repo.branch_merge_start(
        "feature-branch", message="Merge divergent remounts"
    )
    assert f"Link conflict: {link_path} (mount change)" in output, (
        f"The merge should name the mount change - Got:\n{output}"
    )
    assert "Source path: first" in output and "Source path: second" in output, (
        f"Both sides' mounts should be listed - Got:\n{output}"
    )
    assert_mount_exposes(repo, link_path, "first", ["a.txt"])

    repo.branch_merge_resolve_theirs(link_path)
    assert_mount_exposes(repo, link_path, "second", ["b.txt"])

    repo.commit("Merge divergent remounts")
    repo.push()
    assert_mount_source(repo.clone(), link_path, "second")


# ---------------------------------------------------------------------------
# A link replacing a committed folder, merged in both directions.
# ---------------------------------------------------------------------------


@pytest.mark.smoke
def test_branch_diff_reports_a_link_replacing_a_folder(new_lore_repo):
    """Replacing a committed folder with a link is a type change at the mount,
    and a diff reports it in both directions of the replacement."""
    parent, _source = folder_replaced_by_a_link(new_lore_repo)

    folder_to_link = parent.branch_diff("main", source="feature")
    assert change_actions(folder_to_link, "shared") == {"A", "D"}, (
        "a folder replaced by a link must be reported as replaced, "
        f"got:\n{folder_to_link}"
    )

    parent.branch_create("restored")
    replace_link_with_folder(parent)

    link_to_folder = parent.branch_diff("feature", source="restored")
    assert change_actions(link_to_folder, "shared") == {"A", "D"}, (
        "a link replaced by a folder must be reported as replaced, "
        f"got:\n{link_to_folder}"
    )


@pytest.mark.smoke
def test_merge_outside_the_folder_keeps_a_link_replacing_it(new_lore_repo):
    """A branch that touched nothing under the folder merges cleanly into the
    branch where a link replaced it, and the mount survives with its pin."""
    parent, source = folder_replaced_by_a_link(new_lore_repo)
    pin = link_pin(parent, source.get_id())

    parent.branch_switch("main")
    parent.write_commit_push(
        "Change a file outside shared/", {"root.txt": "root changed on main\n"}
    )

    parent.branch_switch("feature")
    parent.branch_merge_start("main", message="Merge main")
    parent.push()

    assert_holds_link(parent, source, pin)
    assert "root changed on main" in read_text(parent, "root.txt"), (
        "the merge must carry the change made outside the folder"
    )
    assert_verifies(parent)

    clone = parent.clone(branch="feature")
    assert registered_links(clone) == {"shared": source.get_id()}, (
        "a fresh clone of the merged revision must hold the link"
    )
    assert clone.compare_file(source, "shared/b.txt", "b.txt"), (
        "a fresh clone must serve the linked repository's content at the mount"
    )


@pytest.mark.smoke
def test_merge_of_a_link_replaced_by_another_repository_lands_the_new_one(
    new_lore_repo,
):
    """A link re-pointed at another repository at the same path merges as that repository.

    The two repositories' subtrees share nothing, so the mount and its registry row have to be
    replaced rather than diffed.
    """
    link_path = "linked/repo"
    repo, _first = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"a.txt": "a\n"},
        {"main-file.txt": "initial content\n"},
    )
    second = make_repo(new_lore_repo, {"b.txt": "b\n"})

    repo.branch_create("feature-branch")
    remount(repo, link_path, second.get_id(), "/")

    repo.branch_switch("main")
    repo.write_commit_push("Change on main", {"main-only.txt": "main\n"})
    repo.branch_merge_start("feature-branch", message="Merge feature-branch")
    repo.push()

    assert registered_links(repo) == {link_path: second.get_id()}, (
        "The merged registry should hold only the second repository"
    )
    assert_mount_exposes(repo, link_path, "/", ["b.txt"])
    assert_mount_exposes(repo.clone(), link_path, "/", ["b.txt"])


@pytest.mark.smoke
def test_merge_of_a_link_replacing_a_folder_lands_the_link(new_lore_repo):
    """Merging the branch where a link replaced the folder into the branch that
    still holds the folder applies the replacement."""
    parent, source = folder_replaced_by_a_link(new_lore_repo)
    pin = link_pin(parent, source.get_id())

    parent.branch_switch("main")
    parent.branch_merge_start("feature", message="Merge feature")
    parent.push()

    assert_holds_link(parent, source, pin)
    assert_verifies(parent)

    clone = parent.clone(branch="main")
    assert registered_links(clone) == {"shared": source.get_id()}, (
        "a fresh clone of the merged revision must hold the link"
    )


@pytest.mark.smoke
def test_merge_of_a_folder_replacing_a_link_lands_the_folder(new_lore_repo):
    """Merging the branch where a folder replaced the link into the branch that
    still holds the link applies the replacement, where the folder holds content
    the link does not."""
    parent, _source = link_replaced_by_its_folder(new_lore_repo)
    parent.branch_switch("feature")
    parent.write_commit_push(
        "Edit the folder", {"shared/a.txt": "a edited in the folder\n"}
    )

    parent.branch_switch("main")
    parent.branch_merge_start("feature", message="Merge feature")
    parent.push()

    assert_holds_folder(
        parent, {**SHARED_FOLDER, "shared/a.txt": "a edited in the folder\n"}
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("merged_branch", "into"),
    [("main", "feature"), ("feature", "main"), ("feature", "release")],
)
def test_merge_carries_changes_inside_a_folder_into_the_link_replacing_it(
    new_lore_repo, merged_branch, into
):
    """Files changed, deleted and added inside the folder one branch replaced with a following
    link merge into the linked repository at the link, in both directions and into a branch the
    linked repository lacks: the link stays the one row at the mount, the changes are staged
    inside it where this branch holds the link, and the commit lands a revision of the linked
    repository on the link's pin holding them, on the branch merged into."""
    parent, source, folder = folder_changed_beside_its_link(
        new_lore_repo,
        on=into,
        changed_on="main" if merged_branch == "main" else into,
        change=rework_inside_the_folder,
    )
    # The link pins the linked repository's latest.
    pin = source.branch_info().local_latest

    output = parent.branch_merge_start(merged_branch, no_commit=True, json=True)

    assert conflicted_count(output) == 0, f"the merge must not conflict:\n{output}"
    assert_link_carries(parent, source, folder)
    staged = {e["path"] for e in parse_status_json(parent.status(json=True))}
    carried = (
        {"shared/a.txt", "shared/b.txt", "shared/c.txt", "shared/new/d.txt"}
        if merged_branch == "main"
        else {"shared"}
    )
    assert carried <= staged, f"the changes must be staged in the link, got {staged}"
    parent.commit(f"Merge {merged_branch}")
    assert parent.revision_info().merge, (
        "the merge must commit a revision of two parents"
    )
    assert_merge_settled_carrying(parent, source, merged_branch, folder)
    carried_into = link_pin(parent, source.get_id())
    assert source.revision_info(carried_into, remote=True).parent == pin, (
        "the linked repository must take a revision on the link's pin"
    )
    linked = source.clone(revision=carried_into)
    assert linked.read_files() == in_the_shared_mount(folder)
    assert source.branch_info(into).remote_latest == carried_into, (
        "the commit must land the revision on the branch merged into"
    )

@pytest.mark.smoke
def test_merge_carries_folder_changes_into_the_subfolder_a_link_mounts(new_lore_repo):
    """A folder replaced with a link mounting a subfolder of the linked repository takes the
    folder's changes in that subfolder."""
    linked_files = {
        "sub/a.txt": SHARED_FOLDER["shared/a.txt"],
        "sub/b.txt": SHARED_FOLDER["shared/b.txt"],
        "outside.txt": "outside\n",
    }
    parent, source, folder = folder_changed_beside_its_link(
        new_lore_repo, on="feature", linked_files=linked_files, source_path="/sub"
    )

    parent.branch_merge_start("main", message="Merge main")

    assert_merge_settled_carrying(parent, source, "main", folder)
    linked = source.clone(revision=link_pin(parent, source.get_id()))
    assert linked.read_files() == {
        **linked_files,
        "sub/a.txt": folder["shared/a.txt"],
        "sub/c.txt": folder["shared/c.txt"],
    }, "the changes must land in the subfolder the link mounts"

@pytest.mark.smoke
@pytest.mark.parametrize("merged_branch", ["main", "feature"])
def test_merge_of_a_file_changed_in_a_folder_and_in_the_link_replacing_it_conflicts_there(
    new_lore_repo, merged_branch
):
    """Files the folder and the link that replaced it changed apart conflict inside the link,
    which a dry run reports too: text both changed with markers, a file one deleted, and a binary
    file both added, with this branch's side as mine beside each. Each resolves to mine or
    theirs, the folder's side taken from the folder, or to an edit, and the commit lands them in
    the linked repository."""
    names = ("a", "b", "c")
    in_the_link = {
        f"shared/{name}.txt": f"{name} changed in the link\n" for name in names
    } | {"shared/e.bin": "GIF89a e added in the link\n"}
    in_the_folder = {
        "shared/a.txt": "a changed on main\n",
        "shared/c.txt": "c changed on main\n",
        "shared/e.bin": "GIF89a e added on main\n",
    }
    parent, source, _ = folder_changed_beside_its_link(
        new_lore_repo,
        on="feature" if merged_branch == "main" else "main",
        in_the_link=in_the_link,
        change=lambda repo: rework_inside_the_folder(repo, in_the_folder),
    )
    mine, theirs = (
        (in_the_link, in_the_folder)
        if merged_branch == "main"
        else (in_the_folder, in_the_link)
    )
    dry_run = parent.branch_merge_start(
        merged_branch, message=f"Merge {merged_branch}", dry_run=True, check=False
    )
    assert "shared/a.txt" in dry_run.splitlines(), (
        f"the dry run must report the conflict:\n{dry_run}"
    )
    assert_nothing_staged(parent, "a dry run stages nothing")

    parent.branch_merge_start(
        merged_branch, message=f"Merge {merged_branch}", check=False
    )

    # `status` lists no conflict inside a link the merge brings in.
    if merged_branch == "main":
        assert parent.unresolved_paths() == set(in_the_link)
    assert_conflict_marked(parent, "shared/a.txt")
    assert read_text(parent, "shared/e.bin") == mine["shared/e.bin"], (
        "a binary conflict must hold this branch's side"
    )
    assert parent.path_exists("shared/b.txt") == ("shared/b.txt" in mine), (
        "a conflict where this branch deleted the file must leave none"
    )
    assert {
        side: read_text(parent, f"shared/a.txt~{side}")
        for side in ("base", "mine", "theirs")
    } == {
        "base": SHARED_FOLDER["shared/a.txt"],
        "mine": mine["shared/a.txt"],
        "theirs": theirs["shared/a.txt"],
    }
    assert registered_links(parent) == {"shared": source.get_id()}
    with pytest.raises(UnresolvedConflictError):
        parent.commit(f"Merge {merged_branch}")
    parent.branch_merge_resolve_mine(["shared/a.txt", "shared/e.bin"])
    parent.branch_merge_resolve_theirs("shared/b.txt")
    parent.write_files({"shared/c.txt": "c resolved\n"})
    parent.branch_merge_resolve("shared/c.txt")
    parent.commit(f"Merge {merged_branch}")
    resolved = {
        "shared/a.txt": mine["shared/a.txt"],
        "shared/c.txt": "c resolved\n",
        "shared/e.bin": mine["shared/e.bin"],
    } | {path: text for path, text in theirs.items() if path == "shared/b.txt"}
    assert_merge_settled_carrying(parent, source, merged_branch, resolved)


@pytest.mark.smoke
@pytest.mark.parametrize("merged_branch", ["main", "feature"])
def test_merge_carries_a_folder_change_the_view_excludes_as_the_merged_side(
    new_lore_repo, scratch_dir, merged_branch
):
    """A file the folder and the link changed apart, which the view excludes, takes the merged
    branch's side in the link with no conflict, as the working tree holds no file to resolve."""
    in_the_link = {"shared/a.txt": "a changed in the link\n"}
    parent, source, folder = folder_changed_beside_its_link(
        new_lore_repo,
        on="feature" if merged_branch == "main" else "main",
        in_the_link=in_the_link,
    )
    parent.sync(view=view_file(scratch_dir, "narrow", ["/shared/a.txt"]))
    assert not parent.path_exists("shared/a.txt"), "the view must keep the file out"

    output = parent.branch_merge_start(
        merged_branch, message=f"Merge {merged_branch}", json=True
    )

    assert conflicted_count(output) == 0, f"the merge must not conflict:\n{output}"
    parent.push()
    linked = source.clone(revision=link_pin(parent, source.get_id()))
    merged_side = folder if merged_branch == "main" else folder | in_the_link
    assert linked.read_files() == in_the_shared_mount(merged_side)


@pytest.mark.smoke
@pytest.mark.parametrize("merged_branch", ["main", "feature"])
def test_aborting_a_merge_carrying_folder_changes_into_a_link_restores_the_branch(
    new_lore_repo, merged_branch
):
    """Aborting a merge that carried folder changes into the link, one merged in and one left in
    conflict, puts back what the branch held, with nothing staged, and leaves the merged branch
    as it was."""
    in_the_link = {**SHARED_FOLDER, "shared/a.txt": "a changed in the link\n"}
    parent, source, folder = folder_changed_beside_its_link(
        new_lore_repo,
        on="feature" if merged_branch == "main" else "main",
        in_the_link=in_the_link,
    )
    link, folder = ("link", in_the_link), ("folder", folder)
    mine, theirs = (link, folder) if merged_branch == "main" else (folder, link)
    pin = link_pin(parent, source.get_id()) if merged_branch == "main" else None
    parent.branch_merge_start(merged_branch, no_commit=True, check=False)

    parent.branch_merge_abort()

    assert_holds_side(parent, source, mine)
    if pin:
        assert link_pin(parent, source.get_id()) == pin
    assert_nothing_staged(parent)
    parent.branch_switch(merged_branch)
    assert_holds_side(parent, source, theirs)

@pytest.mark.smoke
@pytest.mark.parametrize("merged_branch", ["main", "feature"])
def test_merge_carries_folder_changes_into_every_link_to_one_repository(
    new_lore_repo, merged_branch
):
    """Files changed inside two folders one branch replaced with links to one repository merge
    into that repository at one revision: the merge stages at it both links and a third link to
    the repository, which no folder replaced, and the commit lands it as the one new revision of
    the repository's branch, holding both folders' changes. Aborted first, the merge puts back
    what the branch held and leaves the repository's branch alone."""
    into = "feature" if merged_branch == "main" else "main"
    parent, source, folders = folders_changed_beside_links_to_one_repository(
        new_lore_repo, on=into, third=True
    )
    mounts = ("shared", "other", "third")
    pin = source.branch_info().local_latest
    held = parent.read_files()
    parent.branch_merge_start(merged_branch, no_commit=True)
    parent.branch_merge_abort()
    assert parent.read_files() == held
    assert_nothing_staged(parent)
    assert source.branch_info(into).remote_latest == pin

    output = parent.branch_merge_start(merged_branch, no_commit=True, json=True)

    assert conflicted_count(output) == 0, f"the merge must not conflict:\n{output}"
    assert assert_links_carry(parent, source, folders, mounts) != pin, (
        "the links must move"
    )
    parent.commit(f"Merge {merged_branch}")
    assert parent.revision_info().merge, (
        "the merge must commit a revision of two parents"
    )

    def assert_holds(held: Lore):
        assert_links_carry(held, source, folders, mounts)
        assert mounted_files(held, "third") == {"t.txt": "t\n"}

    assert_merge_settled(parent, merged_branch, assert_holds)
    carried_into = link_pin_at(parent, "shared")
    assert source.revision_info(carried_into, remote=True).parent == pin, (
        "the linked repository must take one revision on the links' pin"
    )
    assert source.branch_info(into).remote_latest == carried_into
    assert source.clone(revision=carried_into).read_files() == {
        **in_the_linked_repository(folders),
        "t/t.txt": "t\n",
    }


@pytest.mark.smoke
@pytest.mark.parametrize("merged_branch", ["main", "feature"])
def test_merge_carries_folder_changes_the_view_excludes_into_the_repository_of_their_link(
    new_lore_repo, scratch_dir, merged_branch
):
    """Changes inside a folder the view excludes carry into the repository its link and another
    link share, with nothing written below it, leaving the files the view shows as a merge with
    no view leaves them."""
    into = "feature" if merged_branch == "main" else "main"
    parent, source, folders = folders_changed_beside_links_to_one_repository(
        new_lore_repo, on=into
    )
    def shown_in_shared(files: dict[str, str]) -> dict[str, str]:
        return {path: text for path, text in files.items() if path.startswith("shared/")}

    parent.sync(view=view_file(scratch_dir, "narrow", ["/other"]))
    held = SHARED_FOLDER | (FOLDER_CHANGES if into == "main" else {})
    assert parent.read_files() == {"root.txt": "root\n", **shown_in_shared(held)}

    output = parent.branch_merge_start(
        merged_branch, message=f"Merge {merged_branch}", json=True
    )

    assert conflicted_count(output) == 0, f"the merge must not conflict:\n{output}"
    assert parent.read_files() == {"root.txt": "root\n", **shown_in_shared(folders)}
    parent.push()
    assert_links_carry(parent.clone(branch=into), source, folders)


@pytest.mark.smoke
@pytest.mark.parametrize("merged_branch", ["main", "feature"])
def test_merge_of_folders_changed_where_links_to_one_repository_changed_a_file_conflicts_inside_the_link(
    new_lore_repo, merged_branch
):
    """A file changed inside one of two folders and inside the link that replaced it conflicts
    inside the link, while the rest carries, beside a file of the parent both branches changed:
    the merge lists the conflicts under one `Files in conflict:` header. The commit is refused
    until they are resolved, and both links then pin the resolved revision."""
    into = "feature" if merged_branch == "main" else "main"
    parent, source = folders_replaced_by_links_to_one_repository(new_lore_repo)
    in_the_link = {"shared/a.txt": "a changed in the link\n"}
    parent.write_commit_push(
        "Change a file inside the link and root.txt",
        {**in_the_link, "root.txt": "root changed on feature\n"},
    )
    parent.branch_switch("main")
    parent.write_commit_push(
        "Change files under shared/ and other/, and root.txt",
        {**FOLDER_CHANGES, "root.txt": "root changed on main\n"},
    )
    parent.branch_switch(into)

    output = parent.branch_merge_start(
        merged_branch, message=f"Merge {merged_branch}", check=False
    )

    assert output.count("Files in conflict:") == 1, output
    assert_conflict_marked(parent, "shared/a.txt")
    assert read_text(parent, "other/c.txt") == FOLDER_CHANGES["other/c.txt"]
    with pytest.raises(UnresolvedConflictError):
        parent.commit(f"Merge {merged_branch}")
    parent.branch_merge_resolve_mine(["shared/a.txt", "root.txt"])
    parent.commit(f"Merge {merged_branch}")
    mine = in_the_link if merged_branch == "main" else FOLDER_CHANGES
    folders = (
        SHARED_FOLDER
        | OTHER_FOLDER
        | FOLDER_CHANGES
        | {"shared/a.txt": mine["shared/a.txt"]}
    )
    assert_merge_settled(
        parent, merged_branch, lambda held: assert_links_carry(held, source, folders)
    )


@pytest.mark.smoke
@pytest.mark.parametrize("merged_branch", ["main", "feature"])
def test_merge_of_folders_replaced_by_links_mounting_one_folder_of_a_repository_conflicts_at_the_mounts(
    new_lore_repo, merged_branch
):
    """Two folders each branch replaced with a link to one folder of a repository, which the
    other branch changed, carry nothing into it: each conflicts at its mount, and aborting restores the branch."""
    into = "feature" if merged_branch == "main" else "main"
    parent = make_repo(new_lore_repo, {"root.txt": "root\n", **SHARED_FOLDER, **OTHER_FOLDER})
    source = make_repo(new_lore_repo, in_the_shared_mount(SHARED_FOLDER))
    parent.branch_create("feature")
    replace_folder_with_a_link(parent, source)
    parent.write_commit_push("Change other/", {"other/z.txt": "z added on feature\n"})
    parent.branch_switch("main")
    replace_folder_with_a_link(parent, source, link_path="other")
    parent.write_commit_push("Change shared/", {"shared/a.txt": "a changed on main\n"})
    parent.branch_switch(into)
    head = parent.branch_info().local_latest
    pin = source.branch_info().local_latest

    output = parent.branch_merge_start(
        merged_branch, message=f"Merge {merged_branch}", check=False, json=True
    )

    assert conflicted_count(output) == 2, f"each folder must conflict at its mount:\n{output}"
    assert status_paths(parent, "flagConflict") == ["other", "shared"]
    parent.branch_merge_abort()
    assert parent.branch_info().local_latest == head
    assert_nothing_staged(parent)
    assert source.branch_info(into).remote_latest == pin


@pytest.mark.smoke
def test_merge_of_folders_replaced_by_links_beside_a_link_the_merged_branch_adds_at_a_newer_revision_keeps_what_it_mounts(
    new_lore_repo,
):
    """Folders this branch replaced with links to a repository, changed on the merged branch,
    which also adds a link to a folder of the repository only a newer revision holds, carry
    nothing into the repository the merge merges on its own: they stay conflicts at their mounts,
    and the added link mounts that folder."""
    parent, source = folders_replaced_by_links_to_one_repository(new_lore_repo)
    parent.branch_switch("main")
    source.write_commit_push("Add a folder to the linked repository", {"e/e.txt": "e\n"})
    add_a_link(parent, source, "/e", link_path="extra")
    parent.write_commit_push("Change files under shared/ and other/", FOLDER_CHANGES)
    parent.branch_switch("feature")

    output = parent.branch_merge_start("main", message="Merge main", check=False, json=True)

    assert mounted_files(parent, "extra") == {"e.txt": "e\n"}, output
    assert status_paths(parent, "flagConflict") == ["other", "shared"]


@pytest.mark.smoke
def test_merge_holds_back_every_folder_linked_to_a_repository_one_of_them_cannot_carry_into(
    new_lore_repo,
):
    """A folder changed where the linked repository holds a directory at the changed file stays
    in conflict at its mount, and holds back the other folder linked to that repository, whose
    changes the repository would take."""
    parent = make_repo(new_lore_repo, {"root.txt": "root\n", **SHARED_FOLDER, **OTHER_FOLDER})
    source = make_repo(
        new_lore_repo,
        {"a/a.txt/inner.txt": "inner\n", **in_the_linked_repository(OTHER_FOLDER)},
    )
    parent.branch_create("feature")
    for folder, linked in FOLDER_SOURCES.items():
        replace_folder_with_a_link(parent, source, f"/{linked}", link_path=folder)
    parent.branch_switch("main")
    parent.write_commit_push("Change files under shared/ and other/", FOLDER_CHANGES)
    parent.branch_switch("feature")

    parent.branch_merge_start("main", message="Merge main", check=False)

    assert status_paths(parent, "flagConflict") == ["other", "shared"]


@pytest.mark.smoke
@pytest.mark.parametrize(
    "link_holds_it", [False, True], ids=["changed", "already_held"]
)
def test_merge_carries_only_the_new_folder_changes_into_the_repository_of_two_links_again(
    new_lore_repo, link_holds_it
):
    """A later merge carries only what the folders changed since the last merge into the
    repository two links to it share, keeping what the links changed since, which may be that
    same change."""
    parent, source, folders = folders_changed_beside_links_to_one_repository(
        new_lore_repo
    )
    parent.branch_merge_start("main", message="Merge main")
    parent.push()
    again = {"shared/b.txt": "b changed on main\n"}
    in_the_link = again if link_holds_it else {"other/d.txt": "d changed in the link\n"}
    parent.write_commit_push("Change a file inside the link", in_the_link)
    parent.branch_switch("main")
    parent.write_commit_push("Change shared/ again", again)
    parent.branch_switch("feature")

    parent.branch_merge_start("main", message="Merge main again")

    assert_merge_settled(
        parent,
        "main",
        lambda held: assert_links_carry(held, source, folders | in_the_link | again),
    )


@pytest.mark.smoke
def test_merge_of_a_folder_change_where_the_linked_repository_merge_keeps_the_other_side_conflicts_at_the_mount(
    new_lore_repo,
):
    """A folder changed where the merged branch replaced it with a link conflicts at the mount
    where the merge also merges the linked repository, and that merge keeps the side of the branch
    it lands on at a file the folder changes, as a resolve to the link's side would restore the
    merged branch's file the carry did not merge with."""
    parent, source, _ = folder_changed_beside_its_link(
        new_lore_repo, in_the_link={"shared/b.txt": "b changed in the link\n"}
    )
    source.write_commit_push(
        "Change a file on linked main", {"a.txt": "a changed on linked main\n"}
    )

    assert_mount_conflict(parent, "feature", "Merge feature")


@pytest.mark.smoke
def test_merge_carries_folder_changes_into_a_link_whose_repository_it_merges(new_lore_repo):
    """The merge carries the folder's changes into the link the merged branch put in place of the
    folder where it also merges the linked repository, whose merge takes the merged branch's side
    at each file the folder changes: both branches of it changed other files."""
    in_the_link = {"shared/b.txt": "b changed in the link\n"}
    parent, source, folder = folder_changed_beside_its_link(new_lore_repo, in_the_link=in_the_link)
    linked = {"shared/x.txt": "x added on linked main\n"}
    source.write_commit_push("Add a file on linked main", in_the_shared_mount(linked))

    parent.branch_merge_start("feature", message="Merge feature")

    assert_merge_settled_carrying(parent, source, "feature", folder | in_the_link | linked)


@pytest.mark.smoke
def test_merge_carries_folder_changes_onto_the_revision_a_link_brought_in_lands_at(
    new_lore_repo,
):
    """Where the link the merged branch put in place of the folder lands at a later revision of
    the linked repository than its pin, the folder's changes merge against that revision: a file
    both changed conflicts, and resolves to the linked side."""
    parent, source, folder = folder_changed_beside_its_link(new_lore_repo)
    linked = {"shared/a.txt": "a changed on linked main\n"}
    source.write_commit_push("Change a file on linked main", in_the_shared_mount(linked))
    landed = source.branch_info().local_latest

    parent.branch_merge_start("feature", message="Merge feature", check=False)
    assert read_text(parent, "shared/a.txt~theirs") == linked["shared/a.txt"]
    parent.branch_merge_resolve_theirs("shared/a.txt")
    parent.commit("Merge feature")

    assert_merge_settled_carrying(parent, source, "feature", folder | linked)
    carried_into = link_pin(parent, source.get_id())
    assert source.revision_info(carried_into, remote=True).parent == landed, (
        "the linked repository must take a revision on the one the link lands at"
    )


@pytest.mark.smoke
def test_resolving_to_mine_a_conflict_of_a_linked_merge_in_a_link_replacing_an_unchanged_folder_takes_the_linked_side(
    new_lore_repo,
):
    """A conflict of the linked repository's own merge, in a link the merged branch put in place
    of a folder this branch left as it was, resolves to mine from the linked repository rather
    than from the folder, as the merge carried nothing into the link."""
    parent, source = folder_replaced_by_a_link(new_lore_repo)
    parent.write_commit_push(
        "Change a file inside the link", {"shared/a.txt": "a changed in the link\n"}
    )
    linked = {"shared/a.txt": "a changed on linked main\n"}
    source.write_commit_push("Change a file on linked main", in_the_shared_mount(linked))
    parent.branch_switch("main")
    parent.branch_merge_start("feature", message="Merge feature", check=False)
    assert_conflict_marked(parent, "shared/a.txt")

    parent.branch_merge_resolve_mine("shared/a.txt")
    parent.commit("Merge feature")

    assert_merge_settled_carrying(parent, source, "feature", SHARED_FOLDER | linked)


@pytest.mark.smoke
def test_merge_carrying_folder_changes_is_refused_before_writing_where_the_working_tree_changed_a_file_it_writes(
    new_lore_repo,
):
    """A merge carrying folder changes into the link this branch holds is refused before it writes
    anything where the working tree holds a local change to a file of the link the merge
    writes."""
    parent, _source, _ = folder_changed_beside_its_link(new_lore_repo)
    parent.write_commit_push("Add a file on main", {"main.txt": "main\n"})
    parent.branch_switch("feature")
    parent.write_files({"shared/a.txt": "edited locally\n"})
    head = parent.branch_info().local_latest

    with pytest.raises(LocalChanges):
        parent.branch_merge_start("main", message="Merge main")

    assert read_text(parent, "shared/a.txt") == "edited locally\n"
    assert not parent.path_exists("main.txt"), "the merge must write nothing"
    assert parent.branch_info().local_latest == head
    assert_nothing_staged(parent, "the merge must stage nothing")


@pytest.mark.smoke
@pytest.mark.parametrize("outer_on_main", [True, False], ids=["merged", "brought-in"])
def test_merge_of_a_folder_replaced_by_a_link_to_a_repository_a_nested_link_merges_conflicts_at_the_mount(
    new_lore_repo, outer_on_main
):
    """A folder changed where this branch replaced it with a link conflicts at the mount where
    the merge merges the linked repository through a link nested in another, which the merge
    merges or the merged branch brings in."""
    parent, _linked = folder_beside_a_link_nesting_its_repository(new_lore_repo, outer_on_main)

    assert_mount_conflict(parent, "feature", "Merge feature")


@pytest.mark.smoke
def test_merge_of_a_folder_replaced_by_a_link_to_a_repository_a_linked_branch_links_conflicts_at_the_mount(
    new_lore_repo,
):
    """A folder changed where this branch replaced it with a link conflicts at the mount where
    the merged branch of a linked repository links the same repository, which this branch's pin
    of the linked repository doesn't: carrying the change would leave that link on a revision
    without it."""
    linked = make_repo(new_lore_repo, in_the_shared_mount(SHARED_FOLDER))
    outer = make_repo(new_lore_repo, {"o.txt": "o\n"})
    parent = make_repo(new_lore_repo, {"root.txt": "root\n", **SHARED_FOLDER})
    add_a_link(parent, outer, link_path="outer")
    parent.branch_create("feature")
    outer.branch_switch("feature")
    add_a_link(outer, linked, link_path="x")
    parent.write_commit_push(
        "Change shared/ on feature", {"shared/a.txt": "a on feature\n"}
    )
    outer.branch_switch("main")
    outer.write_commit_push("Change on main", {"m.txt": "m\n"})
    parent.branch_switch("main")
    replace_folder_with_a_link(parent, linked)

    assert_mount_conflict(parent, "feature", "Merge feature")


@pytest.mark.smoke
def test_merge_of_a_link_added_inside_a_linked_repository_writes_it_at_its_mount_alone(
    new_lore_repo,
):
    """A link the merged branch adds inside a linked repository is written at its mount there,
    and nothing of it at the path it holds in that repository, from the working tree's root. A
    dry run writes nothing of it."""
    inner = make_repo(new_lore_repo, {"x.txt": "x\n"})
    outer = make_repo(new_lore_repo, {"o.txt": "o\n"})
    parent = make_repo(new_lore_repo, {"root.txt": "root\n"})
    add_a_link(parent, outer, link_path="outer")
    parent.branch_create("feature")
    add_a_link(parent, inner, link_path="outer/inner")
    parent.branch_switch("main")
    parent.write_commit_push("Change outer/", {"outer/m.txt": "m\n"})
    held = parent.read_files()
    parent.branch_merge_start("feature", message="Merge feature", dry_run=True)
    assert parent.read_files() == held, "a dry run must write nothing of the link"

    parent.branch_merge_start("feature", message="Merge feature")

    assert parent.read_files() == {
        "root.txt": "root\n",
        "outer/o.txt": "o\n",
        "outer/m.txt": "m\n",
        "outer/inner/x.txt": "x\n",
    }
    assert unstaged_entries(parent) == []


@pytest.mark.smoke
@pytest.mark.parametrize("link_on", ["merged", "current"])
def test_merge_carries_folder_changes_into_the_link_replacing_the_folder_inside_a_linked_repository(
    new_lore_repo, link_on
):
    """The merge carries the changes inside a folder of a linked repository into the link one
    branch put in its place there, whichever branch holds the link. A dry run writes nothing."""
    parent, outer, linked = folder_in_a_link_replaced_by_a_nested_link(new_lore_repo)
    merged = "feature" if link_on == "merged" else "main"
    if link_on == "current":
        parent.branch_switch("feature")
    held = parent.read_files()
    parent.branch_merge_start(merged, message=f"Merge {merged}", dry_run=True)
    assert parent.read_files() == held
    assert_nothing_staged(parent)

    parent.branch_merge_start(merged, message=f"Merge {merged}")

    assert_merge_settled(
        parent,
        merged,
        lambda held: assert_nested_link_carries(held, outer, linked, NESTED_FOLDER),
    )


@pytest.mark.smoke
def test_merge_carrying_folder_changes_into_a_link_inside_a_linked_repository_marks_a_file_both_changed(
    new_lore_repo,
):
    """A file the folder and the link replacing it inside a linked repository both changed
    conflicts where the working tree shows it, with both sides beside it. A resolve to one side
    refuses it, and once edited, it commits as resolved. Aborted first, the merge puts back what
    the branch held."""
    parent, outer, linked = folder_in_a_link_replaced_by_a_nested_link(
        new_lore_repo, in_the_link={"outer/shared/a.txt": "a changed in the link\n"}
    )
    parent.branch_switch("feature")
    held = parent.read_files()
    parent.branch_merge_start("main", message="Merge main", check=False)
    parent.branch_merge_abort()
    assert parent.read_files() == held
    assert_nothing_staged(parent)

    parent.branch_merge_start("main", message="Merge main", check=False)

    assert_conflict_marked(parent, "outer/shared/a.txt")
    assert read_text(parent, "outer/shared/a.txt~mine") == "a changed in the link\n"
    assert read_text(parent, "outer/shared/a.txt~theirs") == "a changed on main\n"
    # A resolve to one side doesn't reach into a link nested in another.
    with pytest.raises(NotSupportedError):
        parent.branch_merge_resolve_mine("outer/shared/a.txt")
    parent.write_files({"outer/shared/a.txt": "resolved\n"})
    parent.branch_merge_resolve("outer/shared/a.txt")
    parent.commit("Merge main")
    resolved = {**NESTED_FOLDER, "outer/shared/a.txt": "resolved\n"}
    assert_merge_settled(
        parent, "main", lambda held: assert_nested_link_carries(held, outer, linked, resolved)
    )


@pytest.mark.smoke
@pytest.mark.parametrize("resolve", ["bare", "theirs_walk"])
def test_resolving_a_folder_left_in_conflict_at_a_link_inside_a_linked_repository_takes_the_side_named(
    new_lore_repo, resolve
):
    """A folder of a linked repository whose changes the merge carries into no link, here one
    fixed to a revision, conflicts where the working tree shows it, and resolves to the side
    walked to, or to mine where none is named: mine keeps this branch's link, theirs the merged
    branch's folder."""
    parent, outer, linked = folder_in_a_link_replaced_by_a_nested_link(
        new_lore_repo, disable_branching=True
    )
    parent.branch_switch("feature")

    parent.branch_merge_start("main", message="Merge main", check=False)

    assert status_paths(parent, "flagConflict") == ["outer/shared"]
    parent.branch_merge_resolve("outer/shared", dry_run=True)
    assert status_paths(parent, "flagConflict") == ["outer/shared"], (
        "a dry run settles nothing"
    )
    if resolve == "theirs_walk":
        parent.branch_merge_resolve_theirs("outer")
    else:
        parent.branch_merge_resolve()
    parent.commit("Merge main")
    parent.push()
    held = {
        p: text
        for p, text in parent.read_files().items()
        if p.startswith("outer/shared/")
    }
    nested = registered_links(outer.clone(branch="feature"))
    if resolve == "bare":
        assert held == {
            f"outer/{path}": text for path, text in SHARED_FOLDER.items()
        }, held
        assert nested == {"shared": linked.get_id()}
    else:
        assert held == NESTED_FOLDER, held
        assert nested == {}
    assert unstaged_entries(parent) == []
    assert_verifies(parent)


@pytest.mark.smoke
def test_merge_leaves_in_conflict_a_folder_inside_a_linked_repository_whose_link_another_repository_links_too(
    new_lore_repo,
):
    """A folder of a linked repository replaced with a link to a repository another repository
    of the merge links too stays in conflict where the working tree shows it, as carrying its
    changes would leave the other link on a revision without them."""
    parent, _outer, linked = folder_in_a_link_replaced_by_a_nested_link(new_lore_repo)
    add_a_link(parent, linked, link_path="lib")
    parent.branch_switch("feature")

    parent.branch_merge_start("main", message="Merge main", check=False)

    assert status_paths(parent, "flagConflict") == ["outer/shared"]
    parent.branch_merge_resolve_theirs("outer/shared")
    parent.commit("Merge main")
    held = {p: text for p, text in parent.read_files().items() if p.startswith("outer/shared/")}
    assert held == NESTED_FOLDER, held


def folder_at_the_second_mount_of_a_linked_repository(new_lore_repo, **link_add_options):
    """Returns the parent on `feature`, which links `outer` at `a/` (`/sub1`) and `b/` (`/sub2`),
    and replaced `b/shared/` with a link to a repository holding the folder's files, given
    `link_add_options`, changing `a.txt` inside it, where `main` changed `b/shared/a.txt`."""
    linked = make_repo(new_lore_repo, in_the_shared_mount(SHARED_FOLDER))
    outer = make_repo(
        new_lore_repo,
        {"sub1/x.txt": "x\n", **{f"sub2/{p}": text for p, text in SHARED_FOLDER.items()}},
    )
    parent = make_repo(new_lore_repo, {"root.txt": "root\n"})
    add_a_link(parent, outer, "/sub1", link_path="a")
    add_a_link(parent, outer, "/sub2", link_path="b")
    parent.branch_create("feature")
    replace_folder_with_a_link(parent, linked, link_path="b/shared", **link_add_options)
    parent.write_commit_push("Change a file in the link", {"b/shared/a.txt": "a in the link\n"})
    parent.branch_switch("main")
    parent.write_commit_push("Change b/shared/", {"b/shared/a.txt": "a changed on main\n"})
    parent.branch_switch("feature")
    return parent


@pytest.mark.smoke
def test_merge_carrying_folder_changes_inside_a_linked_repository_marks_a_conflict_at_the_mount_showing_it(
    new_lore_repo, scratch_dir
):
    """A file both changed, carried into a link inside a linked repository the working tree
    shows at two mounts, conflicts where the mount showing the folder shows it, whatever the view
    leaves out of the other mount."""
    parent = folder_at_the_second_mount_of_a_linked_repository(new_lore_repo)
    parent.sync(view=view_file(scratch_dir, "narrow", ["/a"]))

    parent.branch_merge_start("main", message="Merge main", check=False)

    assert_conflict_marked(parent, "b/shared/a.txt")
    assert read_text(parent, "b/shared/a.txt~theirs") == "a changed on main\n"


@pytest.mark.smoke
def test_merge_marks_a_folder_left_in_conflict_inside_a_linked_repository_where_its_mount_shows_it(
    new_lore_repo,
):
    """A folder left in conflict inside a linked repository the working tree shows at two mounts
    is in conflict where the mount showing it shows it."""
    parent = folder_at_the_second_mount_of_a_linked_repository(
        new_lore_repo, disable_branching=True
    )

    output = parent.branch_merge_start("main", message="Merge main", check=False, json=True)

    assert status_paths(parent, "flagConflict") == ["b/shared"], output


@pytest.mark.smoke
def test_merge_carrying_folder_changes_inside_a_linked_repository_is_refused_before_writing_over_a_local_change_at_its_second_mount(
    new_lore_repo,
):
    """A merge carrying folder changes into a link inside a linked repository the working tree
    shows at two mounts is refused before it writes anything where the working tree holds a local
    change, at the mount showing the folder, to a file the carry writes."""
    parent = folder_at_the_second_mount_of_a_linked_repository(new_lore_repo)
    parent.write_files({"b/shared/a.txt": "edited locally\n"})
    head = parent.branch_info().local_latest

    with pytest.raises(LocalChanges):
        parent.branch_merge_start("main", message="Merge main")

    assert read_text(parent, "b/shared/a.txt") == "edited locally\n"
    assert parent.branch_info().local_latest == head
    assert_nothing_staged(parent, "the merge must stage nothing")


@pytest.mark.smoke
def test_merge_of_a_folder_inside_a_linked_repository_its_link_leaves_out_is_refused_before_writing(
    new_lore_repo,
):
    """A merge that would leave in conflict a folder of a linked repository outside the subtree
    its link shows, where no resolve could name it, is refused before it writes anything."""
    parent = make_repo(new_lore_repo, {"root.txt": "root\n"})
    parent.branch_create("feature")
    feature = parent.branch_info("feature").id
    parent.write_commit_push("Change on feature", {"f.txt": "f\n"})
    parent.branch_switch("main")
    linked = make_repo(new_lore_repo, in_the_shared_mount(SHARED_FOLDER))
    outer = make_repo(
        new_lore_repo,
        {"sub/s.txt": "s\n", **{f"other/{p}": text for p, text in in_the_shared_mount(SHARED_FOLDER).items()}},
    )
    outer.branch_create("feature", id=feature)
    replace_folder_with_a_link(outer, linked, link_path="other", disable_branching=True)
    outer.branch_switch("main")
    outer.write_commit_push("Change other/", {"other/a.txt": "a changed on main\n"})
    add_a_link(parent, outer, "/sub", link_path="o")
    head = parent.branch_info().local_latest

    with pytest.raises(NotSupportedError):
        parent.branch_merge_start("feature", message="Merge feature")

    assert parent.branch_info().local_latest == head
    assert_nothing_staged(parent, "the merge must stage nothing")


@pytest.mark.smoke
def test_merge_of_one_link_carries_folder_changes_into_a_link_inside_its_repository(
    new_lore_repo,
):
    """`merge start --link` carries the changes of a folder of the link's repository into the
    link the other branch put in its place there."""
    parent, _outer, _linked = folder_in_a_link_replaced_by_a_nested_link(new_lore_repo)

    parent.branch_merge_start("feature", message="Merge feature", link="outer")

    held = {
        p: text
        for p, text in parent.read_files().items()
        if p.startswith("outer/shared/")
    }
    assert held == NESTED_FOLDER, held


@pytest.mark.smoke
def test_merge_carries_folder_changes_into_a_link_inside_a_linked_repository_the_merged_branch_adds(
    new_lore_repo,
):
    """The merge carries the changes inside a folder of a linked repository the merged branch
    adds into the link this branch's side of that repository put in its place."""
    parent = make_repo(new_lore_repo, {"root.txt": "root\n"})
    parent.branch_create("feature")
    feature = parent.branch_info("feature").id
    parent.branch_switch("main")
    parent.write_commit_push("Change on main", {"m.txt": "m\n"})
    linked = make_repo(new_lore_repo, in_the_shared_mount(SHARED_FOLDER))
    outer = make_repo(new_lore_repo, {"o.txt": "o\n", **SHARED_FOLDER})
    outer.branch_create("feature", id=feature)
    outer.write_commit_push(
        "Change shared/", {"shared/a.txt": "a changed on feature\n"}
    )
    outer.branch_switch("main")
    replace_folder_with_a_link(outer, linked)
    parent.branch_switch("feature")
    add_a_link(parent, outer, link_path="outer")
    parent.branch_switch("main")

    parent.branch_merge_start("feature", message="Merge feature")

    assert_nested_link_carries(
        parent,
        outer,
        linked,
        {
            "outer/shared/a.txt": "a changed on feature\n",
            "outer/shared/b.txt": "b original\n",
        },
    )


@pytest.mark.smoke
def test_merge_of_a_folder_two_links_deep_whose_changes_go_into_no_link_is_refused_before_writing(
    new_lore_repo,
):
    """A merge leaving in conflict a folder replaced with a link inside a repository linked from
    a linked repository, which no resolve reaches, is refused before it writes anything."""
    linked = make_repo(new_lore_repo, in_the_shared_mount(SHARED_FOLDER))
    inner = make_repo(new_lore_repo, {"i.txt": "i\n", **SHARED_FOLDER})
    outer = make_repo(new_lore_repo, {"o.txt": "o\n"})
    parent = make_repo(new_lore_repo, {"root.txt": "root\n"})
    add_a_link(parent, outer, link_path="outer")
    add_a_link(parent, inner, link_path="outer/inner")
    parent.branch_create("feature")
    replace_folder_with_a_link(
        parent, linked, link_path="outer/inner/shared", disable_branching=True
    )
    parent.branch_switch("main")
    parent.write_commit_push(
        "Change outer/inner/shared/", {"outer/inner/shared/a.txt": "a changed on main\n"}
    )
    parent.branch_switch("feature")
    head = parent.branch_info().local_latest

    with pytest.raises(NotSupportedError):
        parent.branch_merge_start("main", message="Merge main")

    assert parent.branch_info().local_latest == head
    assert_nothing_staged(parent, "the merge must stage nothing")
    assert read_text(parent, "outer/inner/shared/a.txt") == "a original\n"


@pytest.mark.smoke
def test_merge_of_a_folder_change_below_a_link_the_linked_repository_holds_conflicts_at_the_mount(
    new_lore_repo,
):
    """A file the folder adds below a folder that the repository the merged branch linked in its
    place replaced with a link of its own conflicts at the mount, as the carry writes no file
    through a nested link."""
    folder = {**SHARED_FOLDER, "shared/n/y.txt": "y\n"}
    parent, source = folder_replaced_by_a_link(new_lore_repo, folder=folder)
    nested = make_repo(new_lore_repo, {"y.txt": "y\n"})
    source.rmtree("n")
    source.stage("n", scan=True)
    add_a_link(source, nested, link_path="n")
    parent.branch_switch("main")
    parent.write_commit_push("Add a file below shared/n/", {"shared/n/z.txt": "z\n"})

    assert_mount_conflict(parent, "feature", "Merge feature")


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("layout", "into", "excluding", "resolve"),
    [
        ("folder_changed", "link", "/shared/", "mine"),
        ("folder_changed", "folder", "/shared", "theirs"),
        ("folder_deleted", "link", "/shared", "theirs"),
        ("link_changed", "link", "/shared", "theirs"),
    ],
)
def test_a_mount_conflict_the_view_excludes_stays_open_and_resolves_as_with_no_view(
    new_lore_repo, scratch_dir, layout, into, excluding, resolve
):
    """A conflict at a mount the view excludes stays open on this branch's side, and resolving it
    warns of the side not taken and commits the tree the same merge commits with no view."""
    parent, source, merged, sides = mount_conflict_branches(new_lore_repo, layout, into)
    current = parent.branch_info().name
    control = parent.clone(branch=current)
    parent.sync(view=view_file(scratch_dir, "narrow", [excluding]))

    for repo in (control, parent):
        repo.branch_merge_start(merged, message=f"Merge {merged}", check=False)

    assert parent.unresolved_paths() == {"shared"}
    mine_is_link = sides["mine"][0] == "link"
    assert registered_links(parent) == ({"shared": source.get_id()} if mine_is_link else {})
    with pytest.raises(UnresolvedConflictError):
        parent.commit(f"Merge {merged}")

    getattr(control, f"branch_merge_resolve_{resolve}")("shared")
    warned = getattr(parent, f"branch_merge_resolve_{resolve}")("shared")
    for repo in (control, parent):
        repo.commit(f"Merge {merged}")
    side = {"mine": "this branch's side", "theirs": "the incoming side"}[resolve]
    assert f"[Warn] Resolved shared to {side}" in warned, warned
    parent.push()
    assert_holds_side(parent.clone(branch=current), source, sides[resolve])
    assert_merges_agree(control, parent)


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("into", "resolve"),
    [
        ("link", "mine"),
        ("link", "theirs"),
        ("folder", "mine"),
        ("folder", "theirs"),
        ("link", "theirs_walk"),
        ("folder", "theirs_overlapping"),
        ("folder", "bare"),
    ],
)
def test_resolving_a_mount_conflict_takes_the_chosen_side(new_lore_repo, into, resolve):
    """A conflict at a mount a link holds on one branch and a changed folder on the other
    resolves to the side named, or walked to, mine where none is, once however many of the
    paths named reach it: the commit holds that side."""
    parent, source, merged, sides = mount_conflict(
        new_lore_repo, "folder_changed", into
    )

    if resolve == "bare":
        parent.branch_merge_resolve()
    elif resolve == "theirs_walk":
        parent.branch_merge_resolve_theirs(".")
    elif resolve == "theirs_overlapping":
        parent.branch_merge_resolve_theirs(["shared", "."])
    else:
        getattr(parent, f"branch_merge_resolve_{resolve}")("shared")
    side = "mine" if resolve in ("mine", "bare") else "theirs"
    assert parent.unresolved_paths() == set(), "the resolve must settle the mount"
    parent.commit(f"Merge {merged}")

    assert_merge_settled_on_side(parent, source, merged, sides[side])


@pytest.mark.smoke
@pytest.mark.parametrize("into", ["link", "folder"])
@pytest.mark.parametrize("layout", ["folder_deleted", "link_changed"])
def test_resolving_a_mount_conflict_takes_the_merged_side_whatever_it_holds(
    new_lore_repo, layout, into
):
    """Taking the merged side of a mount conflict commits it whether it holds the link, a
    folder, or nothing, and whichever branch replaced the other's side."""
    parent, source, merged, sides = mount_conflict(new_lore_repo, layout, into)

    parent.branch_merge_resolve_theirs("shared")
    parent.commit(f"Merge {merged}")

    assert_merge_settled_on_side(parent, source, merged, sides["theirs"])


@pytest.mark.smoke
@pytest.mark.parametrize("into", ["link", "folder"])
def test_resolving_a_mount_conflict_back_to_this_branch_takes_its_side(new_lore_repo, into):
    """A mount conflict resolved to the merged side and then to this branch's commits this
    branch's side."""
    parent, source, merged, sides = mount_conflict(
        new_lore_repo, "folder_changed", into
    )

    parent.branch_merge_resolve_theirs("shared")
    parent.branch_merge_resolve_mine("shared")
    parent.commit(f"Merge {merged}")

    assert_merge_settled_on_side(parent, source, merged, sides["mine"])


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("into", "first", "named"),
    [("link", None, "theirs"), ("folder", None, "theirs"), ("folder", "theirs", "mine")],
)
def test_resolving_a_mount_conflict_in_a_dry_run_keeps_what_the_mount_holds(
    new_lore_repo, into, first, named
):
    """A dry run of a resolve that replaces what the mount holds keeps the side the mount
    holds, what is staged and the linked repository's branches, and the resolve still takes
    the side named after it."""
    parent, source, merged, sides = mount_conflict(
        new_lore_repo, "folder_changed", into
    )
    if first:
        getattr(parent, f"branch_merge_resolve_{first}")("shared")
    held = sides[first or "mine"]
    status = parse_status_json(parent.status(json=True))
    branches = source.branch_list()

    getattr(parent, f"branch_merge_resolve_{named}")("shared", dry_run=True)

    assert_holds_side_in_merge(parent, source, held)
    assert parse_status_json(parent.status(json=True)) == status
    assert source.branch_list() == branches
    getattr(parent, f"branch_merge_resolve_{named}")("shared")
    parent.commit(f"Merge {merged}")
    assert_merge_settled_on_side(parent, source, merged, sides[named])


@pytest.mark.smoke
@pytest.mark.parametrize("into", ["link", "folder"])
def test_aborting_a_resolved_mount_conflict_restores_the_branch(new_lore_repo, into):
    """Aborting a merge whose mount conflict took the merged side puts back what the branch
    held at the mount, with nothing left staged."""
    parent, source, _merged, sides = mount_conflict(
        new_lore_repo, "folder_changed", into
    )
    parent.branch_merge_resolve_theirs("shared")

    parent.branch_merge_abort()

    assert_holds_side(parent, source, sides["mine"])
    assert_nothing_staged(parent)


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("layout", "into", "first", "named"),
    [
        ("folder_changed", "link", None, "theirs"),
        ("folder_changed", "folder", None, "theirs"),
        ("folder_deleted", "folder", None, "theirs"),
        ("folder_changed", "folder", "theirs", "mine"),
    ],
)
def test_resolving_a_mount_conflict_refuses_losing_work_or_a_path_inside_it(
    new_lore_repo, layout, into, first, named
):
    """A resolve replacing what the mount holds, a folder, a link or nothing, is refused while
    the mount holds work not committed, which stays with the conflict. A path inside an
    unresolved mount conflict names no side of it: refused inside the link, and settling
    nothing elsewhere."""
    parent, _source, _merged, _sides = mount_conflict(new_lore_repo, layout, into)
    if first:
        getattr(parent, f"branch_merge_resolve_{first}")("shared")
    parent.write_files({"shared/b.txt": "b edited\n"})

    with pytest.raises(LocalChanges):
        getattr(parent, f"branch_merge_resolve_{named}")("shared")
    if into == "link" and not first:
        with pytest.raises(NotSupportedError):
            getattr(parent, f"branch_merge_resolve_{named}")("shared/a.txt")
    elif not first:
        getattr(parent, f"branch_merge_resolve_{named}")("shared/a.txt")

    assert parent.unresolved_paths() == (set() if first else {"shared"})
    assert read_text(parent, "shared/b.txt") == "b edited\n", (
        "the edit must stay in the working tree"
    )


@pytest.mark.smoke
def test_resolving_a_mount_conflict_refuses_losing_an_untracked_file_the_view_leaves_out(
    new_lore_repo,
):
    """A resolve replacing the folder the mount holds with the link is refused where the folder
    holds an untracked file the instance's view leaves out, which stays with the conflict."""
    parent, _source, _merged, _sides = mount_conflict(
        new_lore_repo, "folder_changed", "folder"
    )
    parent.write_files({"shared/notes.txt": "local work\n"})
    with open(os.path.join(parent.dot_path(), "view"), "w") as view_file:
        view_file.write("/shared/notes.txt\n")

    with pytest.raises(LocalChanges):
        parent.branch_merge_resolve_theirs("shared")

    assert parent.unresolved_paths() == {"shared"}
    assert read_text(parent, "shared/notes.txt") == "local work\n"


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("other", "into", "side"),
    [
        (other, into, "theirs")
        for other in ["file", "another_repository"]
        for into in ["link", "other"]
    ]
    + [("file", "other", "mine")],
)
def test_resolving_a_conflict_with_a_link_at_its_path_takes_the_side_named(
    new_lore_repo, other, into, side
):
    """A link one branch adds where the other adds a file or a link to another repository
    conflicts at the path, and either side commits: the revision verifies, clones the same,
    and a merge after it has nothing left."""
    link_path = "linked/repo"
    parent = make_repo(new_lore_repo, {"root.txt": "root\n"})
    source = make_repo(new_lore_repo, {"link-file.txt": "from link\n"})
    parent.branch_create("feature")
    add_a_link(parent, source, link_path=link_path)

    parent.branch_switch("main")
    if other == "another_repository":
        other_repo = make_repo(new_lore_repo, {"other.txt": "other\n"})
        add_a_link(parent, other_repo, link_path=link_path)
    else:
        parent.write_commit_push("Add a file at the path", {link_path: "plain\n"})

    merged = "feature" if into == "other" else "main"
    parent.branch_switch("main" if into == "other" else "feature")
    parent.branch_merge_start(merged, message=f"Merge {merged}", check=False)
    assert parent.unresolved_paths() == {link_path}

    getattr(parent, f"branch_merge_resolve_{side}")(link_path)
    parent.commit(f"Merge {merged}")

    def assert_holds_the_side_named(repo: Lore):
        if (merged == "feature") == (side == "theirs"):
            assert registered_links(repo) == {link_path: source.get_id()}
            assert repo.compare_file(
                source, f"{link_path}/link-file.txt", "link-file.txt"
            )
        elif other == "another_repository":
            assert registered_links(repo) == {link_path: other_repo.get_id()}
            assert repo.compare_file(other_repo, f"{link_path}/other.txt", "other.txt")
        else:
            assert registered_links(repo) == {}
            fail_unless_holds(repo, link_path, "plain\n")

    assert_merge_settled(parent, merged, assert_holds_the_side_named)


@pytest.mark.smoke
def test_merge_carries_folder_changes_into_links_to_one_repository_onto_its_latest(new_lore_repo):
    """Two folders a branch replaced with following links to one repository, which the other
    branch changed, carry into one revision of the repository on the linked branch's latest,
    which both links pin."""
    parent = make_repo(
        new_lore_repo, {"root.txt": "root\n", "one/a.txt": "a\n", "two/a.txt": "a\n"}
    )
    source = make_repo(new_lore_repo, {"one/a.txt": "a\n", "two/a.txt": "a\n"})
    parent.branch_create("feature")
    for folder in ["one", "two"]:
        parent.rmtree(folder)
        parent.stage(folder, scan=True)
        parent.link_add(folder, source.get_id(), f"/{folder}")
    parent.commit("Replace both folders with links")
    parent.push()
    parent.branch_switch("main")
    parent.write_commit_push(
        "Change both folders", {"one/a.txt": "one\n", "two/a.txt": "two\n"}
    )
    latest = push_revision(
        source,
        "Move the linked repository on",
        {"one/b.txt": "b\n", "two/b.txt": "b\n"},
    )

    parent.branch_merge_start("feature", message="Merge feature")

    def assert_holds_both_links(repo: Lore):
        assert registered_links(repo) == {"one": source.get_id(), "two": source.get_id()}
        assert len(set(link_pins(repo, source.get_id()))) == 1
        for folder in ["one", "two"]:
            assert mounted_files(repo, folder) == {"a.txt": f"{folder}\n", "b.txt": "b\n"}

    assert_merge_settled(parent, "feature", assert_holds_both_links)
    carried_into = link_pin(parent, source.get_id())
    assert source.revision_info(carried_into, remote=True).parent == latest


@pytest.mark.smoke
@pytest.mark.parametrize("picked", ["folder", "link", "revert"])
def test_resolving_a_picked_or_reverted_mount_conflict_takes_that_side(new_lore_repo, picked):
    """Cherry-picking folder changes onto the branch where a link replaced the folder, or the
    link onto the branch that changed the folder, or reverting the replacement once the link
    changed, conflicts at the mount, and taking the picked or reverted side commits it."""
    parent, source = folder_replaced_by_a_link(new_lore_repo)
    replacement = parent.branch_info().local_latest
    parent.branch_switch("main")
    folder = change_inside_the_folder(parent)

    if picked == "folder":
        picked_revision = parent.branch_info().local_latest
        parent.branch_switch("feature")
        parent.revision_cherry_pick(picked_revision, check=False)
    elif picked == "link":
        parent.revision_cherry_pick(replacement, check=False)
    else:
        parent.branch_switch("feature")
        pin = push_revision(
            source, "Change the linked repository", {"b.txt": "b changed\n"}
        )
        update_link(parent, "shared", pin=pin)
        parent.revision_revert(replacement, check=False)
    assert parent.unresolved_paths() == {"shared"}, "the operation must conflict at the mount"

    if picked == "revert":
        parent.revision_revert_resolve_theirs("shared")
    else:
        parent.revision_cherry_pick_resolve_theirs("shared")
    parent.commit(f"Take the {picked} side")
    parent.push()

    branch = parent.branch_info().name
    for repo in (parent, parent.clone(branch=branch)):
        if picked == "link":
            assert_holds_link(repo, source)
            assert registered_links(repo) == {"shared": source.get_id()}
        else:
            assert_holds_folder(repo, folder if picked == "folder" else SHARED_FOLDER)
            assert registered_links(repo) == {}


@pytest.mark.smoke
@pytest.mark.parametrize("merged_branch", ["main", "feature"])
def test_merge_of_the_same_link_replacing_a_folder_on_both_branches_lands_one_link(
    new_lore_repo, merged_branch
):
    """Both branches replacing the folder with the same link merge with no
    conflict into one link, which a clone holds and a merge after it keeps."""
    parent, source = folder_replaced_by_a_link(new_lore_repo)
    pin = link_pin(parent, source.get_id())
    parent.branch_switch("main")
    replace_folder_with_a_link(parent, source)
    current = "main" if merged_branch == "feature" else "feature"
    parent.branch_switch(current)
    head_before = parent.branch_info().local_latest

    output = parent.branch_merge_start(
        merged_branch, message=f"Merge {merged_branch}", json=True
    )
    parent.push()

    assert conflicted_count(output) == 0, f"the merge must not conflict, got:\n{output}"
    assert parent.branch_info().local_latest != head_before, "the merge must commit"
    assert registered_links(parent) == {"shared": source.get_id()}, (
        "the merge must hold the one link"
    )
    assert_holds_link(parent, source, pin)
    assert_verifies(parent)
    clone = parent.clone(branch=current)
    assert registered_links(clone) == {"shared": source.get_id()}, (
        "a fresh clone must hold the one link"
    )
    assert clone.compare_file(source, "shared/a.txt", "a.txt"), (
        "a fresh clone must serve the linked repository's content at the mount"
    )

    output = parent.branch_merge_start(merged_branch, message="Merge again", json=True)
    assert conflicted_count(output) == 0, (
        f"a second merge must not conflict, got:\n{output}"
    )
    assert registered_links(parent) == {"shared": source.get_id()}, (
        "a second merge must keep the one link"
    )
    assert_holds_link(parent, source, pin)


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("differ", "resolution"),
    [("pin", "theirs"), ("flags", "mine"), ("mount", "theirs"), ("added", "mine")],
)
def test_merge_of_the_same_repository_linked_otherwise_on_both_branches_conflicts_at_its_row(
    new_lore_repo, differ, resolution
):
    """Both branches putting a link to one repository in place of a folder, or
    where nothing stood, at other pins, with other flags or mounting another
    subtree, conflict at the link's row alone, which either side settles and the
    commit carries."""
    fixed = differ in ("pin", "added")
    if differ == "added":
        parent = make_repo(new_lore_repo, {"root.txt": "root\n"})
        source = make_repo(new_lore_repo, {"a.txt": "a\n", "b.txt": "b\n"})
        parent.branch_create("feature")
        add_a_link(parent, source, disable_branching=True)
    else:
        parent, source = folder_replaced_by_a_link(
            new_lore_repo, disable_branching=fixed
        )
    theirs = shared_link_row(parent)
    parent.branch_switch("main")
    if differ in ("pin", "added"):
        source.write_commit_push("Second revision", {"a.txt": "a second\n"})
    if differ == "mount":
        source.write_commit_push("Add a subtree", {"sub/c.txt": "c\n"})
    put_link = add_a_link if differ == "added" else replace_folder_with_a_link
    put_link(
        parent,
        source,
        source_path="/sub" if differ == "mount" else "/",
        disable_branching=differ != "mount",
    )
    mine = shared_link_row(parent)
    assert mine != theirs, "the branches must link the repository otherwise"

    output = parent.branch_merge_start("feature", message="Merge feature", json=True)

    assert conflicted_count(output) == 0, f"the tree must not conflict, got:\n{output}"
    assert link_row_conflicts(parent) == ["shared"], (
        "the merge must conflict at the row"
    )
    if resolution == "mine":
        parent.branch_merge_resolve_mine("shared")
        expected = mine
    else:
        parent.branch_merge_resolve_theirs("shared")
        expected = theirs
    parent.commit("Merge feature")
    assert_nothing_staged(parent, "the merge must commit")
    parent.push()

    assert registered_links(parent) == {"shared": source.get_id()}, (
        "the branch must hold the one link"
    )
    assert shared_link_row(parent) == expected, (
        f"the link must hold the {resolution} side's row"
    )
    assert_holds_link(parent, source, expected[0])
    assert_verifies(parent)


@pytest.mark.smoke
def test_merge_of_the_same_link_following_each_branch_in_place_of_a_folder_lands_the_later_pin(
    new_lore_repo,
):
    """Both branches replacing the folder with a link to one repository that
    follows the branch, at two pins, merge with no conflict, leaving the later
    pin, which holds the other."""
    parent, source = folder_replaced_by_a_link(new_lore_repo)
    parent.branch_switch("main")
    source.write_commit_push("Second revision", {"a.txt": "a second\n"})
    replace_folder_with_a_link(parent, source)
    later = link_pin(parent, source.get_id())

    output = parent.branch_merge_start("feature", message="Merge feature", json=True)

    assert conflicted_count(output) == 0, f"the merge must not conflict, got:\n{output}"
    assert_nothing_staged(parent, "the merge must commit")
    assert_holds_link(parent, source, later)


@pytest.mark.smoke
def test_push_of_the_same_repository_linked_at_another_pin_in_place_of_a_folder_is_refused(
    new_lore_repo,
):
    """A push that replaced the folder with a link to the repository another
    push linked there at another pin is refused rather than merged on the
    server, which would drop its pin, and the branch keeps the first."""
    parent = make_repo(new_lore_repo, {"root.txt": "root\n", **SHARED_FOLDER})
    source = make_repo(new_lore_repo, {"a.txt": "a\n", "b.txt": "b\n"})
    other = parent.clone()
    replace_folder_with_a_link(parent, source, disable_branching=True)
    first = link_pin(parent, source.get_id())
    source.write_commit_push("Second revision", {"a.txt": "a second\n"})
    other.rmtree("shared")
    other.stage("shared", scan=True)
    other.link_add("shared", source.get_id(), "/", disable_branching=True)
    other.commit("Replace shared/ with a link")

    with pytest.raises(LoreException) as refused:
        other.push(fast_forward_merge=True)

    assert refused.value.returncode == 41, (
        "the server's refusal exits with BranchAdvanced"
    )
    assert committed_link_pin(parent, source.get_id()) == first, (
        "the branch must keep the first push's pin"
    )


@pytest.mark.smoke
def test_merge_into_refuses_the_same_repository_linked_at_two_pins_in_a_linked_repository(
    new_lore_repo,
):
    """`merge into` refuses a merge whose linked repository, which the branch
    adds, replaced a folder with a link to one repository at two pins on the
    two branches, which it has no row conflict to settle, before pushing
    either."""
    parent = make_repo(new_lore_repo, {"root.txt": "root\n"})
    linked = make_repo(new_lore_repo, SHARED_FOLDER)
    nested = make_repo(new_lore_repo, {"a.txt": "a\n", "b.txt": "b\n"})
    parent.branch_create("feature")
    add_a_link(parent, linked, link_path="outer")
    parent.rmtree("outer/shared")
    parent.stage("outer/shared", scan=True)
    parent.link_add("outer/shared", nested.get_id(), "/", disable_branching=True)
    parent.commit("Replace outer/shared/ with a link")
    parent.push()
    parent.branch_switch("main")
    parent.write_commit_push("Change on main", {"root.txt": "root on main\n"})
    parent.branch_switch("feature")
    parent.branch_merge_start("main", message="Merge main")
    parent.push()
    nested.write_commit_push("Second revision", {"a.txt": "a second\n"})
    replace_folder_with_a_link(linked, nested, disable_branching=True)
    parent_main = parent.branch_info("main").remote_latest
    linked_main = linked.branch_info("main").remote_latest

    with pytest.raises(NotSupportedError):
        parent.branch_merge_into("main", message="Merge feature into main")

    assert parent.branch_info("main").remote_latest == parent_main
    assert linked.branch_info("main").remote_latest == linked_main


@pytest.mark.smoke
def test_revert_of_a_link_add_removes_the_link(new_lore_repo):
    """Reverting the revision that added a link removes the mount and its
    registry row."""
    parent, _source = make_parent_with_link(new_lore_repo, "linked/repo")

    parent.revision_revert(parent.branch_info().local_latest)
    parent.push()

    assert_nothing_staged(parent)
    for repo in (parent, parent.clone()):
        assert registered_links(repo) == {}
        assert not repo.path_exists("linked/repo")
        assert repo.file_exists(DEFAULT_PARENT_FILE), "the revert must keep the rest"


@pytest.mark.smoke
@pytest.mark.xfail(
    strict=True,
    raises=AssertionError,
    reason="cherry-pick and revert drop the part of a revision inside a link",
)
@pytest.mark.parametrize("operation", ["cherry_pick", "revert"])
def test_cherry_pick_and_revert_apply_the_part_inside_a_link(new_lore_repo, operation):
    """Picking or reverting a revision that changed a file inside a link and one
    outside it applies both."""
    link_path = "linked/repo"
    parent, _source = make_parent_with_link(
        new_lore_repo, link_path, {"a.txt": "a\n"}, {"root.txt": "root\n"}
    )
    parent.branch_create("feature")
    revision = push_revision(
        parent,
        "Edit inside and outside the link",
        {f"{link_path}/a.txt": "a on feature\n", "root.txt": "root on feature\n"},
    )

    if operation == "cherry_pick":
        parent.branch_switch("main")
        parent.revision_cherry_pick(revision)
        outside, inside = "root on feature\n", "a on feature\n"
    else:
        parent.revision_revert(revision)
        outside, inside = "root\n", "a\n"

    fail_unless_holds(parent, "root.txt", outside)
    assert read_text(parent, f"{link_path}/a.txt") == inside, (
        "the part inside the link must be applied"
    )


@pytest.mark.smoke
@pytest.mark.parametrize("folder_on", ["main", "feature"])
def test_a_type_change_inside_a_link_conflicts_and_refuses_the_folder(
    new_lore_repo, folder_on
):
    """A folder on one branch meets a file at the same path inside a link on
    the other, and the merge conflicts there. A resolve that would place or
    keep the folder is refused. With the folder on `feature` taking the file on
    `main` commits it; with the folder on `main` aborting restores the link's
    pin and the folder."""
    link_path = "linked/repo"
    conflicted = f"{link_path}/x"
    parent, source = make_parent_with_link(
        new_lore_repo, link_path, {"base.txt": "base\n"}, {"root.txt": "root\n"}
    )
    folder = {f"{conflicted}/y.txt": "y\n"}
    file = {conflicted: "x is a file\n"}

    diverge(
        parent,
        folder if folder_on == "feature" else file,
        folder if folder_on == "main" else file,
        branch="feature",
    )
    pin_before = link_pin(parent, source.get_id())

    parent.branch_merge_start("feature", message="Merge feature", check=False)
    assert parent.unresolved_paths() == {conflicted}, (
        "the merge must conflict at the type change inside the link"
    )

    with pytest.raises(NotSupportedError):
        parent.branch_merge_resolve_theirs(conflicted)
    assert parent.unresolved_paths() == {conflicted}, (
        "a refused resolve must leave the conflict unresolved"
    )

    if folder_on == "feature":
        parent.branch_merge_resolve_mine(conflicted)
        parent.commit("Merge feature")
        parent.push()

        clone = parent.clone(branch="main")
        assert read_text(clone, conflicted) == "x is a file\n", (
            "a fresh clone of the merged revision must hold the file"
        )
    else:
        with pytest.raises(NotSupportedError):
            parent.branch_merge_resolve(conflicted)
        parent.branch_merge_abort()

        assert link_pin(parent, source.get_id()) == pin_before, (
            "aborting the merge must restore the link's pin"
        )
        assert parent.file_exists(f"{conflicted}/y.txt"), (
            "aborting the merge must restore the folder"
        )


@pytest.mark.smoke
def test_abort_restores_a_link_holding_a_nested_link(new_lore_repo):
    """Aborting a merge that conflicts inside a linked repository which holds a
    link of its own restores both pins and the conflicted file, and leaves the
    nested link's content in place."""
    b_mount, nested_mount = "b", "b/sub/c"
    parent, repo_b = make_parent_with_link(
        new_lore_repo, b_mount, {"b-root.txt": "base\n"}
    )
    repo_c = make_repo(new_lore_repo, {"c-data/inner.txt": "inner\n"})
    conflicted = f"{b_mount}/b-root.txt"

    # Branch creation does not make the branch in a nested linked repository, which pushing a
    # branch created over a nested link needs, so the nested link is added once branched.
    parent.branch_create("feature")
    parent.write_commit_push("Change B on feature", {conflicted: "theirs\n"})
    parent.branch_switch("main")
    add_a_link(parent, repo_c, link_path=nested_mount)
    head_before = push_revision(parent, "Change B on main", {conflicted: "mine\n"})
    pins_before = {
        repo.get_id(): link_pin(parent, repo.get_id()) for repo in (repo_b, repo_c)
    }

    output = parent.branch_merge_start(
        "feature", message="Merge feature", check=False, json=True
    )
    assert conflicted_count(output) == 1, (
        f"the merge must report the conflict inside the link, got:\n{output}"
    )

    parent.branch_merge_abort()

    assert parent.branch_info().local_latest == head_before, (
        "aborting the merge must leave the branch on its pre-merge revision"
    )
    pins_after = {repo_id: link_pin(parent, repo_id) for repo_id in pins_before}
    assert pins_after == pins_before, "aborting the merge must restore every pin"
    assert read_text(parent, conflicted) == "mine\n", (
        "aborting the merge must restore the conflicted file"
    )
    assert_crr_clean(
        parent,
        expected_files_present=[f"{nested_mount}/c-data/inner.txt"],
        expected_files_absent=[],
        expected_links={b_mount: repo_b.get_id(), nested_mount: repo_c.get_id()},
    )


@pytest.mark.smoke
@pytest.mark.parametrize("link_only", [False, True], ids=["merge", "link"])
@pytest.mark.parametrize("resolve", [None, "theirs", "marked"])
def test_abort_restores_a_conflict_inside_a_link_mounted_from_a_folder(
    new_lore_repo, link_only, resolve
):
    """Aborting a merge, or only its link's merge, that conflicts inside a link mounted from a
    folder restores the conflicted file from the folder and the link's pin, and leaves no copy
    of either side, whether or not the conflict was resolved first."""
    link_path = "linked/repo"
    parent, source = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"src/data.txt": "base\n", "data.txt": "outside the mount\n"},
        source_path="src",
    )
    conflicted = f"{link_path}/data.txt"

    diverge(parent, {conflicted: "theirs\n"}, {conflicted: "mine\n"}, branch="feature")
    pin_before = link_pin(parent, source.get_id())

    parent.branch_merge_start("feature", message="Merge feature", check=False)
    assert parent.unresolved_paths() == {conflicted}, (
        "the merge must conflict on the file both branches changed inside the link"
    )
    if resolve == "theirs":
        parent.branch_merge_resolve_theirs(conflicted)
    elif resolve == "marked":
        parent.write_files({conflicted: "merged\n"})
        parent.branch_merge_resolve(conflicted)

    parent.branch_merge_abort(link=link_path if link_only else None)

    assert link_pin(parent, source.get_id()) == pin_before, (
        "aborting the merge must restore the link's pin"
    )
    assert mount_listing(parent, link_path) == ["data.txt"]
    assert read_text(parent, conflicted) == "mine\n", (
        "aborting the merge must restore the conflicted file"
    )


@pytest.mark.smoke
@pytest.mark.parametrize("staging", [True, False], ids=["stage", "mark"])
def test_resolving_the_whole_tree_reaches_into_links(new_lore_repo, staging):
    """Resolving the whole tree, staging a side or marking what is on disk
    resolved, resolves a conflict inside a link mounted from a folder and, once
    the merge is started again to merge the parent, one in the parent, and
    passes over a link the merge did not touch."""
    link_path = "linked/repo"
    parent, _source = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"src/data.txt": "base\n", "data.txt": "outside the mount\n"},
        {"root.txt": "base\n"},
        source_path="src",
    )
    untouched = make_repo(new_lore_repo, {"other.txt": "other\n"})
    add_a_link(parent, untouched, link_path="vendor/other")
    untouched_pin = link_pin(parent, untouched.get_id())
    conflicted = ["root.txt", f"{link_path}/data.txt"]
    expected = "mine\n" if staging else "merged\n"

    def resolve_whole_tree(path: str) -> None:
        if staging:
            parent.branch_merge_resolve_mine(".")
        else:
            parent.write_files({path: expected})
            parent.branch_merge_resolve(".")

    diverge(
        parent,
        dict.fromkeys(conflicted, "theirs\n"),
        dict.fromkeys(conflicted, "mine\n"),
        branch="feature",
    )

    # A conflicted link merge holds back the parent's merge until it is resolved.
    parent.branch_merge_start("feature", message="Merge feature", check=False)
    _assert_status_and_conflicts_list_name(parent, [f"{link_path}/data.txt"])
    parent.branch_merge_start("feature", message="Merge feature", check=False)
    assert parent.unresolved_paths() == {f"{link_path}/data.txt"}, (
        "starting the merge again must stop while the link holds a conflict"
    )
    resolve_whole_tree(f"{link_path}/data.txt")

    parent.branch_merge_start("feature", message="Merge feature", check=False)
    assert parent.unresolved_paths() == {"root.txt"}, (
        "starting the merge again must conflict on the file both branches changed"
    )
    resolve_whole_tree("root.txt")
    parent.commit("Merge feature")
    parent.push()

    clone = parent.clone(branch="main")
    for path in conflicted:
        assert read_text(clone, path) == expected, (
            f"the merged revision must hold the resolution of {path}"
        )
    assert link_pin(clone, untouched.get_id()) == untouched_pin, (
        "the untouched link must keep its pin"
    )


@pytest.mark.smoke
def test_resolving_a_file_against_a_folder_holding_a_link_is_refused(new_lore_repo):
    """A file on one branch meets a folder holding a link on the other. Taking
    the file, which would remove the link with the folder, is refused and keeps
    the link's content at its mount; aborting keeps the link."""
    parent = make_repo(new_lore_repo, {"root.txt": "root\n"})
    source = make_repo(new_lore_repo, {"link-file.txt": "from link\n"})

    parent.branch_create("feature")
    parent.write_commit_push("Add a file", {"thing": "a plain file\n"})

    parent.branch_switch("main")
    add_a_link(parent, source, link_path="thing/lib")

    parent.branch_merge_start("feature", message="Merge feature", check=False)
    assert parent.unresolved_paths() == {"thing"}, (
        "the merge must conflict at the path both branches added"
    )

    with pytest.raises(NotSupportedError):
        parent.branch_merge_resolve_theirs("thing")
    assert parent.unresolved_paths() == {"thing"}, (
        "a refused resolve must leave the conflict unresolved"
    )
    assert parent.compare_file(source, "thing/lib/link-file.txt", "link-file.txt"), (
        "a refused resolve must leave the link's content at its mount"
    )

    parent.branch_merge_abort()
    assert registered_links(parent) == {"thing/lib": source.get_id()}, (
        "aborting must keep the link"
    )


@pytest.mark.smoke
def test_a_refused_resolve_keeps_the_resolution_inside_a_link_named_with_it(
    new_lore_repo,
):
    """Resolving a conflict inside a link together with a file meeting a link
    elsewhere, edited since, is refused as a whole: the conflict inside the link
    keeps the resolution it had and the link keeps the pin the merge staged."""
    link_path = "linked/repo"
    parent, source = make_parent_with_link(
        new_lore_repo, link_path, {"data.txt": "base\n"}, {"root.txt": "root\n"}
    )
    other = make_repo(new_lore_repo, {"other.txt": "other\n"})

    parent.branch_create("feature")
    parent.write_files({f"{link_path}/data.txt": "theirs\n"})
    parent.stage(scan=True)
    parent.link_add("other", other.get_id(), "/")
    parent.commit("Change a file inside the link and add another link")
    parent.push()

    parent.branch_switch("main")
    parent.write_files({f"{link_path}/data.txt": "mine\n", "other": "a plain file\n"})
    parent.stage(scan=True)
    parent.commit("Change the same file and add a file where the other link lives")
    parent.push()

    # A conflicted link merge holds back the parent's merge until it is resolved.
    parent.branch_merge_start("feature", message="Merge feature", check=False)
    assert parent.unresolved_paths() == {f"{link_path}/data.txt"}, (
        "the merge must conflict on the file both branches changed inside the link"
    )
    parent.branch_merge_resolve_mine(link_path)

    parent.branch_merge_start("feature", message="Merge feature", check=False)
    assert parent.unresolved_paths() == {"other"}, (
        "starting the merge again must conflict at the path both branches added"
    )
    pin_before = link_pin(parent, source.get_id())
    content_before = read_text(parent, f"{link_path}/data.txt")

    parent.write_files({"other": "a plain file edited\n"})
    with pytest.raises(LocalChanges):
        parent.branch_merge_resolve_theirs([f"{link_path}/data.txt", "other"])

    assert link_pin(parent, source.get_id()) == pin_before, (
        "a refused resolve must leave the link's pin as the merge staged it"
    )
    assert read_text(parent, f"{link_path}/data.txt") == content_before, (
        "a refused resolve must leave the resolution inside the link on disk"
    )
    assert "other" in parent.unresolved_paths(), (
        "a refused resolve must leave the conflict unresolved"
    )


@pytest.mark.smoke
def test_link_merge_of_divergent_history_keeps_the_remote_history_off_a_local_file(
    new_lore_repo,
):
    """
    Both sides of a branch add a file inside a link after they diverge, and each takes the
    same node ID in the linked repository. Merging the branch's remote latest with links
    builds the link's merge from the local pin, and the remote's addition is not recorded
    on the local file, whose history is its own addition.
    """
    link_path = "linked/repo"
    repo, link_repo = make_parent_with_link(
        new_lore_repo, link_path, {"a.txt": "a\n"}, {"p.txt": "p\n"}
    )
    clone = repo.clone()

    repo.write_files({f"{link_path}/remote.txt": "remote\n"})
    repo.stage(f"{link_path}/remote.txt")
    repo.commit("Add a remote file in the link", non_interactive=True)
    repo.push()

    clone.write_files({f"{link_path}/local.txt": "local\n"})
    clone.stage(f"{link_path}/local.txt")
    clone.commit("Add a local file in the link", non_interactive=True, local=True)
    local_pin = link_pin(clone, link_repo.get_id())

    clone.branch_merge(
        "main", message="Merge divergent history with links", non_interactive=True
    )

    history = parse_jsonl(
        clone.file_history(f"{link_path}/local.txt", json=True), "fileHistory"
    )
    assert [(e["revision"], e["path"], e["action"]) for e in history] == [
        (local_pin, "local.txt", "add")
    ]


@pytest.mark.smoke
def test_sync_of_divergent_history_records_a_link_the_local_history_repins(new_lore_repo):
    """
    A sync merging the remote latest into divergent local history that repins a link records the
    link's new pin, its change from the first parent, as a change of the link node.
    """
    link_path = "linked/repo"
    repo, link_repo = make_parent_with_link(
        new_lore_repo, link_path, {"a.txt": "a\n"}, {"p.txt": "p\n"}
    )
    clone = repo.clone()
    pin = push_revision(
        link_repo.clone(), "Advance the linked repository", {"b.txt": "b\n"}
    )
    repo.write_commit_push("Add a remote file", {"remote.txt": "remote\n"})

    clone.link_update(link_path, pin=pin)
    clone.commit("Repin the link", non_interactive=True, local=True)
    clone.sync()

    deltas = parse_jsonl(
        clone.revision_info(delta=True, json=True, offline=True), "revisionInfoDelta"
    )
    assert [
        (delta["action"], delta["path"], delta["flagModify"])
        for delta in deltas
        if delta["path"] == link_path
    ] == [("keep", link_path, True)], deltas


@pytest.mark.smoke
def test_link_merge_of_divergent_history_records_the_change_from_the_remote_pin(
    new_lore_repo,
):
    """
    Merging a branch's divergent history with links builds the link's merge revision from the
    local pin, and the link's merge revision records, as its delta, its change from its first
    parent, the pin the remote holds: the local addition, and not the remote's, which that pin
    holds.
    """
    link_path = "linked/repo"
    repo, link_repo = make_parent_with_link(
        new_lore_repo, link_path, {"a.txt": "a\n"}, {"p.txt": "p\n"}
    )
    clone = repo.clone()

    repo.write_files({f"{link_path}/remote.txt": "remote\n"})
    repo.stage(f"{link_path}/remote.txt")
    repo.commit("Add a remote file in the link", non_interactive=True)
    repo.push()

    clone.write_files({f"{link_path}/local.txt": "local\n"})
    clone.stage(f"{link_path}/local.txt")
    clone.commit("Add a local file in the link", non_interactive=True, local=True)
    clone.branch_merge(
        "main", message="Merge divergent history with links", non_interactive=True
    )
    clone.push()

    link_repo.sync()
    deltas = parse_jsonl(
        link_repo.revision_info(delta=True, json=True, offline=True), "revisionInfoDelta"
    )
    assert [
        (delta["action"], delta["path"]) for delta in deltas if delta["flagFile"]
    ] == [("add", "local.txt")], deltas


# ---------------------------------------------------------------------------
# Local work inside a link: a link merge verifies each path where the mount
# materializes it, and refuses to overwrite it as a plain merge does.
# ---------------------------------------------------------------------------


@pytest.mark.smoke
@pytest.mark.parametrize(
    "nested, source_path, link_files, incoming, local",
    [
        pytest.param(
            False,
            "/",
            {"a.txt": "base\n"},
            {"a.txt": "theirs\n"},
            "a.txt",
            id="changed-file",
        ),
        pytest.param(
            False,
            "sub",
            {"sub/a.txt": "base\n"},
            {"a.txt": "theirs\n"},
            "a.txt",
            id="changed-file-subtree-mount",
        ),
        pytest.param(
            True,
            "/",
            {"a.txt": "base\n"},
            {"a.txt": "theirs\n"},
            "a.txt",
            id="changed-file-nested-link",
        ),
        pytest.param(
            False,
            "/",
            {"item/inner.txt": "base\n"},
            {"item": "theirs\n"},
            "item/inner.txt",
            id="folder-replaced-by-file",
        ),
        pytest.param(
            False,
            "/",
            {"keep.txt": "keep\n"},
            {"b.txt": "theirs\n"},
            "b.txt",
            id="untracked-file-added",
        ),
    ],
)
def test_link_merge_start_refuses_local_work_inside_the_link(
    new_lore_repo, nested, source_path, link_files, incoming, local
):
    """`merge start` refuses a merge that would overwrite a local edit or an untracked file
    inside a link and starts nothing, so it merges once the local work is reset.

    `incoming` is written below the mount on main, the merged branch, replacing a folder
    where it names a file; `local` is the path below the mount edited on disk first.
    """
    if nested:
        repo, _ = make_parent_with_link(
            new_lore_repo, "linked/repo", {"outer.txt": "o\n"}
        )
        mount = "linked/repo/inner"
        inner = make_repo(new_lore_repo, link_files)
        add_a_link(repo, inner, source_path, link_path=mount)
    else:
        mount = "linked/repo"
        repo, _ = make_parent_with_link(
            new_lore_repo, mount, link_files, source_path=source_path
        )

    # The change lands on main from a clone, so `repo` never switches across it.
    repo.branch_create("feature-branch")
    upstream = repo.clone(branch="main")
    for path in incoming:
        upstream.rmtree(f"{mount}/{path}")
    upstream.write_files(
        {f"{mount}/{path}": content for path, content in incoming.items()}
    )
    upstream.stage(scan=True)
    upstream.commit("Change inside the link")
    upstream.push()

    edited = f"{mount}/{local}"
    repo.write_files({edited: "local edit\n"})

    with pytest.raises(LocalChanges):
        repo.branch_merge_start("main", message="Merge main")
    assert read_text(repo, edited) == "local edit\n", (
        f"{edited} should keep the local edit"
    )

    repo.reset(edited, purge=True)
    repo.branch_merge_start("main", no_commit=True)
    for path, content in incoming.items():
        assert read_text(repo, f"{mount}/{path}") == content, (
            f"{mount}/{path} should hold the merge"
        )


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason="Windows holds no executable bit")
def test_merge_refused_at_a_link_pin_leaves_the_bits(new_lore_repo):
    """`merge start` refused at its check of a fixed link's pin, for a local edit inside the
    link, changes no executable bit there: a file the pin's move gives the bit, whose content
    the working tree holds, keeps its mode. With the edit reset, the merge gives it the bit."""
    repo = make_repo(new_lore_repo, {"main.txt": "base\n"})
    fixed = make_repo(new_lore_repo, {"a.txt": "base\n", "tool.sh": "tool\n"})
    add_a_link(repo, fixed, link_path="linked/fixed", disable_branching=True)

    repo.branch_create("feature-branch")
    fixed.write_files({"a.txt": "theirs\n"})
    os.chmod(os.path.join(fixed.path, "tool.sh"), 0o755)
    fixed.stage(["a.txt", "tool.sh"])
    fixed.commit("Change the fixed link")
    fixed.push()
    upstream = repo.clone(branch="main")
    upstream.link_update("linked/fixed")
    upstream.write_files({"main.txt": "theirs\n"})
    upstream.stage(["main.txt"])
    upstream.commit("Move the fixed link's pin")
    upstream.push()

    repo.write_files({"linked/fixed/a.txt": "local edit\n"})
    tool = os.path.join(repo.path, "linked/fixed/tool.sh")

    with pytest.raises(LocalChanges):
        repo.branch_merge_start("main", message="Merge main")
    mode = os.stat(tool).st_mode
    assert not mode & stat.S_IXUSR, f"{mode:o}"

    repo.reset("linked/fixed/a.txt", purge=True)
    repo.branch_merge_start("main", message="Merge main")
    mode = os.stat(tool).st_mode
    assert mode & stat.S_IXUSR, f"{mode:o}"


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason="Windows holds no executable bit")
@pytest.mark.parametrize("edited", ["one", "two"])
def test_merge_refused_at_another_link_pin_leaves_the_bits(new_lore_repo, edited):
    """`merge start` refused at its check of one fixed link's pin, for a local edit inside that
    link, changes no executable bit in another fixed link whose pin's move only gives a file the
    bit, whichever of the two the check reaches first. With the edit reset, the merge gives the
    file the bit."""
    names = ("one", "two")
    repo, link_repos = make_parent_with_links(
        new_lore_repo,
        {f"linked/{name}": {"a.txt": "base\n", "tool.sh": "tool\n"} for name in names},
        {"main.txt": "base\n"},
        disable_branching=True,
    )
    links = dict(zip(names, link_repos))

    repo.branch_create("feature-branch")
    moved = "two" if edited == "one" else "one"
    links[edited].write_commit_push("Edit the file", {"a.txt": "theirs\n"})
    os.chmod(os.path.join(links[moved].path, "tool.sh"), 0o755)
    links[moved].stage(["tool.sh"])
    links[moved].commit("Give the tool the executable bit")
    links[moved].push()
    upstream = repo.clone(branch="main")
    for name in links:
        upstream.link_update(f"linked/{name}")
    upstream.write_files({"main.txt": "theirs\n"})
    upstream.stage(["main.txt"])
    upstream.commit("Move both fixed links' pins")
    upstream.push()

    repo.write_files({f"linked/{edited}/a.txt": "local edit\n"})
    tool = os.path.join(repo.path, f"linked/{moved}/tool.sh")

    with pytest.raises(LocalChanges):
        repo.branch_merge_start("main", message="Merge main")
    mode = os.stat(tool).st_mode
    assert not mode & stat.S_IXUSR, f"{mode:o}"

    repo.reset(f"linked/{edited}/a.txt", purge=True)
    repo.branch_merge_start("main", message="Merge main")
    mode = os.stat(tool).st_mode
    assert mode & stat.S_IXUSR, f"{mode:o}"


@pytest.mark.smoke
@pytest.mark.parametrize(
    "edited",
    ["linked/b/a.txt", "main.txt", "linked/fixed/a.txt"],
    ids=["second-link", "main-repository", "fixed-link-pin"],
)
def test_merge_start_refuses_local_work_before_merging_any_link(new_lore_repo, edited):
    """`merge start` checks every link, the main repository and the pins it carries before
    merging any of them, so local work in one refuses the merge with nothing merged, and it
    merges once the local work is reset."""
    repo, _ = make_parent_with_link(
        new_lore_repo, "linked/a", {"a.txt": "base\n"}, {"main.txt": "base\n"}
    )
    second = make_repo(new_lore_repo, {"a.txt": "base\n"})
    repo.link_add("linked/b", second.get_id(), "/")
    fixed = make_repo(new_lore_repo, {"a.txt": "base\n"})
    repo.link_add("linked/fixed", fixed.get_id(), "/", disable_branching=True)
    repo.commit("Add a second link and a fixed link")
    repo.push()

    repo.branch_create("feature-branch")
    fixed.write_commit_push("Change the fixed link", {"a.txt": "theirs\n"})
    upstream = repo.clone(branch="main")
    upstream.link_update("linked/fixed")
    upstream.write_files(
        {path: "theirs\n" for path in ["linked/a/a.txt", "linked/b/a.txt", "main.txt"]}
    )
    upstream.stage(scan=True)
    upstream.commit("Change both links, the main repository and the fixed link's pin")
    upstream.push()
    changed = ["linked/a/a.txt", "linked/b/a.txt", "main.txt", "linked/fixed/a.txt"]

    repo.write_files({edited: "local edit\n"})

    with pytest.raises(LocalChanges):
        repo.branch_merge_start("main", message="Merge main")
    for path in changed:
        expected = "local edit\n" if path == edited else "base\n"
        assert read_text(repo, path) == expected, f"{path} should hold {expected!r}"

    repo.reset(edited, purge=True)
    repo.branch_merge_start("main", message="Merge main")
    for path in changed:
        assert read_text(repo, path) == "theirs\n", f"{path} should hold the merge"


@pytest.mark.smoke
@pytest.mark.parametrize("linked_branch", ["ahead", "behind"])
def test_link_merge_takes_the_revision_the_merged_branch_pins(
    new_lore_repo, linked_branch
):
    """A merge brings into a following link what the merged branch pins, where its linked branch
    has moved past that pin since, or where the remote holds it behind an unpushed pin."""
    link_path = "linked/repo"
    repo, source_repo = make_parent_with_link(
        new_lore_repo, link_path, {"base.txt": "base\n"}
    )
    repo.branch_create("feature-branch")
    commit_through_mount(repo, {"pinned.txt": "pinned\n"}, link_path)
    repo.push()
    pinned = {"base.txt": "base\n", "pinned.txt": "pinned\n"}
    if linked_branch == "ahead":
        source_repo.branch_switch("feature-branch")
        source_repo.write_commit_push("Past the pin", {"unpinned.txt": "unpinned\n"})
    else:
        commit_through_mount(repo, {"unpushed.txt": "unpushed\n"}, link_path)
        pinned["unpushed.txt"] = "unpushed\n"
    repo.branch_switch("main")
    commit_through_mount(repo, {"main.txt": "main\n"}, link_path)
    repo.push()

    repo.branch_merge("feature-branch", message="Merge feature-branch")
    repo.push()

    assert_link_holds(repo, link_path, {**pinned, "main.txt": "main\n"})
    assert (
        link_pin(repo, source_repo.get_id())
        == source_repo.branch_info("main").remote_latest
    )


# ---------------------------------------------------------------------------
# A merge of the parent stages nothing below a mount: a change inside a linked
# repository reaches the parent only as that link's own merge or its pin.
# ---------------------------------------------------------------------------

BESIDE = "vendor/one"
MIRROR = "v-m"


def staged_changes(repo: Lore) -> list[tuple[str, str]]:
    """The path and action of every change `status` reports staged, sorted."""
    return sorted(
        (entry["path"], entry["action"])
        for entry in parse_status_json(repo.status(json=True))
    )


def link_beside_a_mirror(
    new_lore_repo, folder: str = "lib", **mirror_link_kwargs
) -> tuple[Lore, str]:
    """The parent linking `lib` of a repository holding `lib/one.txt` at `BESIDE`, then `folder`
    of a repository holding `x.txt` there at `MIRROR`. Its latest revision adds `y.txt` beside
    `x.txt`. Returns the parent and the revision before that one."""
    inside = f"{folder}/" if folder else ""
    beside = make_repo(new_lore_repo, {"lib/one.txt": "one\n"})
    mirrored = make_repo(new_lore_repo, {f"{inside}x.txt": "x\n"})
    without_y = mirrored.branch_info().local_latest
    with_y = push_revision(mirrored, "Add y", {f"{inside}y.txt": "y\n"})
    parent = make_repo(new_lore_repo, {DEFAULT_PARENT_FILE: "baseline\n"})
    parent.link_add(BESIDE, beside.get_id(), "lib")
    if mirror_link_kwargs.get("disable_branching"):
        mirror_link_kwargs["pin"] = with_y
    parent.link_add(MIRROR, mirrored.get_id(), folder or "/", **mirror_link_kwargs)
    parent.commit("Add links")
    parent.push()
    return parent, without_y


@pytest.mark.smoke
@pytest.mark.parametrize("shape", ["into-a-branch", "fixed", "root-mount"])
def test_a_merge_pinning_a_link_back_stages_the_pin_alone(new_lore_repo, shape):
    """A merge of a branch that pins a link back before a file it adds at the top of its mount
    stages that link's pin alone, also for a fixed link and for a link mounting its repository's
    root. The link beside it and the parent's files stay."""
    parent, without_y = link_beside_a_mirror(
        new_lore_repo,
        folder="" if shape == "root-mount" else "lib",
        disable_branching=shape == "fixed",
    )
    target = "main"
    if shape == "into-a-branch":
        target = "feat"
        parent.branch_create(target)
        parent.write_commit_push("Feature", {"feat.txt": "feat\n"})
        parent.branch_switch("main")
    parent.branch_create("m-pin")
    update_link(parent, MIRROR, pin=without_y)
    parent.branch_switch(target)
    expected = {
        path: content
        for path, content in parent.read_files().items()
        if path != f"{MIRROR}/y.txt"
    }

    parent.branch_merge_start("m-pin", no_commit=True)

    assert staged_changes(parent) == [(MIRROR, "keep")]
    parent.commit("Merge m-pin")
    parent.push()
    fresh = parent.clone(branch=target)
    assert source_paths_by_link_path(fresh) == {
        BESIDE: "lib",
        MIRROR: "/" if shape == "root-mount" else "lib",
    }
    assert mounted_files(fresh, BESIDE) == {"one.txt": "one\n"}
    assert fresh.read_files() == expected


@pytest.mark.smoke
def test_a_merge_into_pinning_a_link_back_lands_the_pin_alone(new_lore_repo):
    """`merge into` main of a branch that pins a link back before a file it adds at the top of
    its mount lands that pin alone on main, and leaves the link beside it and the parent's files
    as they were."""
    parent, without_y = link_beside_a_mirror(new_lore_repo)
    expected = {
        path: content
        for path, content in parent.read_files().items()
        if path != f"{MIRROR}/y.txt"
    }
    parent.branch_create("m-pin")
    update_link(parent, MIRROR, pin=without_y)

    parent.branch_merge_into("main", "Merge m-pin into main")

    fresh = parent.clone(branch="main")
    assert source_paths_by_link_path(fresh) == {BESIDE: "lib", MIRROR: "lib"}
    assert fresh.read_files() == expected


def delete_through_links_merged_into_a_branch(
    parent: Lore, deleted: list[str]
) -> dict[str, str]:
    """Commits a file on a new branch `feat` of `parent`, deletes `deleted` through its links on
    main, and merges main into `feat` without committing. Returns the files `feat` held before
    the merge, less `deleted`."""
    parent.branch_create("feat")
    parent.write_commit_push("Feature", {"feat.txt": "feat\n"})
    parent.branch_switch("main")
    for path in deleted:
        parent.remove_file(path)
    parent.stage(deleted, scan=True)
    parent.commit("Delete through the links")
    parent.push()
    parent.branch_switch("feat")
    expected = {
        path: content
        for path, content in parent.read_files().items()
        if path not in deleted
    }
    parent.branch_merge_start("main", no_commit=True)
    return expected


def assert_merge_of_deletes_lands(parent: Lore, deleted: list[str], expected: dict):
    """The merge `parent` holds stages exactly the deletes of `deleted`, and committed and pushed
    lands `expected` on `feat`."""
    assert staged_changes(parent) == sorted((path, "delete") for path in deleted)
    parent.commit("Merge main")
    parent.push()
    assert parent.clone(branch="feat").read_files() == expected


@pytest.mark.smoke
@pytest.mark.parametrize(
    "shape", ["collides-with-a-link", "collides-with-a-file", "two-mounts"]
)
def test_a_merge_of_deletes_through_links_stages_those_deletes_alone(new_lore_repo, shape):
    """A merge into a branch of files main deleted through links, at the top of their mounts,
    stages those deletes alone: beside another link, beside many parent files, and through two
    mounts of one repository. Every other mount and parent file stays."""
    if shape == "collides-with-a-link":
        parent, _ = link_beside_a_mirror(new_lore_repo)
        deleted = [f"{MIRROR}/y.txt"]
    elif shape == "collides-with-a-file":
        mirrored = make_repo(
            new_lore_repo, {f"lib/c{i}.txt": f"c{i}\n" for i in range(6)}
        )
        beside = make_repo(new_lore_repo, {"lib/one.txt": "one\n"})
        parent = make_repo(
            new_lore_repo, {f"f{i:02}.txt": f"f{i:02}\n" for i in range(12)}
        )
        parent.link_add(MIRROR, mirrored.get_id(), "lib")
        parent.link_add(BESIDE, beside.get_id(), "lib")
        parent.commit("Add links")
        parent.push()
        deleted = [f"{MIRROR}/c5.txt"]
    else:
        mirrored = make_repo(
            new_lore_repo,
            {"lib/x.txt": "x\n", "lib/y.txt": "y\n", "lib2/v.txt": "v\n", "lib2/w.txt": "w\n"},
        )
        parent = make_repo(
            new_lore_repo, {f"f{i:02}.txt": f"f{i:02}\n" for i in range(12)}
        )
        parent.link_add(MIRROR, mirrored.get_id(), "lib")
        parent.link_add("v-n", mirrored.get_id(), "lib2")
        parent.commit("Add links")
        parent.push()
        deleted = [f"{MIRROR}/y.txt", "v-n/w.txt"]

    expected = delete_through_links_merged_into_a_branch(parent, deleted)

    assert_merge_of_deletes_lands(parent, deleted, expected)


@pytest.mark.smoke
def test_a_merge_of_a_delete_through_a_nested_link_stages_that_delete_alone(new_lore_repo):
    """A merge into a branch of a file main deleted through a link nested in another stages that
    delete alone, and every file of the outer linked repository and its other link stays."""
    other = make_repo(new_lore_repo, {"lib/one.txt": "one\n"})
    inner = make_repo(new_lore_repo, {"lib/x.txt": "x\n", "lib/y.txt": "y\n"})
    outer = make_repo(new_lore_repo, {f"b{i:02}.txt": f"b{i:02}\n" for i in range(12)})
    outer.link_add("other", other.get_id(), "lib")
    outer.link_add("inner", inner.get_id(), "lib")
    outer.commit("Add links")
    outer.push()
    parent = make_repo(new_lore_repo, {DEFAULT_PARENT_FILE: "baseline\n"})
    parent.link_add("b", outer.get_id(), "/")
    parent.commit("Link b")
    parent.push()
    parent.branch_create("feat")
    parent.write_commit_push("Feature", {"feat.txt": "feat\n", "b/feat-b.txt": "feat-b\n"})
    parent.branch_switch("main")
    deleted = ["b/inner/y.txt"]
    parent.remove_file(deleted[0])
    parent.stage(deleted, scan=True)
    parent.commit("Delete through the nested link")
    parent.push()
    parent.branch_switch("feat")
    expected = {
        path: content
        for path, content in parent.read_files().items()
        if path not in deleted
    }

    parent.branch_merge_start("main", no_commit=True)

    assert staged_changes(parent) == [(deleted[0], "delete")]
    parent.commit("Merge main")
    parent.push()
    fresh = parent.clone(branch="feat")
    assert fresh.read_files() == expected
    assert source_paths_by_link_path(fresh)["b/other"] == "lib"


def commit_through_the_mirror(parent: Lore, operation: str, outside: dict | None = None) -> str:
    """Commits, on a branch `other` for a cherry-pick, the delete of `y.txt` at the top of `MIRROR`
    for a cherry-pick and the add of `z.txt` there for a revert, with the parent files `outside`.
    Returns the revision, with main checked out."""
    outside = outside or {}
    if operation == "cherry-pick":
        parent.branch_create("other")
        parent.remove_file(f"{MIRROR}/y.txt")
        paths = [f"{MIRROR}/y.txt"]
    else:
        parent.write_files({f"{MIRROR}/z.txt": "z\n"})
        paths = [f"{MIRROR}/z.txt"]
    parent.write_files(outside)
    parent.stage(paths + list(outside), scan=True)
    parent.commit("Change through the link")
    parent.push()
    revision = parent.branch_info().local_latest
    parent.branch_switch("main")
    return revision


def pick(parent: Lore, operation: str, revision: str, **kwargs) -> str:
    if operation == "cherry-pick":
        return parent.revision_cherry_pick(revision, no_commit=True, **kwargs)
    return parent.revision_revert(revision, no_commit=True, **kwargs)


@pytest.mark.smoke
@pytest.mark.parametrize("operation", ["cherry-pick", "revert"])
def test_a_cherry_pick_or_revert_of_changes_only_through_a_link_is_refused(
    new_lore_repo, operation
):
    """A cherry-pick of a revision that only deleted a file at the top of a mount, and a revert of
    one that only added a file there, are refused, staging nothing and leaving every link and file
    of the parent as it was."""
    parent, _ = link_beside_a_mirror(new_lore_repo)
    revision = commit_through_the_mirror(parent, operation)
    links, files = source_paths_by_link_path(parent), parent.read_files()

    with pytest.raises(NotSupportedError):
        pick(parent, operation, revision)

    assert staged_changes(parent) == []
    assert (source_paths_by_link_path(parent), parent.read_files()) == (links, files)


@pytest.mark.smoke
@pytest.mark.parametrize("operation", ["cherry-pick", "revert"])
def test_a_cherry_pick_or_revert_through_a_link_applies_the_parent_part_and_names_the_link(
    new_lore_repo, operation
):
    """A cherry-pick or revert of a revision that changed a parent file and the top of a mount
    applies the parent file alone, warning once that the link's changes are not applied, and
    leaves every link of the parent as it was."""
    parent, _ = link_beside_a_mirror(new_lore_repo)
    revision = commit_through_the_mirror(parent, operation, {"outside.txt": "outside\n"})
    links = source_paths_by_link_path(parent)

    output = pick(parent, operation, revision)

    assert_warns_once(output)
    assert MIRROR in output
    expected = "add" if operation == "cherry-pick" else "delete"
    assert staged_changes(parent) == [("outside.txt", expected)]
    assert source_paths_by_link_path(parent) == links


@pytest.mark.smoke
def test_a_restore_across_a_pin_moved_through_a_link_puts_back_the_link_and_the_parent(
    new_lore_repo,
):
    """A restore of the revision before a commit deleting a file at the top of a mount and a
    parent file beside it puts back the link's pin and both files, and keeps every other link."""
    parent, _ = link_beside_a_mirror(new_lore_repo)
    restored = parent.branch_info().local_latest
    files = parent.read_files()
    links = (source_paths_by_link_path(parent), links_by_path(parent, "revision"))
    parent.remove_file(f"{MIRROR}/y.txt")
    parent.remove_file(DEFAULT_PARENT_FILE)
    parent.stage([f"{MIRROR}/y.txt", DEFAULT_PARENT_FILE], scan=True)
    parent.commit("Delete through the link and beside it")
    parent.push()
    parent.sync(restored)

    parent.revision_restore("Restore")

    fresh = parent.clone()
    assert (source_paths_by_link_path(fresh), links_by_path(fresh, "revision")) == links
    assert fresh.read_files() == files


@pytest.mark.smoke
def test_a_restore_across_pin_moves_through_links_puts_back_every_link_and_file(
    new_lore_repo,
):
    """A restore of the revision before pin moves of a link, to a revision that modified, added and
    deleted files in the mount, and of a link nested in another, to one that modified and added
    files, puts back every pin, mount and file, and keeps the link beside them."""
    inner = make_repo(new_lore_repo, {"lib/i.txt": "i1\n"})
    outer = make_repo(new_lore_repo, {"o.txt": "o\n"})
    outer.link_add("inner", inner.get_id(), "lib")
    outer.commit("Nest")
    outer.push()
    deep = make_repo(
        new_lore_repo,
        {"lib/sub/a.txt": "a1\n", "lib/sub/d.txt": "d\n", "other/z.txt": "z\n"},
    )
    beside = make_repo(new_lore_repo, {"lib/one.txt": "one\n"})
    parent = make_repo(
        new_lore_repo, {DEFAULT_PARENT_FILE: "baseline\n", "keep/k.txt": "k\n"}
    )
    parent.link_add("v-deep", deep.get_id(), "lib")
    parent.link_add("vendor/one", beside.get_id(), "lib")
    parent.link_add("b", outer.get_id(), "/")
    parent.commit("Links")
    parent.push()
    restored = parent.branch_info().local_latest
    before = (
        source_paths_by_link_path(parent),
        links_by_path(parent, "revision"),
        parent.read_files(),
    )
    deep.write_files({"lib/sub/a.txt": "a2\n", "lib/sub/new.txt": "new\n"})
    deep.remove_file("lib/sub/d.txt")
    deep.stage(["lib/sub/a.txt", "lib/sub/new.txt", "lib/sub/d.txt"], scan=True)
    deep.commit("Change the mount")
    deep.push()
    inner.write_commit_push(
        "Change the nested mount", {"lib/i.txt": "i2\n", "lib/i2.txt": "i2\n"}
    )
    update_link(parent, "v-deep")
    update_link(parent, "b/inner")
    assert links_by_path(parent, "revision") != before[1]
    parent.sync(restored)

    parent.revision_restore("Restore")

    fresh = parent.clone()
    assert (
        source_paths_by_link_path(fresh),
        links_by_path(fresh, "revision"),
        fresh.read_files(),
    ) == before


def pin_moved_outside_the_mount(new_lore_repo, nested: bool) -> tuple[Lore, Lore]:
    """The parent linking `lib` of a repository holding `lib/x.txt` and `other/o.txt`, directly or
    through a link nested in another, and a clone of it. The parent then commits the link's pin
    moved to a revision that changes only `other/o.txt`. Returns the parent and the clone."""
    linked = make_repo(new_lore_repo, {"lib/x.txt": "x\n", "other/o.txt": "o\n"})
    parent = make_repo(new_lore_repo, {DEFAULT_PARENT_FILE: "baseline\n"})
    if nested:
        outer = make_repo(new_lore_repo, {"o.txt": "o\n"})
        outer.link_add("inner", linked.get_id(), "lib")
        outer.commit("Link inner")
        outer.push()
        parent.link_add("b", outer.get_id(), "/")
        link_path = "b/inner"
    else:
        parent.link_add(MIRROR, linked.get_id(), "lib")
        link_path = MIRROR
    parent.commit("Link")
    parent.push()
    other = parent.clone()
    moved_to = push_revision(linked, "Outside the mount", {"other/o.txt": "o2\n"})
    parent.link_update(link_path)
    parent.commit("Move the pin outside the mount")
    assert links_by_path(parent, "revision")[link_path] == moved_to
    return parent, other


@pytest.mark.smoke
@pytest.mark.parametrize(
    "change",
    ["delete-through-a-link", "pin-outside-the-mount", "nested-pin-outside-the-mount"],
)
def test_a_fast_forward_merge_changing_a_link_is_declined_for_a_local_merge(
    new_lore_repo, change
):
    """A push with `--fast-forward-merge` of a delete through a link, or of a pin move whose linked
    revision changed only outside the mount, directly or through a nested link, onto a branch
    another instance moved with a parent-only change, is declined and leaves the branch and its
    pins. A sync merges it locally, and the push then lands the change with every mount and file
    in place."""
    if change == "delete-through-a-link":
        parent, _ = link_beside_a_mirror(new_lore_repo)
        other = parent.clone()
        parent.remove_file(f"{MIRROR}/y.txt")
        parent.stage(f"{MIRROR}/y.txt", scan=True)
        parent.commit("Delete y through the link")
    else:
        parent, other = pin_moved_outside_the_mount(
            new_lore_repo, nested=change.startswith("nested")
        )
    other.write_commit_push("Parent only", {"other.txt": "other\n"})
    expected = (
        source_paths_by_link_path(parent),
        links_by_path(parent, "revision"),
        {**parent.read_files(), "other.txt": "other\n"},
    )
    remote = other.branch_info().local_latest
    pins = links_by_path(other, "revision")

    with pytest.raises(LoreException) as declined:
        parent.push(fast_forward_merge=True)

    assert declined.value.returncode == 41
    declined_onto = parent.clone()
    assert declined_onto.branch_info().local_latest == remote
    assert links_by_path(declined_onto, "revision") == pins
    parent.sync()
    parent.push()
    fresh = parent.clone()
    assert (
        source_paths_by_link_path(fresh),
        links_by_path(fresh, "revision"),
        fresh.read_files(),
    ) == expected


def following_link_at_three(
    new_lore_repo, link_path: str
) -> tuple[Lore, Lore, list[str]]:
    """A parent on main following a link to a repository whose main went through three revisions
    of `core.txt`, pinned at the third, and those three revisions."""
    repo, source_repo = make_parent_with_link(
        new_lore_repo, link_path, {"core.txt": "one\n"}
    )
    revisions = [link_pin(repo, source_repo.get_id())]
    for name in ("two", "three"):
        revisions.append(push_revision(source_repo, name, {"core.txt": f"{name}\n"}))
    update_link(repo, link_path)
    return repo, source_repo, revisions


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("theirs_move", "side"),
    [("pin", "theirs"), ("commit", "mine"), ("commit", "theirs")],
)
def test_pins_chosen_on_both_branches_of_a_following_link_are_held_for_the_user(
    new_lore_repo, theirs_move, side
):
    """Main pins an older revision of a following link. The merged branch pins another, or works
    through the link. The merge holds the row until the user picks a side, writes nothing to the
    linked repository, and the side picked lands and pushes."""
    link_path = "linked/repo"
    repo, source_repo, (one, two, three) = following_link_at_three(
        new_lore_repo, link_path
    )
    repo.branch_create("feature-branch")
    if theirs_move == "pin":
        update_link(repo, link_path, pin=one)
        theirs = {"core.txt": "one\n"}
    else:
        commit_through_mount(repo, {"feature.txt": "feature\n"}, link_path)
        repo.push()
        theirs = {"core.txt": "three\n", "feature.txt": "feature\n"}
    repo.branch_switch("main")
    update_link(repo, link_path, pin=two)

    repo.branch_merge_start("feature-branch", message="Merge feature-branch")

    assert link_row_conflicts(repo) == [link_path]
    if side == "mine":
        repo.branch_merge_resolve_mine(link_path)
    else:
        repo.branch_merge_resolve_theirs(link_path)
    repo.commit("Merge feature-branch")
    repo.push()
    assert_link_holds(
        repo, link_path, {"core.txt": "two\n"} if side == "mine" else theirs
    )
    assert source_repo.branch_info("main").remote_latest == three


@pytest.mark.smoke
@pytest.mark.parametrize("merged_before", [False, True], ids=["first", "again"])
def test_a_pin_chosen_on_the_target_survives_a_merge_of_a_branch_that_left_the_link(
    new_lore_repo, merged_before
):
    """Main pins an older revision of a following link after branching, or after merging the
    branch's work through the link. Merging the branch, which left the link since, keeps main's
    pin."""
    link_path = "linked/repo"
    repo, source_repo, (one, _, _) = following_link_at_three(new_lore_repo, link_path)
    repo.branch_create("feature-branch")
    if merged_before:
        commit_through_mount(repo, {"feature.txt": "feature\n"}, link_path)
        repo.push()
        repo.branch_switch("main")
        repo.branch_merge("feature-branch", message="Merge feature-branch")
        repo.push()
        repo.branch_switch("feature-branch")
    repo.write_commit_push("Edit outside the link", {DEFAULT_PARENT_FILE: "feature\n"})
    repo.branch_switch("main")
    update_link(repo, link_path, pin=one)

    repo.branch_merge("feature-branch", message="Merge feature-branch")
    repo.push()

    assert_link_holds(repo, link_path, {"core.txt": "one\n"})
    assert link_pin(repo, source_repo.get_id()) == one
    assert read_text(repo, DEFAULT_PARENT_FILE) == "feature\n"


@pytest.mark.smoke
def test_a_pin_chosen_on_the_merged_branch_lands_with_no_linked_merge(new_lore_repo):
    """The merged branch pins an older revision of a following link main left alone. The merge
    lands that pin and writes nothing to the linked repository."""
    link_path = "linked/repo"
    repo, source_repo, (one, _, three) = following_link_at_three(new_lore_repo, link_path)
    repo.branch_create("feature-branch")
    update_link(repo, link_path, pin=one)
    repo.branch_switch("main")
    repo.write_commit_push("Edit outside the link", {DEFAULT_PARENT_FILE: "main\n"})

    repo.branch_merge("feature-branch", message="Merge feature-branch")
    repo.push()

    assert link_pin(repo, source_repo.get_id()) == one
    assert_link_holds(repo, link_path, {"core.txt": "one\n"})
    assert source_repo.branch_info("main").remote_latest == three


@pytest.mark.smoke
def test_linked_work_taken_in_through_a_merge_of_the_link_alone_is_merged_as_work(
    new_lore_repo,
):
    """The feature branch merges main ignoring links, then takes main's later work through the
    link alone. Its pin holds the merge base's only through that link merge, and merging it into
    main still merges the linked repository."""
    link_path = "linked/repo"
    repo, source_repo = make_parent_with_link(
        new_lore_repo, link_path, {"core.txt": "one\n"}
    )
    repo.branch_create("feature-branch")
    commit_through_mount(repo, {"feature.txt": "feature\n"}, link_path)
    repo.push()
    repo.branch_switch("main")
    commit_through_mount(repo, {"first.txt": "first\n"}, link_path)
    repo.push()
    repo.branch_switch("feature-branch")
    repo.branch_merge_start("main", message="Merge main", ignore_links=True)
    repo.push()
    repo.branch_switch("main")
    commit_through_mount(repo, {"second.txt": "second\n"}, link_path)
    repo.push()
    repo.branch_switch("feature-branch")
    repo.branch_merge_start("main", message="Merge main's link", link=link_path)
    repo.push()
    repo.branch_switch("main")

    repo.branch_merge("feature-branch", message="Merge feature-branch")
    repo.push()

    assert link_row_conflicts(repo) == []
    assert_link_holds(
        repo,
        link_path,
        {
            "core.txt": "one\n",
            "feature.txt": "feature\n",
            "first.txt": "first\n",
            "second.txt": "second\n",
        },
    )


@pytest.mark.smoke
def test_a_pin_rolled_back_short_of_the_merge_base_is_held_for_the_user(new_lore_repo):
    """Main moves a following link on, then pins it back to a revision that still holds the merge
    base's pin, behind the linked branch's latest. The merged branch works through the link. The
    merge holds the row for the user and writes nothing to the linked repository."""
    link_path = "linked/repo"
    repo, source_repo = make_parent_with_link(
        new_lore_repo, link_path, {"core.txt": "one\n"}
    )
    repo.branch_create("feature-branch")
    commit_through_mount(repo, {"feature.txt": "feature\n"}, link_path)
    repo.push()
    repo.branch_switch("main")
    two = push_revision(source_repo, "two", {"core.txt": "two\n"})
    three = push_revision(source_repo, "three", {"core.txt": "three\n"})
    update_link(repo, link_path)
    update_link(repo, link_path, pin=two)

    repo.branch_merge_start("feature-branch", message="Merge feature-branch")

    assert link_row_conflicts(repo) == [link_path]
    assert source_repo.branch_info("main").remote_latest == three
    repo.branch_merge_resolve_mine(link_path)
    repo.commit("Merge feature-branch")
    repo.push()
    assert link_pin(repo, source_repo.get_id()) == two


@pytest.mark.smoke
def test_link_merge_alone_of_a_link_pinned_to_another_branch_is_refused(new_lore_repo):
    """A merge of the link alone, where this branch pinned it to a revision of another linked
    branch, is refused before it stages anything: its merge would land on that other branch."""
    link_path = "linked/repo"
    repo, source_repo, (one, _, _) = following_link_at_three(new_lore_repo, link_path)
    repo.branch_create("feature-branch")
    update_link(repo, link_path, pin=one)
    repo.branch_switch("main")
    commit_through_mount(repo, {"main.txt": "main\n"}, link_path)
    repo.push()
    linked_main = source_repo.branch_info("main").remote_latest
    repo.branch_switch("feature-branch")

    with pytest.raises(NotSupportedError):
        repo.branch_merge_start("main", message="Merge main", link=link_path)

    assert_nothing_staged(repo)
    assert link_pin(repo, source_repo.get_id()) == one
    assert source_repo.branch_info("main").remote_latest == linked_main


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform != "linux", reason="Requires case-sensitive filesystem")
@pytest.mark.parametrize("resolve", ["mine", "marked"])
def test_a_directory_in_conflict_above_a_mount_conflict_is_resolved_with_the_mount(
    new_lore_repo, resolve
):
    """A directory this branch deletes, which the merged branch renames only in case while editing
    a file in it and replacing a folder in it with a link, conflicts at the directory, the file and
    the mount. Once the file is resolved, the directory stays in conflict until the mount is
    resolved, which resolves the directory with it, taking this branch's side or marking the
    conflicts resolved. On a file system that doesn't tell case apart the merge leaves no conflict
    in this layout, so the test runs where the file system tells case apart."""
    source = make_repo(new_lore_repo, {"a.txt": "a\n"})
    parent = make_repo(
        new_lore_repo,
        {"Dir/Sub/c.txt": "c\n", "Dir/Sub/shared/a.txt": "a\n", "Top.txt": "top\n"},
    )
    parent.branch_create("feature")
    parent.move("Dir/Sub", "Dir/sub")
    parent.stage_move("Dir/Sub", "Dir/sub")
    parent.write_files({"Dir/sub/c.txt": "feature\n"})
    parent.stage("Dir/sub/c.txt")
    replace_folder_with_a_link(parent, source, link_path="Dir/sub/shared")
    parent.branch_switch("main")
    parent.rmtree("Dir/Sub")
    parent.stage("Dir/Sub", scan=True)
    parent.commit("Delete Dir/Sub")
    parent.branch_merge_start("feature", message="Merge feature", check=False)
    assert parent.unresolved_paths() == {"Dir/sub", "Dir/sub/c.txt", "Dir/sub/shared"}

    settle = {
        "mine": parent.branch_merge_resolve_mine,
        "marked": parent.branch_merge_resolve,
    }[resolve]
    settle("Dir/sub/c.txt")
    assert parent.unresolved_paths() == {"Dir/sub", "Dir/sub/shared"}
    settle("Dir/sub/shared")
    assert parent.unresolved_paths() == set(), "the resolve must settle the directory"
