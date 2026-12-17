# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import os

import pytest
from error_types import (
    INVALID_ARGUMENTS,
    LOCAL_MODIFICATIONS,
    ImproperArgumentsError,
    LocalChanges,
    RevisionNotFound,
)
from link_helpers import (
    add_a_link,
    assert_refused_as_not_linked,
    build_nested_link_repos_at,
    fail_unless_holds,
    files_and_links,
    link_pin,
    link_pin_at,
    make_parent_with_link,
    make_repo,
    push_revision,
    remote_branch_entries,
    remote_branch_names,
    scoped_link_commit,
)
from lore_parsers import parse_jsonl, parse_status_json
from test_utils import (
    read_text,
    registered_links,
    status_by_path,
    to_posix,
    unstaged_entries,
    view_file,
    working_tree_files,
)

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)


@pytest.mark.smoke
def test_link_scan_keeps_a_nested_mount_missing_from_the_working_tree(new_lore_repo):
    """A scan crossing into a linked repository keeps the link that one holds."""
    repo_a, _repo_b, _repo_c, b_mount, _nested = build_nested_link_repos_at(
        new_lore_repo, "b", "sub/c"
    )
    sibling = f"{b_mount}/sub/notes.txt"
    repo_a.write_commit_push(
        "Add a file beside the nested mount", {sibling: "sibling\n"}
    )

    clone = repo_a.clone()
    clone.rmtree(f"{b_mount}/sub")

    clone.status(scan=True)
    scanned = [entry["path"] for entry in unstaged_entries(clone)]
    assert scanned == [sibling], (
        f"A scan reports the deletion beside the nested mount, got {scanned}"
    )

    clone.stage(scan=True)
    clone.commit("Delete the file beside the nested mount")
    clone.push()

    verify = repo_a.clone()
    assert working_tree_files(verify) == [
        "a-root.txt",
        f"{b_mount}/b-root.txt",
        f"{b_mount}/sub/c/c-data/inner.txt",
    ], f"The branch keeps the nested link mounted, got {working_tree_files(verify)}"


@pytest.mark.smoke
def test_link_info_reports_nested_link_with_full_path(new_lore_repo):
    """`lore link info` on a link inside another link reports the mount path
    relative to this repository, not to the intermediate linked repository.
    """
    repo_a, _repo_b, repo_c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "libs/vendor/b", "c"
    )

    [info] = parse_jsonl(repo_a.link_info(nested_mount, json=True), "linkInfo")

    assert info["entry"]["linkPath"] == nested_mount, (
        f"link info must report a nested link's full mount path: {info}"
    )
    assert info["entry"]["link"] == repo_c.get_id(), (
        f"link info must report the innermost linked repository: {info}"
    )


