# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import os
import re
import shutil
import sys
from functools import partial

import pytest
from error_types import (
    DIVERGENT,
    INVALID_ARGUMENTS,
    NOT_A_LINK,
    USAGE_ERROR,
    BranchAdvanced,
    BranchDivergedError,
    LinkDivergedError,
    LocalChanges,
    LoreException,
)
from link_helpers import (
    DEFAULT_LINK_MOUNT,
    DEFAULT_PARENT_FILE,
    DISABLE_AUTO_FOLLOW,
    add_a_link,
    assert_holds_folder,
    assert_holds_link,
    assert_link_follows_feature,
    assert_link_holds,
    assert_link_on_branch,
    assert_local_work_kept,
    assert_nothing_staged,
    branch_over_a_link_on_another_branch,
    build_nested_link_repos_at,
    commit_staged_through_link,
    commit_through_link,
    commit_through_mount,
    folder_replaced_by_a_link,
    link_flags,
    link_on_feature_with_local_work,
    link_pin_at,
    link_replaced_by_its_folder,
    link_tracks,
    make_parent_reaching_shared_twice,
    make_parent_with_link,
    make_parent_with_two_links,
    make_repo,
    mounted_files,
    push_revision,
    remote_branch_entries,
    remote_branch_ids,
    remote_branch_names,
    remote_branches_by_name,
    remove_link,
    revision_delta,
    stage_a_divergent_merge,
    stage_a_link_add,
    stage_a_link_removal,
    stage_a_link_update,
    stage_a_parent_edit,
    stage_a_remount,
    update_link,
    write_and_stage_under,
)
from lore_parsers import parse_complete_json, parse_jsonl, parse_status_json
from lore_server import allocate_free_port, generate_server_config, lore_local_server
from test_utils import (
    assert_verifies,
    current_revision,
    link_entries,
    read_text,
    view_file,
    working_tree_files,
)

from lore import Lore

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)


@pytest.mark.smoke
def test_link_branching_and_pinning(new_lore_repo):
    """Test that branching and pinning are orthogonal concerns for link add.

    A branch is always created in the linked repo (using the parent repo's
    current branch) unless --disable-branching is specified. --pin only
    controls the starting revision, not whether a branch is created.

    Scenarios:
      Case A: no --pin, no --disable-branching  -> branch created, uses latest
      Case B: --pin, no --disable-branching      -> branch created, uses pinned revision
      Case C: no --pin, --disable-branching      -> no branch created, uses default latest
      Case D: --pin, --disable-branching         -> no branch created, uses pinned revision
    """
    # Create the main (parent) repository
    parent_repo = make_repo(
        new_lore_repo,
        {
            "parent-file.txt": "parent content\n",
        },
    )

    # Create a feature branch in the parent repo so the current branch
    # is something other than main (to test that branch creation propagates)
    parent_repo.branch_create("feature-test")

    # Create 4 link target repositories, each with initial content on main

    # --- Link repo A (Case A: no pin, no disable-branching) ---
    link_repo_a = make_repo(
        new_lore_repo,
        {
            "file-a.txt": "link A content\n",
        },
    )

    # --- Link repo B (Case B: pin, no disable-branching) ---
    link_repo_b = make_repo(
        new_lore_repo,
        {
            "file-b.txt": "link B content\n",
        },
    )

    # Make a second commit so we can pin to the first one
    main_latest_b = link_repo_b.branch_info().local_latest
    link_repo_b.write_commit_push(
        "Second B commit", {"file-b2.txt": "link B second file\n"}
    )

    # --- Link repo C (Case C: no pin, disable-branching) ---
    link_repo_c = make_repo(
        new_lore_repo,
        {
            "file-c.txt": "link C content\n",
        },
    )

    # --- Link repo D (Case D: pin, disable-branching) ---
    link_repo_d = make_repo(
        new_lore_repo,
        {
            "file-d.txt": "link D content\n",
        },
    )

    # Create a feature branch in repo D so we can pin to it
    link_repo_d.branch_create("pinned-branch")
    pinned_branch_latest_d = push_revision(
        link_repo_d,
        "D pinned branch commit",
        {"file-d2.txt": "link D pinned branch content\n"},
    )

    # === Case A: link add without --pin, without --disable-branching ===
    parent_repo.link_add("link-a", link_repo_a.get_id(), "/")

    # Verify files are accessible
    assert parent_repo.file_exists("link-a/file-a.txt"), (
        "Case A: linked file should be accessible"
    )

    # Verify branch was created in linked repo
    branch_list_a = link_repo_a.branch_list(remote=True)
    assert "feature-test" in branch_list_a.remote_branches, (
        "Case A: feature-test branch should be created in linked repo"
    )

    assert_link_on_branch(parent_repo, "link-a", link_repo_a, "feature-test")
    assert link_flags(parent_repo, "link-a") == 0, (
        "Case A: link should have no flags set"
    )

    parent_repo.commit("Add link A")
    parent_repo.push()

    # === Case B: link add with --pin, without --disable-branching ===
    parent_repo.link_add("link-b", link_repo_b.get_id(), "/", pin=f"{main_latest_b}")

    # Verify files from the pinned revision are present (only file-b.txt, not file-b2.txt)
    assert parent_repo.file_exists("link-b/file-b.txt"), (
        "Case B: pinned file should be accessible"
    )
    assert not parent_repo.file_exists("link-b/file-b2.txt"), (
        "Case B: file from later revision should NOT be present (pinned to earlier)"
    )

    # Verify branch was created in linked repo (branching enabled)
    branch_list_b = link_repo_b.branch_list(remote=True)
    assert "feature-test" in branch_list_b.remote_branches, (
        "Case B: feature-test branch should be created in linked repo even with --pin"
    )

    assert_link_on_branch(parent_repo, "link-b", link_repo_b, "feature-test")
    assert link_pin_at(parent_repo, "link-b") == main_latest_b, (
        "Case B: link should be pinned to the specified revision"
    )
    assert link_flags(parent_repo, "link-b") == 0, (
        "Case B: link should have no flags set"
    )

    parent_repo.commit("Add link B")
    parent_repo.push()

    # === Case C: link add without --pin, with --disable-branching ===
    parent_repo.link_add("link-c", link_repo_c.get_id(), "/", disable_branching=True)

    # Verify files are accessible
    assert parent_repo.file_exists("link-c/file-c.txt"), (
        "Case C: linked file should be accessible"
    )

    # Verify NO branch was created in linked repo
    branch_list_c = link_repo_c.branch_list(remote=True)
    assert "feature-test" not in branch_list_c.remote_branches, (
        "Case C: feature-test branch should NOT be created when --disable-branching"
    )

    assert_link_on_branch(parent_repo, "link-c", link_repo_c, "main")
    assert link_flags(parent_repo, "link-c") == DISABLE_AUTO_FOLLOW, (
        "Case C: link should have DisableAutoFollow flag"
    )

    parent_repo.commit("Add link C")
    parent_repo.push()

    # === Case D: link add with --pin, with --disable-branching ===
    parent_repo.link_add(
        "link-d",
        link_repo_d.get_id(),
        "/",
        pin="pinned-branch@LATEST",
        disable_branching=True,
    )

    # Verify files from the pinned branch are present
    assert parent_repo.file_exists("link-d/file-d.txt"), (
        "Case D: base file should be accessible"
    )
    assert parent_repo.file_exists("link-d/file-d2.txt"), (
        "Case D: pinned branch file should be accessible"
    )

    # Verify NO new branch was created in linked repo
    branch_list_d = link_repo_d.branch_list(remote=True)
    assert "feature-test" not in branch_list_d.remote_branches, (
        "Case D: feature-test branch should NOT be created when --disable-branching"
    )

    assert_link_on_branch(parent_repo, "link-d", link_repo_d, "pinned-branch")
    assert link_pin_at(parent_repo, "link-d") == pinned_branch_latest_d, (
        "Case D: link should be pinned to the pinned-branch revision"
    )
    assert link_flags(parent_repo, "link-d") == DISABLE_AUTO_FOLLOW, (
        "Case D: link should have DisableAutoFollow flag"
    )

    parent_repo.commit("Add link D")
    parent_repo.push()

    # === Verify auto-follow only propagates to non-disabled links ===
    # Create a new branch — should propagate to A and B but NOT C and D
    parent_repo.branch_create("auto-follow-test")
    parent_repo.push()

    branch_list_a = link_repo_a.branch_list(remote=True)
    assert "auto-follow-test" in branch_list_a.remote_branches, (
        "Auto-follow: branch should propagate to link A (no disable-branching)"
    )

    branch_list_b = link_repo_b.branch_list(remote=True)
    assert "auto-follow-test" in branch_list_b.remote_branches, (
        "Auto-follow: branch should propagate to link B (no disable-branching)"
    )

    branch_list_c = link_repo_c.branch_list(remote=True)
    assert "auto-follow-test" not in branch_list_c.remote_branches, (
        "Auto-follow: branch should NOT propagate to link C (disable-branching)"
    )

    branch_list_d = link_repo_d.branch_list(remote=True)
    assert "auto-follow-test" not in branch_list_d.remote_branches, (
        "Auto-follow: branch should NOT propagate to link D (disable-branching)"
    )


@pytest.mark.smoke
def test_implicit_link_branch(new_lore_repo):
    """Test the implicit link branch convention.

    When a link is added with branching enabled (the default), the
    LinkReference stores branch = zero. All operations that read
    the branch resolve zero to the parent's current branch ID.

    Branch creation in a repo with zero-branch links must not produce
    additional revisions in the parent (no bookkeeping revisions).
    """
    parent, link_repo = make_parent_with_link(
        new_lore_repo,
        "my-link",
        {"linked.txt": "linked content\n"},
        {"parent.txt": "parent content\n"},
    )

    # Verify link list displays correct branch name (not empty/zero)
    link_output = parent.link_list()
    assert link_repo.get_id() in link_output, "Link should appear in link list"
    # The branch name should be the parent's branch name (e.g. 'main'),
    # not empty or a zero UUID
    zero_uuid = "00000000000000000000000000000000"
    assert zero_uuid not in link_output, (
        "link list should resolve zero branch to actual branch, not show zero UUID"
    )

    # Record revision count before branch creation
    history_before = parent.history()
    rev_count_before = len(history_before)

    # Create a new branch — should NOT produce a bookkeeping revision
    parent.branch_create("feature-branch")

    # Check revision count after branch creation
    history_after = parent.history()
    rev_count_after = len(history_after)

    assert rev_count_after == rev_count_before, (
        f"Branch creation should not produce bookkeeping revisions. "
        f"Before: {rev_count_before}, After: {rev_count_after}"
    )

    parent.write_commit_push(
        "Commit in link on feature branch",
        {"my-link/new-file.txt": "new file in link\n"},
    )

    # Verify link list still shows correct branch after branch switch
    link_output_feature = parent.link_list()
    assert zero_uuid not in link_output_feature, (
        "link list should still resolve zero branch after branch creation"
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "link_branch_name", ["shared-feature", "link-local-name"], ids=["same", "other"]
)
def test_link_branch_create_reuses_existing_link_branch_id(
    new_lore_repo, link_branch_name
):
    """Branch creation succeeds when the linked repo already holds the
    requested branch ID, and the existing linked branch is reused.

    The auto-follow cascade creates the parent's branch ID in every linked
    repository. When that ID is already present there, the cascade adopts it:
    the parent branch is created, and the linked branch keeps its identity,
    its own name and its latest revision.
    """
    parent, link_repo = make_parent_with_link(new_lore_repo)

    branch_id = "5b9c1d2e3f4a4b5c8d9e0f1a2b3c4d5e"
    branch_name = "shared-feature"

    link_repo.branch_create(link_branch_name, id=branch_id)
    link_latest_before = push_revision(
        link_repo, "Link work on shared branch", {"on-branch.txt": "x\n"}
    )

    parent.branch_create(branch_name, id=branch_id)

    parent_branch = parent.branch_info()
    assert parent_branch.name == branch_name, (
        f"Parent must be on the newly created branch.\nGot: {parent_branch.name!r}"
    )
    assert parent_branch.id == branch_id, (
        "Parent branch must carry the requested branch ID.\n"
        f"Expected: {branch_id}\nGot: {parent_branch.id}"
    )

    link_branch = link_repo.branch_info(branch_id)
    assert link_branch.name == link_branch_name, (
        "The pre-existing linked branch must be reused under its own name.\n"
        f"Expected: {link_branch_name!r}\nGot: {link_branch.name!r}"
    )
    assert link_branch.local_latest == link_latest_before, (
        "Reusing the linked branch must leave its latest revision untouched.\n"
        f"Expected: {link_latest_before}\nGot: {link_branch.local_latest}"
    )

    link_output = parent.link_list()
    assert link_branch_name in link_output, (
        f"link list must resolve the link to {link_branch_name!r}.\nOutput:\n{link_output}"
    )


@pytest.mark.smoke
def test_link_branch_create_reports_reuse_in_event(new_lore_repo):
    """Reusing a linked branch is reported as `linkBranchCreate` with
    `reused` set.

    The event carries the mount path, the linked repository, the branch ID,
    and that branch's latest revision, so a caller can tell an adopted branch
    from a freshly created one without parsing text output.
    """
    parent, link_repo = make_parent_with_link(new_lore_repo)

    branch_id = "3d4e5f60718293a4b5c6d7e8f9a0b1c2"
    branch_name = "evented-feature"

    link_repo.branch_create(branch_name, id=branch_id)
    link_head = push_revision(link_repo, "Link work", {"evented.txt": "w\n"})

    output = parent.branch_create(branch_name, id=branch_id, json=True)

    events = parse_jsonl(output, "linkBranchCreate")
    assert len(events) == 1, (
        f"Expected exactly one linkBranchCreate event.\nOutput:\n{output}"
    )
    event = events[0]
    assert event["reused"] is True, (
        f"Event must mark the branch as reused.\nGot: {event}"
    )
    assert event["linkPath"] == DEFAULT_LINK_MOUNT, (
        f"Event must name the mount path.\nExpected: {DEFAULT_LINK_MOUNT}\n"
        f"Got: {event['linkPath']}"
    )
    assert event["linkRepository"] == link_repo.get_id(), (
        "Event must name the linked repository holding the reused branch.\n"
        f"Expected: {link_repo.get_id()}\nGot: {event['linkRepository']}"
    )
    assert event["branch"] == branch_id, (
        f"Event must name the reused branch ID.\nExpected: {branch_id}\n"
        f"Got: {event['branch']}"
    )
    assert event["revision"] == link_head, (
        "Event must carry the reused branch's latest revision.\n"
        f"Expected: {link_head}\nGot: {event['revision']}"
    )

    created = parse_jsonl(output, "branchCreate")
    assert [entry["name"] for entry in created] == [branch_name], (
        f"The parent branch must still be reported as created.\nOutput:\n{output}"
    )