@pytest.mark.smoke
def test_nested_link_probe(new_lore_repo):
    """Add a nested link (a link whose path is inside another link).

    NOT layers. This is A -> B -> C: repo A links repo B at some path, and a
    link to repo C is added *inside* B's mounted subtree. Verifies C's content
    clones in, C appears in the link list, and the nesting survives a commit +
    fresh clone round-trip.
    """
    repo_c = make_repo(
        new_lore_repo, {"c-data/inner.txt": "content from repository C\n"}, "C initial"
    )
    repo_b = make_repo(
        new_lore_repo,
        {
            "b-root.txt": "content from repository B\n",
            "b-dir/nested.txt": "nested content from repository B\n",
        },
        "B initial",
    )
    repo_a = make_repo(
        new_lore_repo, {"a-root.txt": "content from repository A\n"}, "A initial"
    )

    # Step 1: link B into A. This is an ordinary (non-nested) link and must
    # succeed — establishes the mount we then try to nest inside.
    b_mount = "vendor/b"
    repo_a.link_add(b_mount, repo_b.get_id(), "/")

    b_root_via_a = f"{b_mount}/b-root.txt"
    b_nested_via_a = f"{b_mount}/b-dir/nested.txt"
    assert repo_a.compare_file(repo_a, b_root_via_a), (
        "B's root file should be accessible through A's link"
    )
    assert repo_a.compare_file(repo_a, b_nested_via_a), (
        "B's nested file should be accessible through A's link"
    )

    repo_a.commit("A links B")
    repo_a.push()

    # Step 2: resolve/read machinery through the link works — confirm A can
    # still walk B's subtree via link list and status without error.
    assert registered_links(repo_a) == {b_mount: repo_b.get_id()}, (
        "B should appear in A's link list at its mount"
    )

    # Step 3: the nested link — add a link to C at a path inside B's mounted
    # subtree (vendor/b/vendor/c). `link add` resolves through B's link, stages
    # the sub-link in B's state and registry, and folds B's new revision up
    # into A's pin.
    nested_mount = f"{b_mount}/vendor/c"
    expect_c_via_nested = f"{nested_mount}/c-data/inner.txt"

    repo_a.link_add(nested_mount, repo_c.get_id(), "/")

    # C's content must materialize under the nested mount.
    assert repo_a.file_exists(expect_c_via_nested), (
        f"Nested linked file did not clone in at {expect_c_via_nested}"
    )
    assert repo_a.compare_file(repo_a, expect_c_via_nested), (
        "Nested linked file content mismatch"
    )

    # C should appear in the link registry alongside B.
    assert registered_links(repo_a)[nested_mount] == repo_c.get_id(), (
        "C should appear in the link list at its nested mount"
    )

    # And it must survive a round-trip through commit + fresh clone, which
    # exercises the commit-recursion and server tree-walk nesting paths (both
    # already nesting-capable).
    repo_a.commit("A links B links C")
    repo_a.push()

    fresh = repo_a.clone()
    assert fresh.file_exists(expect_c_via_nested), (
        "Nested linked file did not survive commit + clone round-trip"
    )
    assert fresh.compare_file(repo_a, expect_c_via_nested), (
        "Nested linked file content mismatch after clone"
    )


@pytest.mark.smoke
def test_nested_link_stage_unstage_reset(new_lore_repo):
    """Stage / unstage / reset of content INSIDE a nested link (A -> B -> C).

    Exercises that the stage machinery propagates a change made two link
    levels deep (a file owned by C, mounted under B, mounted under A) back up
    through B's pin to A's staged anchor, and that unstage/reset undo it.
    """
    repo_a, _repo_b, _repo_c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "vendor/c"
    )

    inner_file = f"{nested_mount}/c-data/inner.txt"
    new_inner_file = f"{nested_mount}/c-data/added.txt"

    # --- stage a modification two levels deep -----------------------------
    repo_a.write_files(
        {
            inner_file: "modified content two levels deep\n",
            new_inner_file: "a brand new file inside C\n",
        }
    )

    repo_a.stage(scan=True)

    status = repo_a.status()
    assert "Changes staged for commit" in status, "Deep change should stage"
    assert "M " + inner_file in status, "Modified inner file should be staged"
    assert "A " + new_inner_file in status, "Added inner file should be staged"

    # --- unstage the addition, keep the modification ----------------------
    repo_a.unstage(new_inner_file)
    status_after_unstage = repo_a.status(scan=True)

    # The unstaged addition must drop out of the staged section (it becomes an
    # untracked file, which a scan finds), while the modification stays staged.
    staged_section = status_after_unstage.split("Untracked files:")[0]
    assert "A " + new_inner_file not in staged_section, (
        "Unstaged addition should no longer be in the staged section"
    )
    assert "M " + inner_file in staged_section, (
        "Modification should remain staged after unstaging the addition"
    )
    assert new_inner_file in status_after_unstage, (
        "Unstaged addition should still show as an untracked file"
    )

    # --- commit the modification, then reset a fresh deep change ----------
    repo_a.stage(scan=True)
    repo_a.commit("Modify inner file two levels deep")
    repo_a.push()

    assert repo_a.compare_file(repo_a, inner_file), (
        "Committed deep modification should match on disk"
    )

    # A fresh clone must reproduce the committed deep modification.
    fresh = repo_a.clone()
    assert fresh.compare_file(repo_a, inner_file), (
        "Deep modification should survive commit + clone"
    )

    # reset a new deep modification back to committed content
    repo_a.write_files({inner_file: "TEMP deep modification to be reset\n"})
    repo_a.reset(inner_file)
    content = read_text(repo_a, inner_file)
    assert "TEMP deep modification" not in content, "reset should discard deep change"
    assert "modified content two levels deep" in content, (
        "reset should restore committed deep content"
    )