@pytest.mark.smoke
def test_link_branch_create_reports_creation_in_event(new_lore_repo):
    """Creating a link's branch is reported as `linkBranchCreate` with
    `reused` clear.

    The cascade reports an outcome for every link it touches, not only the
    reuse case, so a caller sees what happened in each linked repository.
    """
    parent, link_repo = make_parent_with_link(new_lore_repo)

    branch_name = "fresh-feature"
    output = parent.branch_create(branch_name, json=True)

    events = parse_jsonl(output, "linkBranchCreate")
    assert len(events) == 1, (
        f"Expected exactly one linkBranchCreate event.\nOutput:\n{output}"
    )
    event = events[0]
    assert event["reused"] is False, (
        f"Event must mark the branch as newly created.\nGot: {event}"
    )
    assert event["linkPath"] == DEFAULT_LINK_MOUNT, (
        f"Event must name the mount path.\nExpected: {DEFAULT_LINK_MOUNT}\n"
        f"Got: {event['linkPath']}"
    )
    assert event["linkRepository"] == link_repo.get_id(), (
        f"Event must name the linked repository.\nGot: {event['linkRepository']}"
    )

    branch_list = link_repo.branch_list(remote=True)
    assert branch_name in branch_list.remote_branches, (
        f"The branch must exist in the linked repository.\nGot: {branch_list}"
    )


@pytest.mark.smoke
def test_link_branch_create_reports_each_mount_of_same_repo(new_lore_repo):
    """One outcome event per mount when a repository is linked twice.

    A repository can be mounted at more than one path, so the mount path is
    what distinguishes the two cascade entries - the repository ID is the same
    for both.
    """
    parent = make_repo(new_lore_repo, {"parent.txt": "parent content\n"})
    link_repo = make_repo(
        new_lore_repo,
        {
            "first/linked.txt": "linked content\n",
            "second/linked.txt": "linked content\n",
        },
    )

    mounts = ["vendor/first", "vendor/second"]
    for mount in mounts:
        add_a_link(parent, link_repo, "/" + mount.rsplit("/", 1)[1], link_path=mount)

    output = parent.branch_create("dual-mount", json=True)

    events = parse_jsonl(output, "linkBranchCreate")
    assert sorted(event["linkPath"] for event in events) == mounts, (
        "Each mount of the linked repository must report its own outcome "
        f"event.\nOutput:\n{output}"
    )
    assert {event["linkRepository"] for event in events} == {link_repo.get_id()}, (
        "Both events must name the same linked repository, which is why the "
        f"mount path is needed to tell them apart.\nOutput:\n{output}"
    )
    assert len({event["revision"] for event in events}) == 1, (
        "Both mounts address one branch in one repository, so the cascade must "
        "resolve it once and report the same revision for every mount rather "
        f"than creating it per mount.\nOutput:\n{output}"
    )


@pytest.mark.smoke
def test_link_branch_create_commits_onto_reused_link_branch(new_lore_repo):
    """Work committed through the mount lands on the reused linked branch.

    Proves adoption leaves a usable link: after the parent branch is created
    on top of a pre-existing linked branch, a commit through the mount path
    advances that same linked branch.
    """
    parent, link_repo = make_parent_with_link(new_lore_repo)

    branch_id = "1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f"
    branch_name = "adopted-feature"

    link_repo.branch_create(branch_name, id=branch_id)
    link_repo.push()
    link_latest_before = link_repo.branch_info().local_latest

    parent.branch_create(branch_name, id=branch_id)

    parent.write_commit_push(
        "Commit into adopted link branch",
        {f"{DEFAULT_LINK_MOUNT}/through-mount.txt": "written through the mount\n"},
    )

    link_repo.sync()
    link_branch_after = link_repo.branch_info()
    assert link_branch_after.id == branch_id, (
        "The linked repo must still be on the reused branch"
    )
    assert link_branch_after.local_latest != link_latest_before, (
        "Committing through the mount must advance the reused linked branch"
    )
    assert link_repo.file_exists("through-mount.txt"), (
        "The file committed through the mount must be present on the reused "
        "linked branch"
    )


@pytest.mark.smoke
def test_link_update_after_reusing_link_branch_pulls_branch_head(new_lore_repo):
    """`link update` after adoption re-pins to the reused branch's head.

    The adopted branch may already carry revisions the parent's pin predates.
    Those become available the moment the link is updated, which is the normal
    way a pin advances.
    """
    parent, link_repo = make_parent_with_link(new_lore_repo)

    branch_id = "2f3e4d5c6b7a8908172635445362718f"
    branch_name = "ahead-feature"

    link_repo.branch_create(branch_name, id=branch_id)
    link_head = push_revision(
        link_repo, "Work already on the linked branch", {"ahead.txt": "z\n"}
    )

    parent.branch_create(branch_name, id=branch_id)

    update_link(parent, DEFAULT_LINK_MOUNT)

    assert parent.file_exists(f"{DEFAULT_LINK_MOUNT}/ahead.txt"), (
        "link update must materialise content from the reused branch's head"
    )

    assert link_pin_at(parent, DEFAULT_LINK_MOUNT) == link_head, (
        "link list must report the reused branch's head as the pin"
    )


@pytest.mark.smoke
def test_push_names_parent_branch_for_parent_revision(new_lore_repo):
    """`lore push` must attribute the parent's revision to the parent's branch.

    When a parent repository links a child and both create a branch of the same
    name, the cascade disambiguates the child's
    branch by appending the parent branch id (child ends up with
    ``<name>-<parent branch id>``). During push the parent walks its own history
    and, for each revision, pushes the link first before pushing the parent's own
    revision. The CLI stored the branch name of the most recent BranchPush event
    in shared state, so the child's BranchPush (fired while pushing the link)
    overwrote it. The parent's subsequent "Pushing <rev> to branch <name>" /
    "Pushed revision N -> <rev> to branch <name>" lines then printed the child's
    disambiguated branch name even though the revision was the parent's.

    This asserts the correct, positive behaviour: the push line that reports the
    parent's own revision names the parent's branch (``test``).
    """
    child_repo = make_repo(
        new_lore_repo,
        {
            "child-file.txt": "initial child content\n",
        },
    )

    # Occupy `test` in the child so the parent's cascade must disambiguate it.
    child_repo.branch_create("test")
    child_repo.push("test")
    child_repo.branch_switch("main")

    parent_repo = make_repo(
        new_lore_repo,
        {
            "parent-file.txt": "parent content\n",
        },
    )

    link_path = "linked"
    add_a_link(parent_repo, child_repo, link_path=link_path)

    parent_repo.branch_create("test")
    parent_branch_id = parent_repo.branch_info().id
    disambiguated_child_branch = f"test-{parent_branch_id}"

    commit_through_mount(
        parent_repo, {"child-file.txt": "updated via parent link mount\n"}, link_path
    )

    parent_revision = parent_repo.branch_info().local_latest

    push_output = parent_repo.push()

    # Key on the parent's revision signature to isolate the parent's push lines.
    begin_match = re.search(rf"Pushing {parent_revision} to branch (\S+)", push_output)
    assert begin_match, (
        f"Expected a push line for the parent's revision {parent_revision}.\n"
        f"Push output:\n{push_output}"
    )
    assert begin_match.group(1) == "test", (
        f"The parent's revision {parent_revision} must be reported as pushed to "
        f"the parent's branch 'test', but it named '{begin_match.group(1)}'. "
        f"'{disambiguated_child_branch}' is the child's branch, which exists only "
        f"in the linked repository.\nPush output:\n{push_output}"
    )

    end_match = re.search(
        rf"Pushed revision \d+ -> {parent_revision} to branch (\S+)", push_output
    )
    assert end_match, (
        f"Expected a 'Pushed revision' line for the parent's revision "
        f"{parent_revision}.\nPush output:\n{push_output}"
    )
    assert end_match.group(1) == "test", (
        f"The parent's revision {parent_revision} must be reported as pushed to "
        f"the parent's branch 'test', but it named '{end_match.group(1)}'. "
        f"'{disambiguated_child_branch}' is the child's branch, which exists only "
        f"in the linked repository.\nPush output:\n{push_output}"
    )


@pytest.mark.smoke
def test_link_push_tells_a_layer_from_a_link(new_lore_repo):
    """A repository holding both a link and a layer reports each mount as its own
    kind, and the parent as neither.

    A mount carries one kind, so each context reports exactly one of the three
    and none reports both flags at once.
    """
    parent_repo, _link_repo = make_parent_with_link(new_lore_repo, "vendor/lib")

    layer_repo = make_repo(
        new_lore_repo,
        {"lay/layered.txt": b"layer content"},
        message=None,
        name=parent_repo.name + "_layer",
    )
    parent_repo.layer_add("lay", layer_repo, "lay/")

    commit_through_mount(parent_repo, {"linked.txt": "edited through the mount\n"})

    kinds = sorted(
        (event["flagLink"], event["flagLayer"])
        for event in parse_jsonl(parent_repo.push(json=True), "branchPush")
    )

    assert kinds == [(False, False), (False, True), (True, False)], (
        "Push must report the parent as neither a link nor a layer, the layer as "
        f"a layer, and the link as a link, each once, got {kinds}"
    )


@pytest.mark.smoke
@pytest.mark.parametrize("pin", [None, "main@LATEST"], ids=["latest", "pin"])
def test_link_update_along_the_parent_branch_keeps_the_link_tracking(
    new_lore_repo, pin
):
    """A `link update` to a revision on the parent's branch keeps the link
    following the parent's branch: a branch created over it starts at the
    parent's revision, and a later update on main reaches it through a merge."""
    parent, source = make_parent_with_link(new_lore_repo)
    assert (
        f"{DEFAULT_LINK_MOUNT} is already up to date; not pinned"
        in parent.link_update(DEFAULT_LINK_MOUNT)
    ), "updating a link whose repository has not moved must say it pins nothing"
    source.write_commit_push("Advance", {"advanced.txt": "advanced\n"})
    update_link(parent, DEFAULT_LINK_MOUNT, pin=pin)
    assert link_tracks(parent, DEFAULT_LINK_MOUNT), "the link must follow main"
    start = current_revision(parent)

    parent.branch_create("feature")

    assert parent.branch_info().local_latest == start, (
        "a branch over a tracking link must start at the parent's revision"
    )
    assert current_revision(parent) == start
    parent.write_commit_push("First commit", {"feature.txt": "on feature\n"})

    parent.branch_switch("main")
    source.write_commit_push("Advance again", {"again.txt": "again\n"})
    update_link(parent, DEFAULT_LINK_MOUNT)
    parent.branch_switch("feature")
    parent.branch_merge("main", message="Merge main")
    parent.push()

    assert_link_follows_feature(parent, source)
    assert read_text(parent, f"{DEFAULT_LINK_MOUNT}/again.txt") == "again\n", (
        "the merge must carry the update"
    )


@pytest.mark.smoke
def test_branch_created_over_a_link_on_another_branch_keeps_a_staged_edit_staged(
    new_lore_repo,
):
    """An edit staged before the branch was created stays staged, outside the
    revision the branch starts at, and is committed by the first commit."""
    parent, _source = branch_over_a_link_on_another_branch(
        new_lore_repo, lambda parent, _source: stage_a_parent_edit(parent)
    )

    staged = parse_status_json(parent.status(json=True))
    assert [entry["path"] for entry in staged] == ["staged.txt"], (
        f"the edit must still be staged, got {staged}"
    )

    parent.commit("First commit")
    parent.push()
    clone = parent.clone(branch="feature")
    assert read_text(clone, "staged.txt") == "staged\n", (
        "the first commit must carry the edit"
    )


@pytest.mark.smoke
def test_branch_created_over_a_link_on_another_branch_merges_a_staged_merge_into_it(
    new_lore_repo,
):
    """A merge of main's latest into a local commit, staged before the branch
    was created, merges main's latest into the new branch, which pushes."""
    parent, _source = branch_over_a_link_on_another_branch(
        new_lore_repo, stage_a_divergent_merge
    )
    remote_main = parent.branch_info("main").remote_latest

    parent.commit("Merge main")
    parent.push()

    merge = parent.revision_info().merge.split()
    assert merge[1:] == [remote_main], (
        f"the merge must take main's latest {remote_main} as its second parent, "
        f"got {merge}"
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "stage_link_change",
    [stage_a_link_removal, stage_a_remount],
    ids=["remove", "remount"],
)
def test_branch_created_over_a_staged_link_change_keeps_the_link_on_it_once_unstaged(
    new_lore_repo, stage_link_change
):
    """A link on another branch that a staged removal or remount replaces
    follows the new branch once the change is unstaged, and the branch takes a
    commit and pushes."""
    parent, source = branch_over_a_link_on_another_branch(
        new_lore_repo, stage_link_change
    )

    parent.unstage(".")

    assert_link_follows_feature(parent, source)
    parent.write_commit_push("First commit", {"feature.txt": "on feature\n"})
    assert current_revision(parent) == parent.branch_info().local_latest


@pytest.mark.smoke
def test_branch_created_over_nested_links_takes_a_commit_and_pushes(new_lore_repo):
    """A branch created over nested links is made once in the repository at
    every level, including one two linked repositories link, so its first
    commit pushes."""
    parent, b, c, b_mount, _nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor", "nested"
    )
    other = make_repo(new_lore_repo, {"other.txt": "other\n"})
    add_a_link(parent, other, link_path="other")
    add_a_link(parent, c, link_path="other/nested")
    assert link_tracks(parent, b_mount), "the outer link must follow main"
    start = current_revision(parent)

    parent.branch_create("feature")
    assert parent.branch_info().local_latest == start
    assert current_revision(parent) == start

    branch_id = parent.branch_info("feature").id
    for linked in (b, other, c):
        cascaded = remote_branch_ids(linked, "feature")
        assert cascaded == [branch_id], (
            f"branch create must make the branch at every level, got {cascaded}"
        )

    parent.write_commit_push("First commit", {"feature.txt": "on feature\n"})

    assert current_revision(parent) == parent.branch_info().local_latest