@pytest.mark.smoke
def test_nested_link_change_staged_again_commits_on_the_pinned_revision(new_lore_repo):
    """A change staged, unstaged and staged again two link levels deep commits as one revision on
    top of the revision the nested link is pinned at, not on the staged states between."""
    repo_a, _repo_b, repo_c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "vendor/c"
    )
    pinned = repo_c.revision_info()

    inner_file = f"{nested_mount}/c-data/inner.txt"
    new_inner_file = f"{nested_mount}/c-data/added.txt"
    repo_a.write_files(
        {
            inner_file: "modified content two levels deep\n",
            new_inner_file: "a brand new file inside C\n",
        }
    )
    repo_a.stage(scan=True)
    repo_a.unstage(new_inner_file)
    repo_a.stage(scan=True)
    repo_a.commit("Modify inner file two levels deep", non_interactive=True)
    repo_a.push()

    repo_c.sync()
    committed = repo_c.revision_info()
    assert committed.parent == pinned.signature
    assert int(committed.revision) == int(pinned.revision) + 1


@pytest.mark.smoke
def test_nested_link_update(new_lore_repo):
    """`link update` re-pins a NESTED link (the B -> C link) to a new revision.

    The re-pin and its registry write must target B's registry, not A's, and
    the new B revision must propagate up to A's pin.
    """
    repo_a, _repo_b, repo_c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "vendor/c"
    )

    c_v2 = push_revision(
        repo_c.clone(),
        "C v2",
        {
            "c-data/inner.txt": "C revision two\n",
            "c-v2-only.txt": "only present in C v2\n",
        },
    )

    # Re-pin the nested link to C's v2.
    repo_a.link_update(nested_mount, pin=c_v2)

    v2_only = f"{nested_mount}/c-v2-only.txt"
    assert repo_a.file_exists(v2_only), "C v2-only file should appear after re-pin"

    assert link_pin_at(repo_a, nested_mount) == c_v2, (
        "Nested link should show the new C v2 pin"
    )

    repo_a.commit("Re-pin nested link to C v2")
    repo_a.push()

    fresh = repo_a.clone()
    assert fresh.file_exists(v2_only), "Re-pinned nested content should survive clone"


@pytest.mark.smoke
@pytest.mark.parametrize(
    "staged_parent", [False, True], ids=["nothing staged", "parent staged"]
)
@pytest.mark.parametrize("edited", [False, True], ids=["unchanged", "edited"])
def test_nested_link_update_refuses_only_a_local_change_it_would_overwrite(
    new_lore_repo, staged_parent, edited
):
    """`link update` of a nested link refuses where re-pinning it would overwrite a local edit,
    and only there, whatever the top-level repository has staged."""
    repo_a, _repo_b, repo_c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "vendor/c"
    )
    c_v1 = repo_c.branch_info().local_latest
    c_v2 = push_revision(repo_c, "C v2", {"c-data/inner.txt": "C revision two\n"})
    inner = f"{nested_mount}/c-data/inner.txt"
    if edited:
        repo_a.write_files({inner: "locally edited\n"})
    if staged_parent:
        repo_a.write_files({"staged.txt": "staged\n"})
        repo_a.stage("staged.txt")

    if edited:
        with pytest.raises(LocalChanges) as refused:
            repo_a.link_update(nested_mount, pin=c_v2)
        assert refused.value.returncode == LOCAL_MODIFICATIONS, refused.value
    else:
        repo_a.link_update(nested_mount, pin=c_v2)

    assert read_text(repo_a, inner) == (
        "locally edited\n" if edited else "C revision two\n"
    )
    assert link_pin(repo_a, repo_c.get_id()) == (c_v1 if edited else c_v2)


@pytest.mark.smoke
def test_nested_link_remove(new_lore_repo):
    """`link remove` removes a NESTED link (B -> C) and its registry entry.

    Removal must delete C's registry entry from B's registry, drop C's content
    from the mount, and propagate the new B revision up to A.
    """
    repo_a, repo_b, _repo_c, b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "vendor/c"
    )

    inner_file = f"{nested_mount}/c-data/inner.txt"
    assert repo_a.file_exists(inner_file), "Precondition: nested content present"

    repo_a.link_remove(nested_mount)

    assert not repo_a.file_exists(inner_file), (
        "Nested linked content should be gone after removal"
    )

    assert registered_links(repo_a) == {b_mount: repo_b.get_id()}, (
        "C should no longer appear in link list after nested removal"
    )

    repo_a.commit("Remove nested link to C")
    repo_a.push()

    # Removal must sync to a fresh clone.
    fresh = repo_a.clone()
    assert not fresh.file_exists(inner_file), (
        "Nested link removal should propagate to a fresh clone"
    )
    assert registered_links(fresh) == {b_mount: repo_b.get_id()}, (
        "C should not appear in a fresh clone's link list after removal"
    )


@pytest.mark.smoke
def test_nested_link_list_shows_nesting(new_lore_repo):
    """`link list` enumerates nested links with their full A-relative paths.

    Both the B link (top-level) and the C link (nested in B) must appear, each
    with the correct full mount path.
    """
    repo_a, repo_b, repo_c, b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "vendor/c"
    )

    nesting = {b_mount: repo_b.get_id(), nested_mount: repo_c.get_id()}
    assert registered_links(repo_a) == nesting, (
        "B and C should be listed, C at its full nested mount path"
    )
    listed = repo_a.link_list().splitlines()
    assert [line for line in listed if line.startswith("Link ")] == [
        f"Link {repo_b.get_id()}",
        f"Link {repo_c.get_id()}",
    ], listed
    assert [line for line in listed if " <- " in line] == [
        f"    {b_mount} <- /",
        f"    {nested_mount} <- /",
    ], listed

    # A fresh clone should list the same nesting.
    fresh = repo_a.clone()
    assert registered_links(fresh) == nesting, (
        "Nested link should be listed in a fresh clone too"
    )


@pytest.mark.smoke
def test_nested_link_unstage_deep_outer_shallow_inner(new_lore_repo):
    """Nested unstage when the OUTER mount is deeper than the INNER mount.

    Regression test for the tracker's inner-first ordering: B is mounted deep
    (`libs/vendor/b`, 2 slashes) and C is mounted at B's root (`c`, 0 slashes).
    A naive deepest-first sort keyed on the link's own mount-path slash count
    would order B (outer) before C (inner) and fold a stale B into A's pin.

    Modify a file two levels deep, stage it, then unstage it, and verify the
    change fully reverts (both the deep file and, after commit of a real deep
    change and a fresh clone, that the intermediate pins are consistent).
    """
    repo_a, _repo_b, _repo_c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "libs/vendor/b", "c"
    )

    inner_file = f"{nested_mount}/c-data/inner.txt"
    added_file = f"{nested_mount}/c-data/added.txt"

    repo_a.write_files(
        {
            inner_file: "deep modification\n",
            added_file: "a new deep file\n",
        }
    )

    repo_a.stage(scan=True)
    staged = repo_a.status()
    assert "M " + inner_file in staged, "Deep modification should stage"
    assert "A " + added_file in staged, "Deep addition should stage"

    # Unstage everything; both changes must leave the staged section.
    repo_a.unstage(".")
    after = status_by_path(repo_a)
    assert after[inner_file].get("flagDirty") and not after[inner_file].get(
        "flagStaged"
    ), "Deep modification should be unstaged and left modified (not folded via a stale pin)"
    assert not after.get(added_file, {}).get("flagStaged"), "Deep addition should be unstaged"

    # Now re-stage and commit a real deep change; a fresh clone must reproduce
    # it, proving the intermediate B pin was folded correctly (not stale).
    repo_a.write_files({inner_file: "committed deep modification\n"})
    repo_a.stage(scan=True)
    repo_a.commit("Modify inner file two levels deep")
    repo_a.push()

    fresh = repo_a.clone()
    assert fresh.compare_file(repo_a, inner_file), (
        "Deep modification should survive commit + clone (pins folded correctly)"
    )