@pytest.mark.smoke
def test_branch_created_over_a_nested_link_on_another_branch_moves_it_onto_the_branch(
    new_lore_repo,
):
    """A nested link pinned to another branch follows the new branch in the
    repository holding it, the outer link moves onto that repository's new
    revision, and the branch takes a commit through the nested mount and pushes."""
    parent, b, c, b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor", "nested"
    )
    c.branch_create("release")
    c.write_commit_push("Release", {"release.txt": "release\n"})
    update_link(parent, nested_mount, pin="release@LATEST")
    assert not link_tracks(parent, nested_mount), "the nested link must name release"
    outer_pin = link_pin_at(parent, b_mount)

    parent.branch_create("feature")

    assert link_tracks(parent, nested_mount), (
        "the nested link must follow the new branch"
    )
    assert link_tracks(parent, b_mount), "the outer link must follow the new branch"
    assert link_pin_at(parent, b_mount) != outer_pin, (
        "the outer link must move onto the revision repinning the nested link"
    )
    edit = f"{nested_mount}/feature.txt"
    parent.write_commit_push("Edit through the nested mount", {edit: "on feature\n"})
    assert c.clone(branch="feature").file_exists("feature.txt")
    messages = [revision.message for revision in b.clone(branch="feature").history()]
    assert any("Repin links onto branch feature" in m for m in messages), messages


@pytest.mark.smoke
def test_the_revisions_a_branch_create_repins_links_in_list_the_links_they_moved(
    new_lore_repo,
):
    """`revision info --delta` of the revisions a branch create stores to move links onto the
    branch lists the links each moved and the directories above them, which are rehashed, and
    the next commit of what was staged keeps their hashes."""
    parent, b, c, b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "deps/vendor", "nested"
    )
    c.branch_create("release")
    c.write_commit_push("Release", {"release.txt": "release\n"})
    update_link(parent, nested_mount, pin="release@LATEST")
    edited = push_revision(parent, "Edit the parent", {"parent.txt": "edited\n"})
    parent.write_files({"staged.txt": "staged\n"})
    parent.stage("staged.txt")

    parent.branch_create("feature")

    repin = parent.branch_info().local_latest
    assert revision_delta(parent, repin) == [
        ("deps", "keep", False),
        (b_mount, "keep", False),
    ]
    assert revision_delta(b.clone(branch="feature")) == [
        ("nested", "keep", False),
        ("nested/release.txt", "add", False),
    ]
    rehashed = parent.file_info("deps", revision=repin)[0].hash
    assert rehashed != parent.file_info("deps", revision=edited)[0].hash, (
        "the repin revision must rehash the directory above the moved link"
    )
    parent.commit("Commit the staged file")
    committed = parent.branch_info().local_latest
    assert parent.file_info("deps", revision=committed)[0].hash == rehashed, (
        "the commit of what was staged must keep the rehashed directory"
    )


@pytest.mark.smoke
def test_the_revision_a_branch_create_moves_a_link_onto_its_branch_in_lists_the_link(
    new_lore_repo,
):
    """A link on a branch of its own, at the pin the new branch starts at, follows the parent
    onto the new branch at that pin, and `revision info --delta` of the revision that moves it
    lists it as a `link update` that changes its branch alone does."""
    parent, linked = make_parent_with_link(new_lore_repo, "deps/vendor")
    linked.branch_create("release")
    linked.push()
    update_link(parent, "deps/vendor", pin="release@LATEST")
    updated = parent.branch_info().local_latest

    parent.branch_create("feature")

    repin = parent.branch_info().local_latest
    assert repin != updated
    assert link_entries(parent)[0]["tracking"]
    assert (
        revision_delta(parent, repin)
        == revision_delta(parent, updated)
        == [("deps", "keep", False), ("deps/vendor", "keep", False)]
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "stage_link", [stage_a_link_add, stage_a_link_update], ids=["add", "update"]
)
def test_branch_created_over_a_staged_link_branches_the_linked_repository(
    new_lore_repo, stage_link
):
    """A link only staged, added or repinned, gets the new branch in the linked
    repository, and the first commit on the branch pins the link to it and
    pushes."""
    parent, source = stage_link(new_lore_repo)

    parent.branch_create("feature")

    cascaded = remote_branch_ids(source, "feature")
    assert cascaded == [parent.branch_info("feature").id], (
        f"branch create must make the branch in the linked repository, got {cascaded}"
    )

    parent.commit("Commit the staged link")
    parent.push()

    assert_link_follows_feature(parent, source)


#: What a command's debug output says where it asked the remote which content it holds.
CONTENT_QUERY = re.compile(r"Queried \d+ fragments")


def assert_feature_starts_at(linked: Lore, revision: str):
    """The remote's `feature` of `linked` is at `revision`, and `linked` switches to it."""
    assert remote_branches_by_name(linked)["feature"]["latest"] == revision
    linked.branch_switch("feature")
    assert current_revision(linked) == revision


def assert_first_commit_lands(parent: Lore, files: dict[str, str]):
    """A commit of what `parent` stages on `feature` pushes, an instance cloned at the branch holds
    `files`, and the state of `parent` verifies."""
    parent.commit("First commit")
    parent.push()
    clone = parent.clone(branch="feature")
    assert {path: read_text(clone, path) for path in files} == files
    assert_verifies(parent)


def name_release_inside_the_link(parent: Lore, nested: Lore, nested_mount: str):
    """Pins the link at `nested_mount`, inside another link, to a branch `release` of `nested`,
    committed and pushed."""
    nested.branch_create("release")
    nested.write_commit_push("Release", {"release.txt": "release\n"})
    update_link(parent, nested_mount, pin="release@LATEST")
    assert not link_tracks(parent, nested_mount), "the nested link must name release"


def leave_an_unpushed_merge_inside_the_link(parent: Lore, branch: str = "main"):
    """Merges a branch `topic` into `branch`, the current one, each with a change inside the link,
    and doesn't push, which leaves the link at a merge revision the remote lacks."""
    parent.branch_create("topic")
    push_revision(parent, "Topic", {f"{DEFAULT_LINK_MOUNT}/topic.txt": "topic\n"})
    parent.branch_switch(branch)
    push_revision(parent, "Main", {f"{DEFAULT_LINK_MOUNT}/main.txt": "main\n"})
    parent.branch_merge_start("topic", message="Merge topic")


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("link", "mark"),
    [
        (make_parent_with_link, Lore.stage),
        (make_parent_with_link, Lore.dirty),
        (stage_a_link_add, Lore.stage),
        (stage_a_link_update, Lore.stage),
    ],
    ids=["staged", "dirty", "staged-on-an-added-link", "staged-on-an-updated-link"],
)
def test_branch_created_over_an_edit_inside_a_link_starts_the_linked_branch_below_it(
    new_lore_repo, link, mark
):
    """A branch created over an uncommitted edit inside a link, staged or only marked dirty, on a
    committed pin or one the user staged, starts the linked branch at the revision the edit was
    made on, which the linked repository switches to. The edit stays uncommitted, and the first
    commit takes it and pushes."""
    parent, linked = link(new_lore_repo)
    pin = link_pin_at(parent, DEFAULT_LINK_MOUNT)
    edit = {f"{DEFAULT_LINK_MOUNT}/linked.txt": "edited\n"}
    parent.write_files(edit)
    mark(parent, list(edit))
    assert link_pin_at(parent, DEFAULT_LINK_MOUNT) != pin, "the edit must move the pin"
    before = parse_status_json(parent.status(json=True, unstaged=True))

    output = parent.branch_create("feature", json=True)

    [created] = parse_jsonl(output, "linkBranchCreate")
    assert (created["revision"], created["reused"]) == (pin, False)
    assert_feature_starts_at(linked, pin)
    assert parse_status_json(parent.status(json=True, unstaged=True)) == before
    parent.stage(list(edit))
    assert_first_commit_lands(parent, edit)


@pytest.mark.smoke
@pytest.mark.parametrize("nested_branch", ["main", "release"])
def test_branch_created_over_edits_inside_nested_links_starts_each_branch_below_them(
    new_lore_repo, nested_branch
):
    """A branch created over edits inside a link and a link nested in it starts the branch in each
    linked repository at the revision its edit was made on. A nested link on another branch moves
    onto the new one in a revision the outer link's edit is rebased onto. The edits stay staged,
    and the first commit takes both and pushes."""
    parent, b, c, b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "deps/vendor", "inner/nested"
    )
    if nested_branch == "release":
        name_release_inside_the_link(parent, c, nested_mount)
    pins = [link_pin_at(parent, mount) for mount in (b_mount, nested_mount)]
    edits = {
        f"{b_mount}/b-root.txt": "edited in B\n",
        f"{nested_mount}/c-data/inner.txt": "edited in C\n",
    }
    parent.write_files(edits)
    parent.stage(list(edits))

    parent.branch_create("feature")

    for linked, pin in zip((b, c), pins, strict=True):
        assert_feature_starts_at(linked, pin)
    assert link_tracks(parent, nested_mount), (
        "the nested link must follow the new branch"
    )
    staged = parse_status_json(parent.status(json=True))
    assert sorted(entry["path"] for entry in staged) == sorted(edits)
    assert_first_commit_lands(parent, edits)
    messages = [
        revision.message for revision in b.clone(branch="feature").history(length=3)
    ]
    repinned = any("Repin links onto branch feature" in message for message in messages)
    assert repinned == (nested_branch == "release"), messages


@pytest.mark.smoke
def test_branch_created_over_an_edit_through_one_of_two_mounts_starts_at_their_pin(
    new_lore_repo,
):
    """A repository mounted twice, edited through one mount alone, gets one branch at the
    revision both mounts pinned before the edit, and the first commit pushes."""
    parent = make_repo(new_lore_repo, {"parent.txt": "parent content\n"})
    linked = make_repo(
        new_lore_repo, {"a/linked.txt": "linked\n", "b/linked.txt": "linked\n"}
    )
    for name in ("a", "b"):
        add_a_link(parent, linked, f"/{name}", link_path=f"vendor/{name}")
    pin = link_pin_at(parent, "vendor/a")
    edit = {"vendor/a/linked.txt": "edited\n"}
    parent.write_files(edit)
    parent.stage(list(edit))

    parent.branch_create("feature")

    assert_feature_starts_at(linked, pin)
    assert_first_commit_lands(parent, edit | {"vendor/b/linked.txt": "linked\n"})


@pytest.mark.smoke
def test_branch_created_over_an_edit_through_one_of_two_nested_links_starts_at_their_pin(
    new_lore_repo,
):
    """A repository two linked repositories link, edited through one of them alone, gets one
    branch at the revision both links pinned before the edit, and the first commit pushes."""
    parent, shared = make_parent_reaching_shared_twice(new_lore_repo)
    pin = link_pin_at(parent, "first/shared")
    edit = {"first/shared/shared.txt": "edited\n"}
    parent.write_files(edit)
    parent.stage(list(edit))

    parent.branch_create("feature")

    assert_feature_starts_at(shared, pin)
    assert_first_commit_lands(
        parent, edit | {"second/shared/shared.txt": "shared content\n"}
    )


@pytest.mark.smoke
@pytest.mark.parametrize("nested_branch", [None, "main", "release"])
@pytest.mark.parametrize("finish", ["commit", "abort"])
def test_branch_created_over_a_merge_pending_inside_a_link_finishes_it(
    new_lore_repo, finish, nested_branch
):
    """A branch created while a merge of the diverged history of a link's branch is pending inside
    the link, which holds a nested link or none, starts the linked branch at the pin the link held
    before the merge. On the new branch the merge commits and pushes, or aborts, after which an
    edit through the link does."""
    mounts = ["deps/vendor"]
    if nested_branch is None:
        parent, b = make_parent_with_link(
            new_lore_repo, mounts[0], {"b-root.txt": "content from repository B\n"}
        )
    else:
        parent, b, c, _b_mount, nested_mount = build_nested_link_repos_at(
            new_lore_repo, mounts[0], "inner/nested"
        )
        mounts.append(nested_mount)
        if nested_branch == "release":
            name_release_inside_the_link(parent, c, nested_mount)
    b_mount = mounts[0]
    b.sync()
    b.write_commit_push("Upstream", {"upstream.txt": "upstream\n"})
    commit_through_mount(parent, {"local.txt": "local\n"}, b_mount)
    pin = link_pin_at(parent, b_mount)
    parent.branch_merge_start("main", link=b_mount, no_commit=True)

    parent.branch_create("feature")

    assert_feature_starts_at(b, pin)
    assert all(link_tracks(parent, mount) for mount in mounts)
    held = {"local.txt": "local\n"}
    if finish == "commit":
        held["upstream.txt"] = "upstream\n"
    else:
        parent.branch_merge_abort(link=b_mount)
        assert_nothing_staged(parent)
        held["b-root.txt"] = "edited\n"
        write_and_stage_under(parent, {"b-root.txt": "edited\n"}, b_mount)
    assert_first_commit_lands(
        parent, {f"{b_mount}/{path}": text for path, text in held.items()}
    )


@pytest.mark.smoke
@pytest.mark.parametrize("nested_branch", ["main", "release"])
def test_branch_created_over_a_nested_link_removed_from_an_added_link_reaches_it(
    new_lore_repo, nested_branch
):
    """A branch created over a link the user staged, with a link nested in it removed again but not
    committed, starts the branch in the nested repository too, which the revision the linked branch
    starts at still links. The nested link, added back, follows the new branch, and an edit through
    it commits and pushes."""
    parent = make_repo(new_lore_repo, {"parent.txt": "parent\n"})
    nested = make_repo(new_lore_repo, {"nested.txt": "nested\n"})
    linked = make_repo(new_lore_repo, {"linked.txt": "linked\n"})
    add_a_link(linked, nested, link_path="nested")
    if nested_branch == "release":
        name_release_inside_the_link(linked, nested, "nested")
    nested_pin = link_pin_at(linked, "nested")
    pin = current_revision(linked)
    parent.link_add("vendor", linked.get_id(), "/")
    parent.link_remove("vendor/nested")

    parent.branch_create("feature")

    assert_feature_starts_at(linked, pin)
    assert_feature_starts_at(nested, nested_pin)
    parent.link_add("vendor/nested", nested.get_id(), "/")
    assert link_tracks(parent, "vendor/nested")
    edit = {"vendor/nested/nested.txt": "edited\n"}
    parent.write_files(edit)
    parent.stage(list(edit))
    assert_first_commit_lands(parent, edit)