@pytest.mark.smoke
def test_nested_link_list_staged_shows_nested(new_lore_repo):
    """`link list --staged` reports a nested link with staged content.

    Stage a change two levels deep, then `link list --staged` must include the
    nested C link (not only the top-level B link).
    """
    repo_a, _repo_b, _repo_c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "vendor/c"
    )

    inner_file = f"{nested_mount}/c-data/inner.txt"
    repo_a.write_files({inner_file: "staged deep change\n"})
    repo_a.stage(scan=True)

    # `link list --staged` reports by mount path + staged file count (no repo
    # id). The nested link must appear with its full A-relative path.
    staged_list = repo_a.link_list(staged=True)
    assert nested_mount in staged_list, (
        "Nested link's full mount path should appear in link list --staged"
    )


@pytest.mark.smoke
def test_nested_link_commit_keeps_the_intermediate_links_directories(new_lore_repo):
    """`commit --link <nested-path>` commits the intermediate link's staged deletion alone.

    The intermediate link's commit walks its tree from its root rather than from its mount,
    so it must not read its directories as gone from the working tree.
    """
    repo_a, _repo_b, _repo_c, b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "vendor/c"
    )
    removed = f"{b_mount}/b-data/removed.txt"
    kept = f"{b_mount}/b-data/kept.txt"
    repo_a.write_commit_push("Add B's data", {removed: "removed\n", kept: "kept\n"})

    repo_a.remove_file(removed)
    repo_a.stage([removed])
    inner_file = f"{nested_mount}/c-data/inner.txt"
    repo_a.write_files({inner_file: "nested change\n"})
    repo_a.stage([inner_file])
    scoped_link_commit(repo_a, "Scoped nested commit", nested_mount)
    repo_a.commit("Record the scoped nested commit on the parent")
    repo_a.push()

    fresh = repo_a.clone()
    assert fresh.file_exists(kept), "the rest of B's directory survives a fresh clone"
    assert not fresh.file_exists(removed), "B's staged deletion reaches a fresh clone"
    assert fresh.compare_file(repo_a, inner_file), "C's change reaches a fresh clone"


@pytest.mark.smoke
def test_nested_link_stage_delete_deep(new_lore_repo):
    """Staging a DELETE of a file two levels deep works.

    Regression for the stage delete-fallback that used a top-level-only parent
    lookup. Delete a file owned by C (mounted under B under A), stage it, and
    verify it commits and disappears from a fresh clone.
    """
    repo_a, _repo_b, _repo_c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "vendor/c"
    )

    deep_file = f"{nested_mount}/c-data/inner.txt"
    assert repo_a.file_exists(deep_file), "Precondition: deep file present"

    repo_a.remove_file(deep_file)
    output = repo_a.stage(scan=True)
    status = repo_a.status()
    assert "D " + deep_file in status, (
        f"Deep delete should be staged.\nStage output:\n{output}\nStatus:\n{status}"
    )

    repo_a.commit("Delete a file two levels deep")
    repo_a.push()

    fresh = repo_a.clone()
    assert not fresh.file_exists(deep_file), (
        "Deep delete should propagate to a fresh clone"
    )


@pytest.mark.smoke
def test_nested_link_commit_message(new_lore_repo):
    """`--link-message <nested-path> <msg>` applies to the nested link's commit.

    Per-link commit messages are keyed by the full mount path, so a nested
    link (C, at `vendor/b/vendor/c`) receives its own message rather than the
    main message. Verified by reading C's committed revision message.
    """
    repo_a, _repo_b, repo_c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "vendor/c"
    )

    inner_file = f"{nested_mount}/c-data/inner.txt"
    repo_a.write_files({inner_file: "change for per-link message test\n"})
    repo_a.stage(scan=True)

    nested_message = "Dedicated message for nested link C"
    repo_a.commit(
        "Main parent message",
        link_messages={nested_mount: nested_message},
    )
    repo_a.push()

    # C's latest committed revision must carry the nested message, not the main
    # message. Read it from a fresh clone of C.
    clone_c = repo_c.clone()
    c_message = clone_c.revision_metadata_get("message")
    assert nested_message in c_message, (
        f"Nested link commit should use its --link-message.\n"
        f"Expected: {nested_message!r}\nGot: {c_message!r}"
    )
    assert "Main parent message" not in c_message, (
        "Nested link commit should not fall back to the main message when a "
        "per-link message was supplied"
    )


@pytest.mark.smoke
def test_link_branch_archive_include_links_reaches_nested_link(new_lore_repo):
    """`--include-links` descends into a link nested inside another link.

    `branch create` only seeds the top level, so the nested repository holds no
    branch to remove; the cascade is observed reaching it through the debug log
    rather than through a branch that disappears.
    """
    repo_a, repo_b, repo_c, _b_mount, _nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "vendor/c"
    )

    nested_before = remote_branch_names(repo_c)

    repo_a.branch_create("feature")
    repo_a.push()
    assert repo_b.branch_list(remote=True).has_remote_branch("feature"), (
        f"Expected create to cascade into the top-level link, got: {repo_b.branch_list(remote=True)}"
    )

    repo_a.branch_switch("main")
    output = repo_a.branch_archive("feature", include_links=True, level="debug")

    assert repo_c.get_id() in output, (
        f"Expected the cascade to reach nested link {repo_c.get_id()}, got: {output}"
    )
    assert remote_branch_names(repo_c) == nested_before, (
        f"Expected nested link branches {nested_before}, got: {repo_c.branch_list(remote=True)}"
    )


@pytest.mark.smoke
def test_merge_lands_an_edit_inside_a_nested_link(new_lore_repo):
    """A branch editing a file inside a nested link and one inside its outer
    link merges both edits."""
    repo_a, _repo_b, _repo_c, b_mount, nested = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "deps/c"
    )
    repo_a.branch_create("feature")
    outer_path, outer_edit = f"{b_mount}/b-root.txt", "b on feature\n"
    nested_path, nested_edit = f"{nested}/c-data/inner.txt", "c on feature\n"
    repo_a.write_commit_push(
        "Edit both links", {outer_path: outer_edit, nested_path: nested_edit}
    )

    repo_a.branch_switch("main")
    repo_a.branch_merge_start("feature", message="Merge feature")
    repo_a.push()

    fail_unless_holds(repo_a, outer_path, outer_edit)
    assert read_text(repo_a, nested_path) == nested_edit, (
        "the merge must land the nested edit"
    )


@pytest.mark.smoke
def test_unstage_below_a_nested_link_leaves_what_a_forced_stage_staged_past_the_view(
    new_lore_repo, scratch_dir
):
    """A plain unstage of the tree leaves staged what a forced staging scan took past the view
    in a link inside a link: the inner link's mark climbs into the outer linked tree, status lists
    the file staged, and the commit takes it into the innermost repository."""
    repo_a, _repo_b, repo_c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "b", "c"
    )
    view = view_file(scratch_dir, "view", [f"/{nested_mount}/Hidden/"])
    clone = repo_a.clone(view=view)
    hidden, content = f"{nested_mount}/Hidden/new.txt", "new below a nested link\n"
    clone.write_files({hidden: content})
    clone.stage(".", scan=True, force=True)
    clone.unstage(".", offline=True)

    staged = {
        to_posix(entry["path"])
        for entry in parse_status_json(clone.status(json=True, offline=True))
        if entry.get("flagStaged")
    }
    assert hidden in staged, staged

    clone.commit("Past the view below a nested link")
    clone.push()
    repo_c.sync()
    assert read_text(repo_c, "Hidden/new.txt") == content


@pytest.mark.smoke
def test_nested_link_commit_of_two_files_named_in_a_new_directory(new_lore_repo):
    """Two files named in a new directory of a link inside a link (A -> B -> C), staged by name,
    commit into C, after which a scan finds nothing changed."""
    repo_a, _repo_b, repo_c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor/b", "inner/c"
    )
    files = [f"{nested_mount}/new/a.txt", f"{nested_mount}/new/b.txt"]
    repo_a.write_files(dict.fromkeys(files, "new\n"))

    repo_a.stage(files)
    repo_a.commit("Two files in C", non_interactive=True)
    repo_a.push()

    assert status_by_path(repo_a, scan=True) == {}
    repo_c.sync()
    for name in ("a.txt", "b.txt"):
        assert os.path.isfile(os.path.join(repo_c.path, "new", name)), name