@pytest.mark.smoke
@pytest.mark.parametrize("nested_branch", ["main", "release"])
def test_branch_created_over_a_pending_merge_that_removes_a_nested_link_reaches_it(
    new_lore_repo, nested_branch
):
    """A branch created while a merge that removes a nested link is pending inside a link starts the
    branch in the nested repository too, which the pin the link held before the merge still links
    and the parent's committed revision doesn't reach. Once the merge is aborted the nested link
    follows the new branch, and an edit through it commits and pushes."""
    parent, linked = make_parent_with_link(new_lore_repo, "vendor")
    nested = make_repo(new_lore_repo, {"nested.txt": "nested\n"})
    add_a_link(linked, nested, link_path="nested")
    if nested_branch == "release":
        name_release_inside_the_link(linked, nested, "nested")
    nested_pin = link_pin_at(linked, "nested")
    parent.link_update("vendor")
    parent.write_files({"vendor/local.txt": "local\n"})
    parent.stage("vendor/local.txt")
    parent.commit("Local", link="vendor")
    remove_link(linked, "nested")
    pin = link_pin_at(parent, "vendor")
    parent.branch_merge_start("main", link="vendor", no_commit=True)

    parent.branch_create("feature")

    assert_feature_starts_at(linked, pin)
    assert_feature_starts_at(nested, nested_pin)
    parent.branch_merge_abort(link="vendor")
    assert link_tracks(parent, "vendor/nested")
    edit = {"vendor/nested/nested.txt": "edited\n"}
    parent.write_files(edit)
    parent.stage(list(edit))
    assert_first_commit_lands(parent, edit)


@pytest.mark.smoke
def test_branch_created_over_a_removed_nested_link_starts_at_the_pin_the_linked_branch_holds(
    new_lore_repo,
):
    """A nested link that a pending merge removes, held at diverged pins by the link's pin before
    the merge and by the one the parent committed, gets its branch at the former, which the linked
    branch starts at, and is reported once."""
    nested = make_repo(new_lore_repo, {"nested.txt": "nested\n"})
    nested.branch_create("release")
    released = push_revision(nested, "Release", {"release.txt": "release\n"})
    nested.branch_switch("main")
    push_revision(nested, "Main", {"main.txt": "main\n"})
    linked = make_repo(new_lore_repo, {"linked.txt": "linked\n"})
    add_a_link(linked, nested, link_path="nested")
    parent = make_repo(new_lore_repo, {"parent.txt": "parent\n"})
    add_a_link(parent, linked, link_path="vendor")
    update_link(linked, "nested", pin="release@LATEST")
    parent.link_update("vendor")
    parent.write_files({"vendor/local.txt": "local\n"})
    parent.stage("vendor/local.txt")
    parent.commit("Local", link="vendor")
    remove_link(linked, "nested")
    pin = link_pin_at(parent, "vendor")
    parent.branch_merge_start("main", link="vendor", no_commit=True)

    output = parent.branch_create("feature", json=True)

    assert_feature_starts_at(linked, pin)
    assert_feature_starts_at(nested, released)
    created = parse_jsonl(output, "linkBranchCreate")
    assert sorted(entry["linkPath"] for entry in created) == ["vendor", "vendor/nested"]


@pytest.mark.smoke
def test_branch_created_over_a_link_removed_from_two_links_starts_where_both_can_follow(
    new_lore_repo,
):
    """A repository linked from a committed link and from one only added, removed again below both
    but not committed, gets its branch at the newer of the two pins. Added back below the link at
    that pin, it takes an edit that commits and pushes."""
    nested = make_repo(new_lore_repo, {"nested.txt": "nested\n"})
    first = make_repo(new_lore_repo, {"first.txt": "first\n"})
    add_a_link(first, nested, link_path="nested")
    nested.write_commit_push("Advance", {"advanced.txt": "advanced\n"})
    second = make_repo(new_lore_repo, {"second.txt": "second\n"})
    add_a_link(second, nested, link_path="nested")
    newest = link_pin_at(second, "nested")
    assert link_pin_at(first, "nested") != newest, "the links must pin two revisions"
    parent = make_repo(new_lore_repo, {"parent.txt": "parent\n"})
    add_a_link(parent, first, link_path="first")
    parent.link_add("second", second.get_id(), "/")
    parent.link_remove("first/nested")
    parent.link_remove("second/nested")

    parent.branch_create("feature")

    assert_feature_starts_at(nested, newest)
    parent.link_add("second/nested", nested.get_id(), "/")
    edit = {"second/nested/nested.txt": "edited\n"}
    parent.write_files(edit)
    parent.stage(list(edit))
    assert_first_commit_lands(parent, edit)


@pytest.mark.smoke
def test_branch_created_over_a_link_removed_beside_a_kept_one_starts_where_both_can_follow(
    new_lore_repo,
):
    """A repository two committed links reach, removed below the link at the newer pin but not
    committed, gets its branch at that pin, which the branch of the repository holding the link
    still links. Once the removal is undone, an edit through that link commits and pushes, from the
    instance and from another that never saw the removal."""
    parent, shared = make_parent_reaching_shared_twice(new_lore_repo)
    shared.write_commit_push("Advance", {"advanced.txt": "advanced\n"})
    update_link(parent, "second/shared")
    newest = link_pin_at(parent, "second/shared")
    assert link_pin_at(parent, "first/shared") != newest, (
        "the links must pin two revisions"
    )
    parent.link_remove("second/shared")

    parent.branch_create("feature")

    assert_feature_starts_at(shared, newest)
    parent.unstage("second/shared")
    parent.reset("second/shared")
    assert link_tracks(parent, "second/shared")
    parent.push()
    for repo, text in ((parent.clone(branch="feature"), "clone\n"), (parent, "edit\n")):
        repo.sync()
        edit = {"second/shared/shared.txt": text}
        repo.write_files(edit)
        repo.stage(list(edit))
        assert_first_commit_lands(repo, edit)


@pytest.mark.smoke
def test_branch_create_over_a_link_removed_at_diverged_pins_waits_for_the_commit(
    new_lore_repo,
):
    """A repository linked at diverged pins by two linked repositories, removed again below both
    but not committed, refuses the create, a dry run or not, and gives no repository the branch.
    Once the removals are committed the create passes, and leaves it out."""
    nested = make_repo(new_lore_repo, {"nested.txt": "nested\n"})
    nested.branch_create("release")
    push_revision(nested, "Release", {"release.txt": "release\n"})
    nested.branch_switch("main")
    push_revision(nested, "Main", {"main.txt": "main\n"})
    parent = make_repo(new_lore_repo, {"parent.txt": "parent\n"})
    linked = {}
    for name, pin in (("first", "main@LATEST"), ("second", "release@LATEST")):
        linked[name] = make_repo(new_lore_repo, {f"{name}.txt": f"{name}\n"})
        add_a_link(linked[name], nested, link_path="nested", pin=pin)
        parent.link_add(name, linked[name].get_id(), "/")
        parent.link_remove(f"{name}/nested")
    repositories = (parent, nested, *linked.values())

    for options in ({"dry_run": True}, {}):
        with pytest.raises(LoreException) as refused:
            parent.branch_create("feature", **options)
        assert refused.value.returncode == INVALID_ARGUMENTS, str(refused.value)
        assert not any(remote_branch_ids(repo, "feature") for repo in repositories)

    parent.commit("Add the links without the nested one")
    parent.push()
    parent.branch_create("feature")
    created = [bool(remote_branch_ids(repo, "feature")) for repo in linked.values()]
    assert created == [True, True]
    assert not remote_branch_ids(nested, "feature")


@pytest.mark.smoke
def test_link_merge_aborted_on_a_branch_created_over_it_leaves_the_link_on_the_branch(
    new_lore_repo,
):
    """A branch created over a merge of another branch pending inside a link stages nothing more,
    and aborting the merge on it puts the link back at the revision the new branch pins, which
    the create moved to repin a link nested in it, so the next commit through the link pushes."""
    parent, _b, c, b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "deps/vendor", "inner/nested"
    )
    parent.branch_create("topic")
    push_revision(parent, "Topic", {f"{b_mount}/topic.txt": "topic\n"})
    parent.branch_switch("main")
    name_release_inside_the_link(parent, c, nested_mount)
    parent.branch_merge_start("topic", link=b_mount, no_commit=True)
    staged = parse_status_json(parent.status(json=True))

    parent.branch_create("feature")

    assert parse_status_json(parent.status(json=True)) == staged
    parent.branch_merge_abort(link=b_mount)
    assert_nothing_staged(parent)
    write_and_stage_under(parent, {"b-root.txt": "edited\n"}, b_mount)
    assert_first_commit_lands(parent, {f"{b_mount}/b-root.txt": "edited\n"})


@pytest.mark.smoke
def test_link_merge_aborted_below_another_link_leaves_every_link_on_the_branch(
    new_lore_repo,
):
    """A merge pending inside a nested link, over which a branch create repinned a link nested
    deeper, puts the nested link back at the revision the new branch pins when it's aborted:
    nothing stays staged, every link follows the branch, and the next commit pushes."""
    parent, _b, _c, b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "one", "two"
    )
    d = make_repo(new_lore_repo, {"d.txt": "content from repository D\n"})
    deepest_mount = f"{nested_mount}/three"
    add_a_link(parent, d, link_path=deepest_mount)
    parent.branch_create("topic")
    push_revision(parent, "Topic", {f"{nested_mount}/topic.txt": "topic\n"})
    parent.branch_switch("main")
    name_release_inside_the_link(parent, d, deepest_mount)
    parent.branch_merge_start("topic", link=nested_mount, no_commit=True)

    parent.branch_create("feature")
    parent.branch_merge_abort(link=nested_mount)

    assert_nothing_staged(parent)
    mounts = (b_mount, nested_mount, deepest_mount)
    assert [link_tracks(parent, mount) for mount in mounts] == [True] * 3
    write_and_stage_under(parent, {"d.txt": "edited\n"}, deepest_mount)
    assert_first_commit_lands(parent, {f"{deepest_mount}/d.txt": "edited\n"})


@pytest.mark.smoke
def test_branch_create_over_an_unpushed_merge_inside_a_link_is_refused_until_it_is_pushed(
    new_lore_repo,
):
    """A merge that merges a linked repository uploads nothing, so a branch create over it, which
    asks the remote for the pin, is refused until it's pushed."""
    parent, linked = make_parent_with_link(new_lore_repo)
    leave_an_unpushed_merge_inside_the_link(parent)

    with pytest.raises(LoreException) as refused:
        parent.branch_create("feature", debug=True)
    assert refused.value.returncode == INVALID_ARGUMENTS, str(refused.value)
    assert CONTENT_QUERY.search(str(refused.value))

    parent.push()
    parent.branch_create("feature")
    assert_feature_starts_at(linked, link_pin_at(parent, DEFAULT_LINK_MOUNT))


def a_commit_on_an_unpushed_merge(new_lore_repo) -> tuple[Lore, Lore, str, Lore]:
    """A parent whose link is at an online commit made on an unpushed merge, the linked repository,
    the mount, and the instance whose push uploads the merge."""
    parent, linked = make_parent_with_link(new_lore_repo)
    leave_an_unpushed_merge_inside_the_link(parent)
    commit_through_mount(parent, {"online.txt": "online\n"})
    return parent, linked, DEFAULT_LINK_MOUNT, parent


def a_commit_on_an_unpushed_repin(new_lore_repo) -> tuple[Lore, Lore, str, Lore]:
    """[`a_commit_on_an_unpushed_merge`], on what a branch create wrote to repin a nested link."""
    parent, b, c, b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor", "nested"
    )
    name_release_inside_the_link(parent, c, nested_mount)
    parent.branch_create("topic")
    commit_through_mount(parent, {"online.txt": "online\n"}, b_mount)
    return parent, b, b_mount, parent


def a_commit_on_an_offline_one(new_lore_repo, store: str) -> tuple[Lore, Lore, str, Lore]:
    """[`a_commit_on_an_unpushed_merge`], on a commit made offline in an instance of the linked
    repository that shares its store with the parent."""
    origin, linked = make_parent_with_link(new_lore_repo)
    author, parent = (
        repo.clone(use_shared_store=True, shared_store_path=store) for repo in (linked, origin)
    )
    author.write_commit_push("Offline", {"linked.txt": "offline\n"}, offline=True)
    author.write_files({"online.txt": "online\n"})
    author.stage("online.txt")
    author.commit("Online")
    parent.link_update(DEFAULT_LINK_MOUNT, pin=current_revision(author))
    return parent, linked, DEFAULT_LINK_MOUNT, author


def a_commit_on_an_unpushed_merge_of_another_branch(
    new_lore_repo,
) -> tuple[Lore, Lore, str, Lore]:
    """[`a_commit_on_an_unpushed_merge`], pinned by hand on a branch other than the one the commit
    was made on."""
    parent = make_repo(new_lore_repo, {DEFAULT_PARENT_FILE: "parent\n"})
    linked = make_repo(new_lore_repo, {"linked.txt": "linked\n"})
    parent.branch_create("other")
    parent.push()
    parent.branch_switch("main")
    parent.link_add(DEFAULT_LINK_MOUNT, linked.get_id(), "/")
    parent.commit("Add link")
    parent.push()
    leave_an_unpushed_merge_inside_the_link(parent)
    commit_through_mount(parent, {"online.txt": "online\n"})
    pin = link_pin_at(parent, DEFAULT_LINK_MOUNT)
    parent.branch_switch("other")
    parent.link_add(DEFAULT_LINK_MOUNT, linked.get_id(), "/", pin=pin)
    return parent, linked, DEFAULT_LINK_MOUNT, parent