def _refused_leaving_links_unchanged(repo, change):
    staged = repo.link_list(staged=True)
    with pytest.raises(ImproperArgumentsError) as refused:
        change()
    assert refused.value.returncode == INVALID_ARGUMENTS
    assert repo.link_list(staged=True) == staged


def _link_back(new_lore_repo, target, through):
    """A repository whose latest revision links `target`, directly or through another one."""
    holder = make_repo(new_lore_repo, {"held.txt": "held\n"})
    add_a_link(holder, target, link_path="back", disable_branching=through == "fixed")
    if through == "two_levels":
        outer = make_repo(new_lore_repo, {"outer.txt": "outer\n"})
        add_a_link(outer, holder, link_path="inner")
        return outer
    return holder


@pytest.mark.smoke
def test_link_add_refuses_a_link_inside_its_own_repository(new_lore_repo):
    repo_a, repo_b = make_parent_with_link(
        new_lore_repo, "libs/b", link_files={"b-data/data.txt": "data\n"}
    )

    _refused_leaving_links_unchanged(
        repo_a, lambda: repo_a.link_add("own", repo_a.get_id(), "/")
    )
    _refused_leaving_links_unchanged(
        repo_a,
        lambda: repo_a.link_add("libs/b/inner", repo_b.get_id(), "/b-data"),
    )
    assert not repo_a.file_exists("own")
    assert not repo_a.file_exists("libs/b/inner")


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("through", "pin"),
    [
        ("following", None),
        ("fixed", None),
        ("two_levels", None),
        ("following", "feature@latest"),
    ],
)
def test_link_add_refuses_a_revision_linking_back(new_lore_repo, through, pin):
    repo_a = make_repo(new_lore_repo, {"a.txt": "a\n"})
    repo_a.branch_create("feature")
    repo_b = _link_back(new_lore_repo, repo_a, through)
    branches = remote_branch_entries(repo_b)

    _refused_leaving_links_unchanged(
        repo_a, lambda: repo_a.link_add("libs/b", repo_b.get_id(), "/", pin=pin)
    )
    assert not repo_a.file_exists("libs/b")
    assert remote_branch_entries(repo_b) == branches


@pytest.mark.smoke
def test_link_update_refuses_a_nested_revision_linking_back(new_lore_repo):
    repo_a = make_repo(new_lore_repo, {"a.txt": "a\n"})
    unlinked = repo_a.branch_info().local_latest
    repo_b = make_repo(new_lore_repo, {"b.txt": "b\n"})
    repo_c = make_repo(new_lore_repo, {"c.txt": "c\n"})
    add_a_link(repo_a, repo_b, link_path="libs/b")
    add_a_link(repo_a, repo_c, link_path="libs/b/c")
    pin = link_pin(repo_a, repo_c.get_id())
    add_a_link(repo_c, repo_a, link_path="a", pin=unlinked)

    _refused_leaving_links_unchanged(repo_a, lambda: repo_a.link_update("libs/b/c"))
    assert link_pin(repo_a, repo_c.get_id()) == pin


@pytest.mark.smoke
def test_link_update_takes_a_revision_linking_elsewhere(new_lore_repo):
    repo_a, repo_b = make_parent_with_link(new_lore_repo, "libs/b")
    repo_c = make_repo(new_lore_repo, {"c.txt": "c\n"})
    add_a_link(repo_b, repo_c, link_path="c")

    repo_a.link_update("libs/b")

    assert link_pin(repo_a, repo_b.get_id()) == repo_b.branch_info().local_latest
    fail_unless_holds(repo_a, "libs/b/c/c.txt", "c\n")