def a_commit_above_an_unpushed_merge_on_a_merged_branch(
    new_lore_repo,
) -> tuple[Lore, Lore, str, Lore]:
    """[`a_commit_on_an_unpushed_merge`], where the branch merged holds an unpushed merge too."""
    parent, linked = make_parent_with_link(new_lore_repo)
    parent.branch_create("side")
    leave_an_unpushed_merge_inside_the_link(parent, "side")
    parent.branch_switch("main")
    push_revision(parent, "Again", {f"{DEFAULT_LINK_MOUNT}/again.txt": "again\n"})
    parent.branch_merge_start("side", message="Merge side")
    commit_through_mount(parent, {"online.txt": "online\n"})
    return parent, linked, DEFAULT_LINK_MOUNT, parent


@pytest.mark.smoke
@pytest.mark.parametrize(
    "below", ["merge", "repin", "offline", "other-branch", "merged-branch"]
)
def test_branch_create_over_a_commit_on_an_unpushed_revision_is_refused_until_it_is_pushed(
    new_lore_repo, scratch_dir, below
):
    """An online commit uploads itself and not the revisions below it, so a branch create over one
    made on an unpushed revision is refused, a dry run or not, until the branch the refusal names
    is pushed. Another instance then reads the linked branch and its history."""
    if below == "offline":
        store = str(scratch_dir("store"))
        made = a_commit_on_an_offline_one(new_lore_repo, store)
    else:
        made = {
            "merge": a_commit_on_an_unpushed_merge,
            "repin": a_commit_on_an_unpushed_repin,
            "other-branch": a_commit_on_an_unpushed_merge_of_another_branch,
            "merged-branch": a_commit_above_an_unpushed_merge_on_a_merged_branch,
        }[below](new_lore_repo)
    parent, linked, mount, author = made

    for options in ({"dry_run": True}, {}):
        with pytest.raises(LoreException) as refused:
            parent.branch_create("feature", **options)
        assert refused.value.returncode == INVALID_ARGUMENTS, str(refused.value)
        assert not remote_branch_ids(linked, "feature")

    named = re.search(r"Push branch (\S+) of", str(refused.value))
    author.push(named.group(1))
    parent.branch_create("feature")
    clone = linked.clone(branch="feature")
    assert current_revision(clone) == link_pin_at(parent, mount)
    assert len(clone.history()) > 2, "the history below the start must read"


@pytest.mark.smoke
def test_a_forced_branch_create_over_a_pin_the_remote_lacks_keeps_the_branch_it_replaces(
    new_lore_repo,
):
    """A forced create that the remote's lack of a pin refuses, a dry run or not, leaves the
    branch it was to replace as it is, here and on the remote."""
    parent, _linked = make_parent_with_link(new_lore_repo)
    parent.branch_create("feature")
    push_revision(parent, "On feature", {"feature.txt": "feature\n"})
    replaced = parent.branch_info("feature")
    parent.branch_switch("main")
    leave_an_unpushed_merge_inside_the_link(parent)

    for options in ({"dry_run": True}, {}):
        with pytest.raises(LoreException) as refused:
            parent.branch_create("feature", force=True, **options)
        assert refused.value.returncode == INVALID_ARGUMENTS, str(refused.value)

    kept = parent.branch_info("feature")
    assert (kept.id, kept.local_latest) == (replaced.id, replaced.local_latest)
    assert remote_branch_ids(parent, "feature") == [replaced.id]


@pytest.mark.smoke
@pytest.mark.parametrize("change", ["none", "link update", "commit"])
def test_branch_create_over_a_pin_the_store_knows_asks_the_remote_for_no_content(
    new_lore_repo, change
):
    """A branch create over a link asks the remote whether it holds the pin only where the local
    store doesn't record that it does, which a fetch, a link update and an online commit do."""
    origin, linked = make_parent_with_link(new_lore_repo)
    linked.write_commit_push("Advance", {"advanced.txt": "advanced\n"})
    parent = origin.clone()
    if change == "link update":
        parent.link_update(DEFAULT_LINK_MOUNT)
    elif change == "commit":
        commit_through_mount(parent, {"linked.txt": "edited\n"})

    output = parent.branch_create("feature", debug=True)

    assert remote_branch_ids(linked, "feature"), "the linked branch must be created"
    assert not CONTENT_QUERY.search(output)


@pytest.mark.smoke
def test_branch_created_over_an_edit_below_an_older_pin_starts_at_the_newest_pin(
    new_lore_repo,
):
    """A repository two linked repositories link at different revisions, edited through the link
    at the older one, gets its branch at the newer one, and the edit stays staged. Its commit
    leaves that line, so it pushes once the branch is merged into the link, as no link below makes
    the create write a revision on the branch."""
    parent, shared = make_parent_reaching_shared_twice(new_lore_repo)
    shared.write_commit_push("Advance", {"advanced.txt": "advanced\n"})
    update_link(parent, "second/shared")
    newest = link_pin_at(parent, "second/shared")
    assert link_pin_at(parent, "first/shared") != newest, (
        "the links must pin two revisions"
    )
    write_and_stage_under(parent, {"shared.txt": "edited\n"}, "first/shared")
    staged = parse_status_json(parent.status(json=True))

    parent.branch_create("feature")

    assert_feature_starts_at(shared, newest)
    assert parse_status_json(parent.status(json=True)) == staged
    parent.commit("First commit")
    with pytest.raises(LinkDivergedError):
        parent.push()
    parent.branch_merge_start("feature", message="Merge feature", link="first/shared")
    parent.push()
    held = mounted_files(parent.clone(branch="feature"), "first/shared")
    assert held == {"shared.txt": "edited\n", "advanced.txt": "advanced\n"}


@pytest.mark.smoke
def test_branch_create_over_an_edit_below_an_older_pin_is_refused_where_it_repins_a_nested_link(
    new_lore_repo,
):
    """A repository linked at two revisions that link another on a branch they name, edited through
    the link at the older one, refuses a branch create, a dry run or not: the create writes a
    revision above the newer one, and the commit of the edit could join no line that holds it. Once
    both links pin one revision the create goes through, and the commit of the edit pushes."""
    parent, shared = make_parent_reaching_shared_twice(new_lore_repo)
    deep = make_repo(new_lore_repo, {"deep.txt": "deep\n"})
    add_a_link(shared, deep, link_path="deep")
    name_release_inside_the_link(shared, deep, "deep")
    for name in ("first", "second"):
        update_link(parent, f"{name}/shared")
    older = link_pin_at(parent, "first/shared")
    shared.write_commit_push("Advance", {"advanced.txt": "advanced\n"})
    update_link(parent, "second/shared")
    write_and_stage_under(parent, {"shared.txt": "edited\n"}, "first/shared")

    for options in ({"dry_run": True}, {}):
        with pytest.raises(LoreException) as refused:
            parent.branch_create("feature", **options)
        assert refused.value.returncode == INVALID_ARGUMENTS, str(refused.value)
        for repo in (shared, deep):
            assert not remote_branch_ids(repo, "feature")

    parent.link_update("second/shared", pin=older)
    parent.branch_create("feature")
    parent.commit("First commit")
    parent.push()
    clone = parent.clone(branch="feature")
    assert mounted_files(clone, "first/shared")["shared.txt"] == "edited\n"
    assert link_tracks(clone, "first/shared/deep")


@pytest.mark.smoke
def test_branch_create_over_a_link_an_unpushed_create_repinned_is_refused_until_it_is_pushed(
    new_lore_repo,
):
    """A branch create that moves a nested link onto its branch writes a revision of the outer
    linked repository and uploads nothing, so another create over it is refused until the
    branch is pushed."""
    parent, b, c, b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor", "nested"
    )
    name_release_inside_the_link(parent, c, nested_mount)
    parent.branch_create("feature")

    with pytest.raises(LoreException) as refused:
        parent.branch_create("next")
    assert refused.value.returncode == INVALID_ARGUMENTS, str(refused.value)

    parent.push()
    parent.branch_create("next")
    assert remote_branches_by_name(b)["next"]["latest"] == link_pin_at(parent, b_mount)


@pytest.mark.smoke
@pytest.mark.parametrize("edited", [False, True], ids=["clean", "edited"])
def test_branch_create_over_a_pin_the_remote_lacks_is_refused_until_it_is_pushed(
    new_lore_repo, scratch_dir, edited
):
    """A branch created over a link to a revision the linked repository committed offline, with an
    edit made on it or without, is refused, in a dry run too, and creates no branch. Once the
    linked repository's branch is pushed, the create starts the linked branch at that revision."""
    origin, linked_origin = make_parent_with_link(new_lore_repo)
    store = str(scratch_dir("store"))
    linked, parent = (
        repo.clone(use_shared_store=True, shared_store_path=store)
        for repo in (linked_origin, origin)
    )
    linked.write_commit_push(
        "Commit offline", {"linked.txt": "offline\n"}, offline=True
    )
    pin = current_revision(linked)
    parent.link_update(DEFAULT_LINK_MOUNT, pin=pin)
    if edited:
        parent.write_files({f"{DEFAULT_LINK_MOUNT}/new.txt": "new\n"})
        parent.stage(f"{DEFAULT_LINK_MOUNT}/new.txt")

    for options in ({"dry_run": True}, {}):
        with pytest.raises(LoreException) as refused:
            parent.branch_create("feature", **options)
        assert refused.value.returncode == INVALID_ARGUMENTS, str(refused.value)
    assert parent.branch_info().name == "main"
    assert remote_branch_ids(linked_origin, "feature") == []

    linked.push()
    parent.branch_create("feature")

    assert_feature_starts_at(linked_origin, pin)
    assert_first_commit_lands(parent, {f"{DEFAULT_LINK_MOUNT}/linked.txt": "offline\n"})


@pytest.mark.smoke
def test_branch_create_over_a_pin_the_remote_lacks_reuses_the_linked_branch(
    new_lore_repo, scratch_dir
):
    """A branch created over a link to a revision committed offline isn't refused where the linked
    repository holds a branch of its ID already, which it reuses at that branch's latest."""
    origin, linked_origin = make_parent_with_link(new_lore_repo)
    branch_id = "7a1b2c3d4e5f60718293a4b5c6d7e8f9"
    linked_origin.branch_create("feature", id=branch_id)
    latest = push_revision(linked_origin, "On feature", {"feature.txt": "feature\n"})
    store = str(scratch_dir("store"))
    linked, parent = (
        repo.clone(branch="main", use_shared_store=True, shared_store_path=store)
        for repo in (linked_origin, origin)
    )
    linked.write_commit_push(
        "Commit offline", {"linked.txt": "offline\n"}, offline=True
    )
    parent.link_update(DEFAULT_LINK_MOUNT, pin=current_revision(linked))

    output = parent.branch_create("feature", id=branch_id, json=True)

    [reused] = parse_jsonl(output, "linkBranchCreate")
    assert (reused["revision"], reused["reused"]) == (latest, True)


@pytest.mark.smoke
def test_link_push_onto_a_moved_link_branch_fails_as_diverged(new_lore_repo):
    """A link push onto a linked branch that moved on fails as a diverged link.

    Linked `main` moves on from another clone, so the commit made through the
    mount is not a fast-forward of it. A link update then refuses rather than
    drop that commit from the mount, unless forced.
    """
    parent, link_repo = make_parent_with_link(new_lore_repo)
    upstream = link_repo.clone()
    upstream.write_commit_push(
        "Move linked main", {"linked.txt": "moved on upstream\n"}
    )
    commit_through_mount(parent, {"linked.txt": "edited through the mount\n"})
    pin = link_pin_at(parent, DEFAULT_LINK_MOUNT)

    with pytest.raises(LinkDivergedError):
        parent.push()
    with pytest.raises(LoreException) as failure:
        parent.link_update(DEFAULT_LINK_MOUNT)

    assert failure.value.returncode == DIVERGENT, str(failure.value)
    assert "have diverged" in str(failure.value), str(failure.value)
    assert_link_holds(
        parent, DEFAULT_LINK_MOUNT, {"linked.txt": "edited through the mount\n"}
    )
    assert link_pin_at(parent, DEFAULT_LINK_MOUNT) == pin
    assert_nothing_staged(parent)

    parent.link_update(DEFAULT_LINK_MOUNT, force=True)

    assert (
        link_pin_at(parent, DEFAULT_LINK_MOUNT) == upstream.branch_info().remote_latest
    )
    assert_link_holds(parent, DEFAULT_LINK_MOUNT, {"linked.txt": "moved on upstream\n"})


@pytest.mark.smoke
def test_link_update_keeps_a_pin_ahead_of_its_link_branch(new_lore_repo):
    """A link pinned ahead of its branch's remote latest keeps its pin and reports it ahead."""
    parent, _link_repo = make_parent_with_link(new_lore_repo)
    commit_through_mount(parent, {"linked.txt": "edited through the mount\n"})
    pin = link_pin_at(parent, DEFAULT_LINK_MOUNT)

    output = parent.link_update(DEFAULT_LINK_MOUNT)

    assert "is ahead of remote branch" in output, output
    assert link_pin_at(parent, DEFAULT_LINK_MOUNT) == pin
    assert_link_holds(
        parent, DEFAULT_LINK_MOUNT, {"linked.txt": "edited through the mount\n"}
    )


@pytest.mark.smoke
def test_link_push_reports_every_diverged_link(new_lore_repo):
    """A push that stops at several diverged links names each of them."""
    parent, first_link = make_parent_with_link(new_lore_repo, "vendor/first")
    second_link = make_repo(new_lore_repo, {"linked.txt": "second linked content\n"})
    add_a_link(parent, second_link, link_path="vendor/second")

    for link_repo in (first_link, second_link):
        link_repo.clone().write_commit_push(
            "Move linked main", {"linked.txt": "moved on upstream\n"}
        )
    edits = {
        "vendor/first/linked.txt": "edited through the first mount\n",
        "vendor/second/linked.txt": "edited through the second mount\n",
    }
    parent.write_files(edits)
    parent.stage(list(edits))
    parent.commit("Edit through both mounts")

    with pytest.raises(LinkDivergedError) as failure:
        parent.push(json=True)

    output = str(failure.value)
    completes = parse_jsonl(output, "complete")
    error_logs = [log for log in parse_jsonl(output, "log") if log["level"] == "error"]
    assert [complete["status"] for complete in completes] == [52], completes
    # The failing completion logs its own error, beside one line for the other failure.
    assert len(error_logs) == 2, error_logs