@pytest.mark.smoke
@pytest.mark.parametrize("other", ["third", "outer"])
def test_link_update_refuses_a_nested_pin_of_another_repository(new_lore_repo, other):
    """A nested link refuses a pin naming a revision of another repository, a third one or the
    one holding the link, and nothing changes."""
    repo_a, repo_b, _repo_c, _outer, nested = build_nested_link_repos_at(
        new_lore_repo, "outer", "inner"
    )
    if other == "third":
        pinned = make_repo(new_lore_repo, {"d.txt": "d\n"})
        add_a_link(repo_a, pinned, link_path="d")
    else:
        pinned = repo_b
    before = files_and_links(repo_a)

    with pytest.raises(RevisionNotFound) as refused:
        repo_a.link_update(nested, pin=pinned.branch_info().local_latest)

    assert_refused_as_not_linked(repo_a, refused, before)
    fail_unless_holds(repo_a, f"{nested}/c-data/inner.txt", "content from repository C\n")


@pytest.mark.smoke
@pytest.mark.parametrize("named_by", ["name", "other_case", "id"])
def test_link_add_pins_the_branch_it_creates(new_lore_repo, named_by):
    repo_a = make_repo(new_lore_repo, {"a.txt": "a\n"})
    repo_a.branch_create("feature")
    repo_b = make_repo(new_lore_repo, {"b.txt": "b\n"})
    branch = {
        "name": "feature",
        "other_case": "FEATURE",
        "id": repo_a.branch_info().id,
    }[named_by]

    repo_a.link_add("libs/b", repo_b.get_id(), "/", pin=f"{branch}@latest")

    assert link_pin(repo_a, repo_b.get_id()) == repo_b.branch_info().local_latest
    assert "feature" in remote_branch_names(repo_b)
    fail_unless_holds(repo_a, "libs/b/b.txt", "b\n")


def _mounted_holder(new_lore_repo, scratch_dir, layout):
    """Returns (parent, mount, holder, folder): `parent` reaches `folder` of `holder`, its root
    where empty, at `mount`. The view keeps `p.txt` so a clone without it holds the same files."""
    if layout == "viewed_root_mount":
        holder = make_repo(new_lore_repo, {"n.txt": "n\n"})
        parent = make_repo(new_lore_repo, {"p.txt": "p\n"})
        add_a_link(parent, holder, link_path="hh")
        parent.sync(view=view_file(scratch_dir, "mount", ["**", "!/hh/", "!/p.txt"]))
        return parent, "hh", holder, ""
    if layout == "nested":
        holder = make_repo(new_lore_repo, {"M/m.txt": "m\n"})
        middle = make_repo(new_lore_repo, {"N/n.txt": "n\n"})
        add_a_link(middle, holder, "/M", link_path="N/gg")
        parent = make_repo(new_lore_repo, {"p.txt": "p\n"})
        add_a_link(parent, middle, "/N", link_path="hh")
        return parent, "hh/gg", holder, "M/"
    if layout == "two_mounts":
        holder = make_repo(new_lore_repo, {"N/n.txt": "n\n", "M/m.txt": "m\n"})
        parent = make_repo(new_lore_repo, {"p.txt": "p\n"})
        add_a_link(parent, holder, "/N", link_path="hh")
        add_a_link(parent, holder, "/M", link_path="kk")
        return parent, "kk", holder, "M/"
    raise ValueError(layout)


@pytest.mark.smoke
@pytest.mark.parametrize("layout", ["viewed_root_mount", "nested", "two_mounts"])
def test_link_add_through_a_mount_lands_below_its_source(
    new_lore_repo, scratch_dir, layout
):
    parent, mount, holder, folder = _mounted_holder(new_lore_repo, scratch_dir, layout)
    linked = make_repo(new_lore_repo, {"x.txt": "x\n"})
    parent_files = working_tree_files(parent)
    holder_files = working_tree_files(holder.clone())

    add_a_link(parent, linked, link_path=f"{mount}/sub/xc")

    assert registered_links(parent)[f"{mount}/sub/xc"] == linked.get_id()
    expected = sorted([*parent_files, f"{mount}/sub/xc/x.txt"])
    assert working_tree_files(parent) == expected
    assert working_tree_files(parent.clone()) == expected
    assert working_tree_files(holder.clone()) == sorted(
        [*holder_files, f"{folder}sub/xc/x.txt"]
    )