@pytest.mark.smoke
def test_push_of_a_diverged_layer_pushes_nothing(new_lore_repo):
    """A push whose layer has diverged fails before it pushes the repository."""
    parent = make_repo(new_lore_repo, {DEFAULT_PARENT_FILE: "baseline\n"})
    layer_repo = make_repo(
        new_lore_repo,
        {"lay/layered.txt": b"layer content"},
        message=None,
        name=parent.name + "_layer",
    )
    parent.layer_add("lay", layer_repo, "lay/")
    pushed = parent.branch_info().remote_latest

    layer_repo.write_commit_push(
        "Move layer main", {"lay/layered.txt": b"moved on upstream"}
    )
    edits = {
        "lay/layered.txt": "edited through the parent\n",
        DEFAULT_PARENT_FILE: "edited\n",
    }
    parent.write_files(edits)
    parent.stage(list(edits))
    parent.commit("Edit the layer and the parent")

    with pytest.raises(BranchDivergedError):
        parent.push()

    assert parent.branch_info().remote_latest == pushed


@pytest.mark.smoke
@pytest.mark.parametrize("link", [None, "second/shared"])
def test_link_commit_onto_a_linked_branch_moved_since_its_pin_is_refused(
    new_lore_repo, link
):
    """An edit made through a mount pinning a revision its linked branch has moved on from fails
    the commit, of the parent or of the link alone, as advanced, leaving the branch at the revision
    the other mount committed, which a push publishes. Forced, the commit stores its revision over
    the branch's latest, a diverged revision of it, which a push refuses."""
    parent, shared = make_parent_reaching_shared_twice(new_lore_repo)
    commit_through_mount(
        parent, {"first-edit.txt": "edited through first\n"}, "first/shared"
    )
    committed = link_pin_at(parent, "first/shared")
    parent.write_files({"second/shared/second-edit.txt": "edited through second\n"})
    parent.stage("second/shared/second-edit.txt")

    with pytest.raises(LoreException) as refused:
        parent.commit("Edit the shared repository through second", link=link)

    assert refused.value.returncode == 41, "the commit exits with BranchAdvanced"
    parent.push()
    shared.sync()
    assert shared.branch_info().local_latest == committed

    parent.commit("Edit the shared repository through second", link=link, force=True)
    assert link_pin_at(parent, "second/shared") != committed
    with pytest.raises(LinkDivergedError):
        parent.push()


@pytest.mark.smoke
@pytest.mark.parametrize("pushed", [False, True], ids=["unpushed", "pushed"])
@pytest.mark.parametrize(
    "commit_staged",
    [
        lambda repo, message: repo.commit(message),
        partial(commit_staged_through_link, link_path="second/shared"),
    ],
    ids=["parent", "link"],
)
def test_link_commit_refused_as_advanced_commits_after_its_remedy(
    new_lore_repo, commit_staged, pushed
):
    """A commit through a mount pinning a revision its linked branch has moved on from, through
    another mount, pushed or not, is refused as advanced, and once the mount's changes are
    unstaged and the mount is moved onto that latest, the commit succeeds and a push publishes
    both edits."""
    parent, _shared = make_parent_reaching_shared_twice(new_lore_repo)
    commit_through_mount(
        parent, {"first-edit.txt": "edited through first\n"}, "first/shared"
    )
    committed = link_pin_at(parent, "first/shared")
    if pushed:
        parent.push()
    parent.write_files({"second/shared/second-edit.txt": "edited through second\n"})
    parent.stage("second/shared/second-edit.txt")

    with pytest.raises(BranchAdvanced):
        commit_staged(parent, "Edit the shared repository through second")

    parent.file_unstage(".")
    parent.link_update("second/shared", pin=committed)
    parent.stage("second/shared/second-edit.txt")
    commit_staged(parent, "Edit the shared repository through second")
    parent.push()

    assert_link_holds(
        parent.clone(),
        "second/shared",
        {
            "shared.txt": "shared content\n",
            "first-edit.txt": "edited through first\n",
            "second-edit.txt": "edited through second\n",
        },
    )


@pytest.mark.smoke
def test_link_commit_onto_a_linked_branch_split_from_its_pin_commits_after_a_merge(
    new_lore_repo,
):
    """A commit through a link pinning a revision on another line than the instance's unpushed
    latest of the linked branch is refused as advanced, and once the changes are unstaged, the
    link is moved onto that latest and the branch is merged into it, the commit succeeds and a
    push publishes every edit."""
    parent, linked = make_parent_with_link(new_lore_repo, "vendor/lib")
    linked.write_commit_push("Edit the linked repository", {"pushed.txt": "pushed\n"})
    pushed = linked.branch_info().local_latest
    commit_through_mount(parent, {"local.txt": "local\n"}, "vendor/lib")
    local = link_pin_at(parent, "vendor/lib")
    parent.link_update("vendor/lib", pin=pushed)
    parent.commit("Pin the pushed revision")
    parent.write_files({"vendor/lib/x.txt": "x\n"})
    parent.stage("vendor/lib/x.txt")

    with pytest.raises(BranchAdvanced):
        parent.commit("Edit through the mount")

    parent.file_unstage(".")
    parent.link_update("vendor/lib", pin=local)
    parent.branch_merge_start(
        linked.branch_info().name, message="Merge the branch", link="vendor/lib"
    )
    parent.stage("vendor/lib/x.txt")
    parent.commit("Edit through the mount")
    parent.push()

    held = mounted_files(parent.clone(), "vendor/lib")
    assert {name: held.get(name) for name in ("pushed.txt", "local.txt", "x.txt")} == {
        "pushed.txt": "pushed\n",
        "local.txt": "local\n",
        "x.txt": "x\n",
    }


@pytest.mark.smoke
@pytest.mark.parametrize(
    "commit_through", [commit_through_mount, commit_through_link], ids=["parent", "link"]
)
def test_link_commit_after_a_sync_moved_the_pin_ahead_commits(new_lore_repo, commit_through):
    """A commit through a link whose pin a sync moved ahead of the instance's latest of the linked
    branch, which another instance pushed onto, commits on the pin, and a push publishes it."""
    parent, linked = make_parent_with_link(new_lore_repo, "vendor/lib")
    first, second = parent.clone(), parent.clone()
    commit_through(second, {"b.txt": "second\n"}, "vendor/lib")
    second.push()
    first.sync()
    commit_through(first, {"a.txt": "first\n"}, "vendor/lib")
    a_rev = link_pin_at(first, "vendor/lib")
    first.push()
    second.sync()

    commit_through(second, {"x.txt": "x\n"}, "vendor/lib")
    second.push()

    linked.sync()
    assert linked.revision_history()[-2].signature == a_rev
    assert linked.branch_info().remote_latest == link_pin_at(second, "vendor/lib")
    held = mounted_files(parent.clone(), "vendor/lib")
    assert {name: held.get(name) for name in ("a.txt", "b.txt", "x.txt")} == {
        "a.txt": "first\n",
        "b.txt": "second\n",
        "x.txt": "x\n",
    }


@pytest.mark.smoke
def test_link_commit_after_a_sync_moved_both_mounts_ahead_commits(new_lore_repo):
    """With a repository mounted twice, a commit through one mount after a sync moved both pins
    ahead of the instance's latest of the linked branch commits, and the push leaves every mount
    pinning the linked branch's remote latest."""
    parent = make_repo(new_lore_repo, {"parent.txt": "parent content\n"})
    linked = make_repo(
        new_lore_repo, {"a/linked.txt": "linked\n", "b/linked.txt": "linked\n"}
    )
    for name in ("a", "b"):
        add_a_link(parent, linked, f"/{name}", link_path=f"vendor/{name}")
    first, second = parent.clone(), parent.clone()
    commit_through_mount(second, {"b.txt": "second\n"}, "vendor/a")
    second.push()
    first.sync()
    commit_through_mount(first, {"a.txt": "first\n"}, "vendor/a")
    first.push()
    second.sync()

    commit_through_mount(second, {"x.txt": "x\n"}, "vendor/b")
    second.push()

    latest = linked.branch_info().remote_latest
    assert [link_pin_at(second, mount) for mount in ("vendor/a", "vendor/b")] == [
        latest,
        latest,
    ]


@pytest.mark.smoke
def test_link_merge_brings_a_mount_up_to_its_linked_branch(new_lore_repo):
    """A merge of its branch into a mount whose linked branch moved on from its pin, through
    another mount, commits the merge, and an edit made under the mount then commits on top of it,
    which a push publishes."""
    parent, _shared = make_parent_reaching_shared_twice(new_lore_repo)
    parent.write_commit_push(
        "Edit the shared repository through first",
        {"first/shared/first-edit.txt": "edited through first\n"},
    )
    parent.write_files({"second/shared/second-edit.txt": "edited through second\n"})

    parent.branch_merge_start(
        "main", link="second/shared", message="Merge main into second"
    )
    parent.stage("second/shared/second-edit.txt")
    parent.commit("Edit the shared repository through second")
    parent.push()

    assert_link_holds(
        parent.clone(),
        "second/shared",
        {
            "shared.txt": "shared content\n",
            "first-edit.txt": "edited through first\n",
            "second-edit.txt": "edited through second\n",
        },
    )


@pytest.mark.smoke
def test_link_push_pushes_a_repository_two_links_reach_once(new_lore_repo):
    """Two linked repositories that both link a third push the third once, at the
    newest revision either of them names, which holds the other."""
    parent, shared = make_parent_reaching_shared_twice(new_lore_repo)

    # Each edit lands on the shared branch's latest revision, which the second
    # mount is moved onto first, so the revisions the two name are on one line.
    for name in ("first", "second"):
        if name == "second":
            first_pin = link_pin_at(parent, "first/shared")
            parent.link_update(f"{name}/shared", pin=first_pin)
            parent.commit(f"Move {name}/shared onto the first edit")
        mounted_file = f"{name}/shared/{name}-edit.txt"
        parent.write_files({mounted_file: f"edited through {name}\n"})
        parent.stage(mounted_file)
        parent.commit(f"Edit the shared repository through {name}")

    shared_pushes = [
        event
        for event in parse_jsonl(parent.push(json=True), "branchPush")
        if event["repository"] == shared.get_id()
    ]

    assert len(shared_pushes) == 1, (
        "Both links reach the shared repository on one branch, which should be "
        f"pushed once, got {len(shared_pushes)}: {shared_pushes}"
    )
    verify = parent.clone()
    assert verify.file_exists("first/shared/first-edit.txt")
    assert verify.file_exists("second/shared/first-edit.txt")
    assert verify.file_exists("second/shared/second-edit.txt")


@pytest.mark.smoke
def test_link_branch_archive_leaves_child_branch(new_lore_repo):
    """Archiving a branch in a parent does not remove the linked repository's.

    Branch create cascades into the linked repository using the same branch ID.
    Archiving in the parent then touches only the parent.
    """
    parent, link_repo = make_parent_with_link(new_lore_repo)

    # Branch create switches the parent onto the new branch and cascades.
    parent.branch_create("feature")
    parent_branch_id = parent.branch_info("feature").id

    cascaded = remote_branch_ids(link_repo, "feature")
    assert len(cascaded) == 1, (
        f"Branch create should cascade one 'feature' branch into the linked "
        f"repository, got {cascaded}"
    )
    assert cascaded[0] == parent_branch_id, (
        f"Cascaded branch should carry the parent branch ID {parent_branch_id}, "
        f"got {cascaded[0]}"
    )

    # The current branch cannot be archived, so step off it first.
    parent.branch_switch("main")
    parent.branch_archive("feature")

    assert not parent.has_branch("feature"), (
        "Archived branch should be gone from the parent's branch list"
    )

    survivor = remote_branch_ids(link_repo, "feature")
    assert len(survivor) == 1, (
        f"The linked repository should keep its branch when the parent "
        f"archives, got {survivor}"
    )
    assert survivor[0] == parent_branch_id, (
        "The linked branch should be untouched by the parent archive, ID included"
    )


@pytest.mark.smoke
def test_link_archived_parent_branch_does_not_disturb_link_resolution(new_lore_repo):
    """An archived parent branch is inert while the linked branch still exists.

    A link is pinned to a revision in the parent's state, not to a branch name,
    so switch, sync and link resolution never go through the archived branch.
    """
    parent, link_repo = make_parent_with_link(new_lore_repo)

    # A sibling branch to switch through after the archive, so the switch is a
    # real branch change rather than a switch onto the current branch.
    parent.branch_create("sibling")
    parent.branch_switch("main")

    parent.branch_create("feature")
    parent.write_commit_push(
        "Commit inside the link mount on feature",
        {f"{DEFAULT_LINK_MOUNT}/on-feature.txt": "written on the feature branch\n"},
    )

    parent.branch_switch("main")
    parent.branch_archive("feature")

    assert any(e["name"] == "feature" for e in remote_branch_entries(link_repo)), (
        "Precondition: the linked branch outlives the parent's archive"
    )

    # main is unaffected: the link still resolves and its content is present.
    parent.sync()
    assert parent.file_exists(f"{DEFAULT_LINK_MOUNT}/linked.txt"), (
        "Linked content should still be present on main after archiving another branch"
    )
    assert not parent.file_exists(f"{DEFAULT_LINK_MOUNT}/on-feature.txt"), (
        "main should see its own pinned revision of the link, not the archived branch's"
    )

    links = parent.link_list()
    assert link_repo.get_id() in links, (
        f"Link should still resolve after the archive: {links}"
    )
    assert "[Error]" not in links, f"link list should not report an error: {links}"

    # Switching away and back still works with the archived branch present.
    parent.branch_switch("sibling")
    parent.branch_switch("main")
    assert parent.branch_list().current_branch == "main", (
        "Branch switch should work with an archived branch present"
    )


# ---------------------------------------------------------------------------
# Branch archive cascading into links.
# ---------------------------------------------------------------------------


@pytest.mark.smoke
def test_link_branch_archive_warns_of_refusing_link(new_lore_repo):
    """A link refusing the archive is a warning naming its repository: the archive succeeds."""
    repo, link_repo = make_parent_with_link(new_lore_repo)

    repo.branch_create("feature")
    repo.push()
    repo.branch_switch("main")

    link_repo.branch_protect("feature")

    output = repo.branch_archive("feature", include_links=True, json=True)

    complete = parse_complete_json(output)
    assert complete is not None and complete["status"] == 0, (
        f"Expected the archive to succeed, got: {output}"
    )
    warnings = [
        log["message"] for log in parse_jsonl(output, "log") if log["level"] == "warn"
    ]
    assert any(link_repo.get_id() in message for message in warnings), (
        f"Expected a warning naming the linked repository, got: {output}"
    )
    assert link_repo.branch_list(remote=True).has_remote_branch("feature"), (
        f"Expected the protected link branch to survive, got: {link_repo.branch_list(remote=True)}"
    )


@pytest.fixture
def stoppable_remote_url(request, tmp_path_factory, lore_server_executable_path):
    """The URL of a server of the test's own, and a function that stops it."""
    shared_port = allocate_free_port()
    ports = {
        "quic": shared_port,
        "grpc": shared_port,
        "http": allocate_free_port(),
        "internal": allocate_free_port(),
    }
    server_root, server_env = generate_server_config(request, tmp_path_factory, ports)
    server = lore_local_server(server_root, server_env, lore_server_executable_path)
    next(server)
    yield f"lore://127.0.0.1:{ports['quic']}/", lambda: next(server, None)
    next(server, None)


@pytest.mark.smoke
def test_link_branch_archive_warns_of_unreachable_link_remote(
    new_lore_repo, stoppable_remote_url
):
    """A link whose remote can't be reached is a warning naming its repository, beside the
    failure of the outer remote archive."""
    remote_url, stop_remote = stoppable_remote_url
    repo, link_repo = make_parent_with_link(
        partial(new_lore_repo, remote_url=remote_url)
    )
    repo.branch_create("feature")
    repo.push()
    repo.branch_switch("main")

    stop_remote()
    output = repo.branch_archive("feature", include_links=True, json=True, check=False)

    complete = parse_complete_json(output)
    assert complete is not None and complete["status"] != 0, (
        f"Expected the outer remote archive to fail, got: {output}"
    )
    warnings = [
        log["message"] for log in parse_jsonl(output, "log") if log["level"] == "warn"
    ]
    assert any(link_repo.get_id() in message for message in warnings), (
        f"Expected a warning naming the linked repository, got: {output}"
    )


@pytest.mark.smoke
def test_link_branch_archive_multiple_links(new_lore_repo):
    """`--include-links` archives the branch in the parent and every configured link, and
    reports a single archived branch, not one line per link."""
    repo, second_repo, third_repo = make_parent_with_two_links(new_lore_repo)

    repo.branch_create("feature")
    repo.push()
    for link in (second_repo, third_repo):
        assert link.branch_list(remote=True).has_remote_branch("feature"), (
            f"Expected branch create to cascade into {link.name}"
        )

    repo.branch_switch("main")
    output = repo.branch_archive("feature", include_links=True, json=True)

    assert parse_jsonl(output, "branchArchive") == [
        {"name": "feature", "local": True, "remote": True}
    ], output
    for archived in (repo, second_repo, third_repo):
        assert remote_branch_names(archived) == ["main"], (
            f"Expected only 'main' remaining in {archived.name}, got: {archived.branch_list(remote=True)}"
        )


@pytest.mark.smoke
def test_link_branch_archive_single_link(new_lore_repo):
    """`--link <path>` archives the branch in that link and no other."""
    repo, second_repo, third_repo = make_parent_with_two_links(new_lore_repo)

    repo.branch_create("feature")
    repo.push()
    repo.branch_switch("main")

    repo.branch_archive("feature", link="sec")

    assert remote_branch_names(second_repo) == ["main"], (
        f"Expected the scoped link to be archived, got: {second_repo.branch_list(remote=True)}"
    )
    assert third_repo.branch_list(remote=True).has_remote_branch("feature"), (
        f"Expected the other link to be left alone, got: {third_repo.branch_list(remote=True)}"
    )


@pytest.mark.smoke
def test_link_branch_archive_unknown_link_errors(new_lore_repo):
    """`--link` naming a path that is not a link is an error, not a silent no-op."""
    repo, link_repo = make_parent_with_link(new_lore_repo)

    repo.branch_create("feature")
    repo.push()
    repo.branch_switch("main")

    with pytest.raises(LoreException) as refused:
        repo.branch_archive("feature", link=DEFAULT_PARENT_FILE)

    assert refused.value.returncode == NOT_A_LINK, str(refused.value)
    assert link_repo.branch_list(remote=True).has_remote_branch("feature"), (
        f"Expected the link to be left alone, got: {link_repo.branch_list(remote=True)}"
    )


@pytest.mark.smoke
def test_link_branch_archive_link_flags_conflict(new_lore_repo):
    """`--include-links` and `--link` are mutually exclusive."""
    repo, _link_repo = make_parent_with_link(new_lore_repo)

    with pytest.raises(LoreException) as refused:
        repo.branch_archive("feature", include_links=True, link=DEFAULT_LINK_MOUNT)

    assert refused.value.returncode == USAGE_ERROR, str(refused.value)


@pytest.mark.smoke
def test_link_branch_archive_local_keeps_link_remote(new_lore_repo):
    """`--local --include-links` archives the link's local cache only, leaving
    the link's remote branch in place.
    """
    repo, link_repo = make_parent_with_link(new_lore_repo)

    repo.branch_create("feature")
    repo.push()

    repo.branch_switch("main")
    repo.branch_archive("feature", local=True, include_links=True)

    assert sorted(repo.branch_list().local_branches) == ["main"], (
        f"Expected only 'main' remaining locally, got: {repo.branch_list()}"
    )
    assert link_repo.branch_list(remote=True).has_remote_branch("feature"), (
        f"Expected the link remote branch to remain, got: {link_repo.branch_list(remote=True)}"
    )


@pytest.mark.smoke
def test_link_branch_archive_tolerates_already_archived_link(new_lore_repo):
    """Archiving a branch a link already archived is not an error."""
    repo, link_repo = make_parent_with_link(new_lore_repo)

    repo.branch_create("feature")
    repo.push()
    repo.branch_switch("main")

    link_repo.branch_switch("main")
    link_repo.branch_archive("feature")

    repo.branch_archive("feature", include_links=True)

    assert remote_branch_names(repo) == ["main"], (
        f"Expected only 'main' remaining in the parent, got: {repo.branch_list(remote=True)}"
    )
    assert remote_branch_names(link_repo) == ["main"], (
        f"Expected only 'main' remaining in the link, got: {link_repo.branch_list(remote=True)}"
    )


@pytest.mark.smoke
def test_link_branch_archive_current_leaves_links(new_lore_repo):
    """Refusing to archive the current branch leaves the links alone."""
    repo, link_repo = make_parent_with_link(new_lore_repo)

    repo.branch_create("feature")
    repo.push()

    repo.branch_archive("feature", include_links=True, check=False)

    assert link_repo.branch_list(remote=True).has_remote_branch("feature"), (
        f"Expected the link branch to be untouched, got: {link_repo.branch_list(remote=True)}"
    )


@pytest.mark.smoke
def test_link_branch_archive_skips_auto_follow_disabled_link(new_lore_repo):
    """A link with auto-follow disabled never received the branch from the
    create cascade, so `--include-links` leaves its branches as they were.
    """
    repo, link_repo = make_parent_with_link(new_lore_repo, disable_branching=True)

    branches_before = remote_branch_names(link_repo)

    repo.branch_create("feature")
    repo.push()
    repo.branch_switch("main")

    repo.branch_archive("feature", include_links=True)

    assert remote_branch_names(repo) == ["main"], (
        f"Expected only 'main' remaining in the parent, got: {repo.branch_list(remote=True)}"
    )
    assert remote_branch_names(link_repo) == branches_before, (
        f"Expected link branches {branches_before}, got: {link_repo.branch_list(remote=True)}"
    )


@pytest.mark.smoke
def test_link_branch_archive_single_auto_follow_disabled_link_errors(new_lore_repo):
    """Naming an auto-follow-disabled link with `--link` is refused, rather than
    deleting a branch the create cascade never put there.
    """
    repo, link_repo = make_parent_with_link(new_lore_repo, disable_branching=True)

    branches_before = remote_branch_names(link_repo)

    repo.branch_create("feature")
    repo.push()
    repo.branch_switch("main")

    with pytest.raises(LoreException) as refused:
        repo.branch_archive("feature", link=DEFAULT_LINK_MOUNT)

    assert refused.value.returncode == INVALID_ARGUMENTS, str(refused.value)
    assert remote_branch_names(link_repo) == branches_before, (
        f"Expected link branches {branches_before}, got: {link_repo.branch_list(remote=True)}"
    )


@pytest.mark.smoke
def test_link_branch_archive_repository_linked_twice(new_lore_repo):
    """A repository mounted at two paths is archived once and reaches the
    branches it had before the create.
    """
    repo = make_repo(new_lore_repo, {"main.txt": b"main content"}, message=None)
    link_repo = make_repo(
        new_lore_repo,
        {"first/link.txt": b"link content", "second/link.txt": b"link content"},
        message=None,
        name=repo.name + "_link",
    )

    repo.link_add("first", link_repo.get_id(), "/first")
    repo.link_add("second", link_repo.get_id(), "/second")
    repo.commit("add links")
    repo.push()

    branches_before = remote_branch_names(link_repo)

    repo.branch_create("feature")
    repo.push()
    repo.branch_switch("main")

    output = repo.branch_archive("feature", include_links=True, json=True)

    assert parse_jsonl(output, "branchArchive") == [
        {"name": "feature", "local": True, "remote": True}
    ], output
    assert remote_branch_names(link_repo) == branches_before, (
        f"Expected link branches {branches_before}, got: {link_repo.branch_list(remote=True)}"
    )


# ---------------------------------------------------------------------------
# Switching between a folder and the link that replaced it.
# ---------------------------------------------------------------------------

# Each replacement's setup, with the branch holding the folder and the one holding
# the link, which the setup leaves checked out.
_REPLACEMENTS = {
    "link_replaced_the_folder": (folder_replaced_by_a_link, "main", "feature"),
    "folder_replaced_the_link": (link_replaced_by_its_folder, "feature", "main"),
}


@pytest.mark.smoke
@pytest.mark.parametrize("link_content", ["identical", "edited"])
@pytest.mark.parametrize("replacement", sorted(_REPLACEMENTS))
def test_switching_off_a_link_onto_a_folder_restores_the_folder(
    new_lore_repo, replacement, link_content
):
    """Switching from the branch holding a link to the branch holding the folder
    of its content realizes the folder, whichever of the two replaced the other
    and whether or not the folder's content matches the link's, and switching
    back and forth keeps both sides intact."""
    setup, folder_branch, link_branch = _REPLACEMENTS[replacement]
    parent, source = setup(new_lore_repo)
    if link_content == "edited":
        parent.write_commit_push(
            "Edit the link", {"shared/a.txt": "a edited in the link\n"}
        )

    for _ in range(2):
        parent.branch_switch(folder_branch)
        assert_holds_folder(parent)
        parent.branch_switch(link_branch)
        assert_holds_link(parent, source)


@pytest.mark.smoke
def test_syncing_off_a_link_that_replaced_a_folder_restores_the_folder(new_lore_repo):
    """Syncing to the revision before a link replaced the folder realizes the
    folder, and syncing back realizes the link."""
    parent, source = folder_replaced_by_a_link(new_lore_repo)
    folder_revision = parent.branch_info("main").local_latest

    parent.sync(folder_revision)
    assert_holds_folder(parent)
    parent.sync()
    assert_holds_link(parent, source)


@pytest.mark.smoke
def test_syncing_a_dependency_set_off_a_link_realizes_the_folder(new_lore_repo):
    """A sync restricted to a file the folder holds below the link it replaces
    removes the link and lands the folder whole, the file holding the folder's
    content though the link held other content there."""
    parent, _source = folder_replaced_by_a_link(new_lore_repo)
    folder_revision = parent.branch_info("main").local_latest
    parent.write_commit_push(
        "Edit the link", {"shared/a.txt": "a edited in the link\n"}
    )

    parent.sync(folder_revision, root_files=["shared/a.txt"])

    assert_holds_folder(parent)
    assert link_entries(parent) == [], "the link must be removed"


@pytest.mark.smoke
def test_syncing_off_a_link_while_widening_the_view_restores_the_folder(
    new_lore_repo, scratch_dir
):
    """A sync off the link that widens a view excluding a file of the mount
    realizes the folder whole, over a file written at the excluded path that
    holds the folder's content."""
    parent, _source = folder_replaced_by_a_link(new_lore_repo)
    folder_revision = parent.branch_info("main").local_latest
    parent.sync(view=view_file(scratch_dir, "narrow", ["/shared/a.txt"]))
    assert not parent.path_exists("shared/a.txt"), "the view must exclude the file"
    parent.write_files({"shared/a.txt": "a original\n"})

    parent.sync(folder_revision, view=view_file(scratch_dir, "wide", []))
    assert_holds_folder(parent)


@pytest.mark.smoke
def test_syncing_to_a_link_the_view_reincludes_into_realizes_what_it_keeps(
    new_lore_repo, scratch_dir
):
    """A sync that adds a link under a view excluding the mount and re-including
    one of its files realizes that file alone."""
    parent = make_repo(new_lore_repo, {"main-file.txt": "main\n"})
    unlinked = parent.branch_info("main").local_latest
    source = make_repo(
        new_lore_repo, {"kept.txt": "kept\n", "dropped.txt": "dropped\n"}
    )
    add_a_link(parent, source, link_path="linked/repo")
    view = view_file(scratch_dir, "narrow", ["/linked/repo/", "!/linked/repo/kept.txt"])
    parent.sync(unlinked, view=view)

    parent.sync()

    assert working_tree_files(parent, "linked", directories=True) == [
        "linked/repo",
        "linked/repo/kept.txt",
    ], "the sync must realize only the file the view re-includes"


@pytest.mark.smoke
@pytest.mark.parametrize("discard", [None, "reset", "force"])
def test_switching_off_a_link_over_a_local_edit_the_folder_would_overwrite(
    new_lore_repo, discard
):
    """A local edit to a linked file the folder holds differently refuses the
    switch and is left in place, unless the switch is told to discard local
    work, which lands the folder whole."""
    parent, _source = folder_replaced_by_a_link(new_lore_repo)
    parent.write_files({"shared/a.txt": "a edited locally\n"})

    if discard:
        parent.branch_switch("main", **{discard: True})
        assert_holds_folder(parent)
    else:
        with pytest.raises(LocalChanges):
            parent.branch_switch("main")
        assert read_text(parent, "shared/a.txt") == "a edited locally\n", (
            "the local edit must be kept"
        )


@pytest.mark.smoke
def test_switching_off_a_link_keeps_a_local_edit_holding_the_folder_content(
    new_lore_repo,
):
    """A local edit to a linked file that leaves it holding what the folder holds
    is no conflict, and the switch leaves the file holding that content."""
    parent, _source = folder_replaced_by_a_link(new_lore_repo)
    parent.write_commit_push(
        "Edit the link", {"shared/a.txt": "a edited in the link\n"}
    )
    parent.write_files({"shared/a.txt": "a original\n"})

    parent.branch_switch("main")
    assert_holds_folder(parent)


# ---------------------------------------------------------------------------
# Leaving a link mount that holds local work.
# ---------------------------------------------------------------------------


@pytest.mark.smoke
@pytest.mark.parametrize("target", ["main", "folder"])
def test_switching_off_a_link_refuses_to_delete_a_local_edit_in_the_mount(
    new_lore_repo, target
):
    """Switching to a branch without the link is refused while a file the link
    tracks holds a local edit, with and without `--dry-run`, naming the file and
    leaving the mount and the branch untouched."""
    parent, _branched_from = link_on_feature_with_local_work(new_lore_repo)
    head_before = parent.branch_info().local_latest

    for dry_run in (True, False):
        with pytest.raises(LocalChanges) as refused:
            parent.branch_switch(target, dry_run=dry_run)
        assert "vendor/linked.txt" in str(refused.value), (
            "the refusal must name the edited file"
        )
        assert_local_work_kept(parent)

    assert parent.branch_info().local_latest == head_before, (
        "a refused switch must leave the branch where it was"
    )


@pytest.mark.smoke
def test_switching_off_a_link_with_force_discards_local_work_in_the_mount(
    new_lore_repo,
):
    """`--force` takes the switch anyway and removes the mount."""
    parent, _branched_from = link_on_feature_with_local_work(new_lore_repo)

    parent.branch_switch("main", force=True)

    assert not parent.path_exists("vendor"), "the forced switch must remove the mount"


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform == "win32",
    reason="denying reads needs privileges on Windows",
)
@pytest.mark.parametrize(
    ("kind", "path"),
    [("unlistable", "vendor/sub"), ("unreadable", "vendor/linked.txt")],
)
def test_leaving_a_link_refuses_what_it_cannot_read(new_lore_repo, kind, path):
    """A directory that cannot be listed or a file that cannot be read in the
    mount may hide local work. The switch and `link remove` refuse before removing
    anything, naming the path. The unreadable file holds an edit of the same size,
    so the size alone does not tell."""
    content = "LINKED\n" if kind == "unreadable" else "linked\n"
    parent, _branched_from = link_on_feature_with_local_work(
        new_lore_repo, {"vendor/linked.txt": content} if kind == "unreadable" else {}
    )
    absolute = os.path.join(parent.path, path)
    os.chmod(absolute, 0o000)
    try:
        for leave in (
            lambda: parent.branch_switch("main"),
            lambda: parent.link_remove("vendor"),
        ):
            with pytest.raises(LocalChanges) as refused:
                leave()
            assert path in str(refused.value), "the refusal must name the path"
    finally:
        os.chmod(absolute, 0o755 if kind == "unlistable" else 0o644)

    assert parent.path_exists("vendor/sub/inner.txt"), "a refusal must remove nothing"
    assert read_text(parent, "vendor/linked.txt") == content, (
        "the file must be kept as it was"
    )


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform == "win32",
    reason="symbolic links need privileges on Windows",
)
def test_switching_off_a_link_keeps_a_symbolic_link_in_the_mount(new_lore_repo):
    """A symbolic link in the mount is no file the link tracks: the switch removes
    the link's content around it and keeps the symbolic link itself."""
    parent, _branched_from = link_on_feature_with_local_work(new_lore_repo, {})
    os.symlink("sub", os.path.join(parent.path, "vendor", "alias"))

    output = parent.branch_switch("main")

    assert "Kept 1 untracked entry in link mount vendor" in output
    assert os.path.islink(os.path.join(parent.path, "vendor", "alias"))
    assert not parent.path_exists("vendor/linked.txt"), "the link's content must go"


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform == "win32",
    reason="symbolic links need privileges on Windows",
)
@pytest.mark.parametrize("leave", ["switch", "link remove"])
def test_leaving_a_link_whose_mount_is_a_symbolic_link_follows_it_nowhere(
    new_lore_repo, tmp_path, leave
):
    """A mount replaced by a symbolic link to a directory outside the repository
    is kept as the link, and nothing in that directory is removed. A switch to the
    folder, which would write through the link, is refused, though the directory
    holds the folder's file with its content."""
    parent, _branched_from = link_on_feature_with_local_work(new_lore_repo, {})
    mount = os.path.join(parent.path, "vendor")
    outside = os.path.join(tmp_path, "vendor")
    shutil.move(mount, outside)
    with open(os.path.join(outside, "other.txt"), "w") as output_file:
        output_file.write("other\n")
    os.symlink(outside, mount)

    with pytest.raises(LocalChanges) as refused:
        parent.branch_switch("folder")
    assert "vendor" in str(refused.value), "the refusal must name the mount"

    if leave == "switch":
        parent.branch_switch("main")
    else:
        parent.link_remove("vendor")

    assert os.path.islink(mount), "the symbolic link must be kept"
    assert sorted(os.listdir(outside)) == ["linked.txt", "other.txt", "sub"], (
        "nothing outside the repository may be removed"
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("rule", "label"),
    [(None, "untracked"), ("ignore", "ignored"), ("view", "view-excluded")],
)
def test_switching_off_a_link_keeps_what_it_does_not_track_in_the_mount(
    new_lore_repo, rule, label
):
    """Switching to a branch without the link removes the files it tracks and the
    folders they leave empty, and keeps an untracked file and what the ignore or
    view rules exclude, as deleting a folder does, and says so."""
    kept = "vendor/private/note.txt"
    parent, _branched_from = link_on_feature_with_local_work(
        new_lore_repo, {kept: "local\n"}
    )
    if rule is not None:
        rules = parent.ignore_file() if rule == "ignore" else f"{parent.dot_dir()}/view"
        with parent.open_file(rules, "w+") as rules_file:
            rules_file.write("/vendor/private\n")

    output = parent.branch_switch("main")

    assert f"Kept 1 {label} entry in link mount vendor" in output
    assert not parent.path_exists("vendor/linked.txt"), "the link's content must go"
    assert not parent.path_exists("vendor/sub"), "a folder left empty must go"
    assert read_text(parent, kept) == "local\n", "the file must be kept"


@pytest.mark.smoke
@pytest.mark.parametrize(
    "kind",
    [
        "file",
        pytest.param(
            "symlink",
            marks=pytest.mark.skipif(
                sys.platform == "win32",
                reason="symbolic links need privileges on Windows",
            ),
        ),
    ],
)
def test_switching_off_a_link_refuses_an_ignored_file_in_the_way(new_lore_repo, kind):
    """An ignored file or symbolic link the switch would keep in the mount refuses
    the switch where the target branch writes a file at its path, naming it. A
    write there would follow the link out of the mount."""
    in_the_way = "vendor/other.txt"
    parent, _branched_from = link_on_feature_with_local_work(
        new_lore_repo, {in_the_way: "ignored\n"} if kind == "file" else {}
    )
    if kind == "symlink":
        os.symlink(
            os.path.join(parent.path, "root.txt"), os.path.join(parent.path, in_the_way)
        )
    with parent.open_file(parent.ignore_file(), "w+") as rules_file:
        rules_file.write("other.txt\n")

    with pytest.raises(LocalChanges) as refused:
        parent.branch_switch("folder")

    assert in_the_way in str(refused.value), "the refusal must name the file"
    assert read_text(parent, in_the_way) == (
        "ignored\n" if kind == "file" else "root\n"
    )
    assert read_text(parent, "root.txt") == "root\n", (
        "nothing may be written through the link"
    )


@pytest.mark.smoke
def test_syncing_a_link_moved_to_another_repository_checks_the_mount(new_lore_repo):
    """A link moved to another repository replaces the content of its mount: a
    local edit in it is refused, and an untracked and an ignored file are kept."""
    parent, _branched_from = link_on_feature_with_local_work(new_lore_repo, {})
    first = parent.branch_info().local_latest
    other = make_repo(new_lore_repo, {"other.txt": "other\n"})
    remove_link(parent, "vendor")
    add_a_link(parent, other, link_path="vendor")
    parent.sync(first)

    parent.write_files({"vendor/linked.txt": "edited locally\n"})
    with pytest.raises(LocalChanges) as refused:
        parent.sync()
    assert "vendor/linked.txt" in str(refused.value), "the refusal must name the file"

    with parent.open_file(parent.ignore_file(), "w+") as rules_file:
        rules_file.write("*.key\n")
    parent.write_files(
        {
            "vendor/linked.txt": "linked\n",
            "vendor/local.key": "secret\n",
            "vendor/untracked.txt": "never staged\n",
        }
    )
    output = parent.sync()

    assert "Kept 1 untracked and 1 ignored entries in link mount vendor" in output
    assert parent.path_exists("vendor/other.txt"), (
        "the other repository must be mounted"
    )
    assert not parent.path_exists("vendor/linked.txt"), "the old content must go"
    for path, content in (
        ("vendor/local.key", "secret\n"),
        ("vendor/untracked.txt", "never staged\n"),
    ):
        assert read_text(parent, path) == content, f"{path} must be kept"


@pytest.mark.smoke
def test_syncing_off_a_link_with_forward_changes_keeps_only_the_local_work(
    new_lore_repo,
):
    """`sync --forward-changes` to a revision without the link keeps the edited
    and the untracked file, and removes the files the link tracks that hold no
    local change."""
    parent, branched_from = link_on_feature_with_local_work(new_lore_repo)

    parent.sync(branched_from, forward_changes=True)

    assert_local_work_kept(parent)
    assert not parent.path_exists("vendor/sub"), "the unchanged content must go"


@pytest.mark.smoke
def test_syncing_off_a_link_holding_a_nested_link_checks_the_nested_mount(
    new_lore_repo,
):
    """A clean mount holding a nested link is left without a refusal, and a local
    edit inside the nested link is refused."""
    parent, _b, _c, _b_mount, nested_mount = build_nested_link_repos_at(
        new_lore_repo, "vendor", "nested"
    )

    parent.sync("@1")
    assert not parent.path_exists("vendor"), "leaving the links must remove the mount"
    parent.sync()

    parent.write_files({f"{nested_mount}/c-data/inner.txt": "edited locally\n"})
    with pytest.raises(LocalChanges):
        parent.sync("@1")
    assert (
        read_text(parent, f"{nested_mount}/c-data/inner.txt") == "edited locally\n"
    ), "the local edit must be kept"


@pytest.mark.smoke
def test_merging_the_removal_of_a_link_refuses_a_local_edit_in_the_mount(
    new_lore_repo,
):
    """A merge of a branch that removes the link is refused while a file the link
    tracks holds a local edit, naming it and keeping it."""
    parent, _branched_from = link_on_feature_with_local_work(new_lore_repo, {})
    parent.branch_create("unlinked")
    remove_link(parent, "vendor")
    parent.branch_switch("feature")
    parent.write_files({"vendor/linked.txt": "edited locally\n"})

    with pytest.raises(LocalChanges) as refused:
        parent.branch_merge("unlinked")

    assert "vendor/linked.txt" in str(refused.value), "the refusal must name the file"
    assert read_text(parent, "vendor/linked.txt") == "edited locally\n", (
        "the local edit must be kept"
    )


@pytest.mark.smoke
def test_syncing_a_dependency_set_off_a_link_refuses_a_local_edit_in_the_mount(
    new_lore_repo,
):
    """A sync restricted to a file the folder holds below the link it replaces
    removes the link, so a local edit to another file the link tracks refuses it."""
    parent, _source = folder_replaced_by_a_link(new_lore_repo)
    folder_revision = parent.branch_info("main").local_latest
    parent.write_commit_push("Add to the link", {"shared/c.txt": "c in the link\n"})
    parent.write_files({"shared/c.txt": "c edited locally\n"})

    with pytest.raises(LocalChanges) as refused:
        parent.sync(folder_revision, root_files=["shared/a.txt"])

    assert "shared/c.txt" in str(refused.value), "the refusal must name the file"
    assert read_text(parent, "shared/c.txt") == "c edited locally\n", (
        "the local edit must be kept"
    )


@pytest.mark.smoke
def test_link_push_through_a_link_naming_another_branch_moves_that_branch(
    new_lore_repo,
):
    """A commit through a link naming main, made on the parent's feature branch, is pushed onto
    the linked repository's main."""
    parent, source = make_parent_with_link(new_lore_repo)
    parent.branch_create("feature")
    source.write_commit_push("Advance", {"advanced.txt": "advanced\n"})
    update_link(parent, DEFAULT_LINK_MOUNT, pin="main@LATEST")
    assert not link_tracks(parent, DEFAULT_LINK_MOUNT), "the link must name main"
    assert_link_on_branch(parent, DEFAULT_LINK_MOUNT, source, "main")

    commit_through_mount(parent, {"linked.txt": "edited through the mount\n"})
    pin = link_pin_at(parent, DEFAULT_LINK_MOUNT)
    parent.push()

    assert remote_branches_by_name(source)["main"]["latest"] == pin, (
        "the push must move the linked main onto the revision the link pins"
    )
