# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT

import pytest
from error_types import NotFound
from link_helpers import (
    DEFAULT_LINK_MOUNT,
    DEFAULT_LINKED_FILE,
    DEFAULT_PARENT_FILE,
    add_a_link,
    changed_paths,
    changes_at_mount,
    changes_since,
    make_parent_with_link,
    make_repo,
    parent_linking_the_first_of_two_pins,
    parse_revision_diff,
    remove_link,
    update_link,
)
from test_utils import status_by_path, unstaged_actions, view_file, without_lines
from thin_client import (
    ACTION_ADD,
    ACTION_DELETE,
    NODE_TYPE_FILE,
    NODE_TYPE_LINK,
    revision_diff_with_partitions,
    revision_tree,
    wire_identity,
)

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)

STABLE_MOUNTED_FILES = {
    "mounted/stable.txt": "stable mounted content\n",
    "outside/v1.txt": "outside v1\n",
}


@pytest.mark.smoke
def test_link_add_diff_reports_link_only(new_lore_repo):
    """Adding a link is a parent-tree change, not a per-file addition of
    the link's mounted contents.

    This test documents the user-visible contract for `lore link add`. It
    pairs two independent assertions that reach two different code paths:

      - Positive proof (parent-tree path): `lore status` reports the link
        path as a staged addition. This signal comes from
        `state::diff_collect` (state-vs-staged), the change stream used by
        status.

      - Negative proof (filesystem-walker path): `lore file diff` against
        the pre-link revision emits no unified-diff hunk for any file
        inside the link. This is the surface where the regression appeared.

    The negative-proof half is a contract assertion; on its own it would
    also pass if `file diff` were broken in some unrelated way. The
    walker's liveness is pinned by the symmetric content tests
    (`test_link_diff_file_changed_in_linked_repo`), which prove
    `file diff` does emit hunks when the linked repository's content
    actually changes.
    """
    link_repo = make_repo(new_lore_repo, {"shared.txt": "main content\n"})
    pinned_revision = link_repo.branch_info().local_latest
    parent_repo = make_repo(new_lore_repo, {"README.txt": "baseline\n"})
    baseline_revision = parent_repo.branch_info().local_latest

    link_path = "libs/shared"
    linked_file = f"{link_path}/shared.txt"

    parent_repo.link_add(link_path, link_repo.get_id(), "/", pin=pinned_revision)

    # Positive proof: before committing, `lore status` must report the link
    # path itself as a staged addition, and must not list files inside the
    # link as separate staged adds.
    staged_paths = list(status_by_path(parent_repo))
    assert link_path in staged_paths, (
        f"`lore status` must report the link path {link_path!r} as staged "
        f"after `lore link add`. Staged paths: {staged_paths}"
    )
    assert linked_file not in staged_paths, (
        f"`lore status` must not list files inside the link as separate "
        f"staged adds. Staged paths: {staged_paths}"
    )

    parent_repo.commit("Add link libs/shared")
    parent_repo.push()

    output = parent_repo.file_diff(source=baseline_revision, no_pager=True)

    # Negative proof: the file under the link must not appear in any unified-
    # diff header. We assert on the diff headers specifically so the test
    # fails for the exact format produced by the bug
    # (`--- /dev/null\n+++ libs/shared/...`).
    assert f"+++ {linked_file}" not in output, (
        "lore file diff must not emit a '+++ <link>/<file>' header for a "
        f"file inside a newly-added link.\nOutput:\n{output}"
    )
    assert f"--- {linked_file}" not in output, (
        "lore file diff must not emit a '--- <link>/<file>' header for a "
        f"file inside a newly-added link.\nOutput:\n{output}"
    )
    # The parent's baseline file was not touched -> no diff for it either.
    assert "+++ README.txt" not in output and "--- README.txt" not in output, (
        f"Parent's baseline file must not appear in the diff.\nOutput:\n{output}"
    )


@pytest.mark.smoke
def test_link_update_diff_reports_link_only(new_lore_repo):
    """Updating a link's pin is a parent-tree change. When the new pin
    leaves the mounted subtree byte-identical, no file under the link path
    is touched in the parent.

    Setup: the link target has a subdirectory `mounted/` containing the
    file the parent's link exposes, plus an unrelated `outside/` file.
    Between pin P1 and pin P2 only `outside/` is modified; the subtree
    `mounted/` is byte-identical. The parent pins the link to `mounted/`,
    so the new pin is a metadata change (different signature) but the
    mounted tree is unchanged.

    This test pairs two independent assertions reaching different code paths:

      - Positive proof (parent-tree path): `lore status` reports the link
        path as a staged change after `lore link update`. This signal
        comes from `state::diff_collect` (state-vs-staged).

      - Negative proof (filesystem-walker path): `lore file diff` across
        the pin bump emits no unified-diff hunk for any file under the
        link path.

    The negative-proof half is a contract assertion. The walker's
    liveness is pinned by the symmetric content tests, which prove
    `file diff` does emit hunks when the linked repository's content
    actually changes between pins.
    """
    link_path = "libs/shared"
    linked_file = f"{link_path}/stable.txt"
    parent_repo, _, pre_update_revision, pin_v2 = parent_linking_the_first_of_two_pins(
        new_lore_repo,
        link_path,
        STABLE_MOUNTED_FILES,
        {"outside/v2.txt": "outside v2\n"},
        source_path="/mounted",
    )

    parent_repo.link_update(link_path, pin=pin_v2)

    # Positive proof: before committing, `lore status` must report the link
    # path as a staged change (the link node's pin moved), and must not list
    # files under the link path as separate staged entries.
    staged_paths = list(status_by_path(parent_repo))
    assert link_path in staged_paths, (
        f"`lore status` must report the link path {link_path!r} as staged "
        f"after a `lore link update` pin move. Staged paths: {staged_paths}"
    )
    assert linked_file not in staged_paths, (
        f"`lore status` must not list files inside the link as separate "
        f"staged entries after a pin move. Staged paths: {staged_paths}"
    )

    parent_repo.commit("Bump link pin to v2 (no mounted/ change)")
    parent_repo.push()

    output = parent_repo.file_diff(source=pre_update_revision, no_pager=True)

    # No file content changed under the link path, so the diff must not
    # emit any unified-diff hunks for files under the link.
    assert f"+++ {linked_file}" not in output, (
        "lore file diff must not emit file edits when the link pin moved "
        f"but no mounted file changed.\nOutput:\n{output}"
    )
    assert f"--- {linked_file}" not in output, (
        "lore file diff must not emit file edits when the link pin moved "
        f"but no mounted file changed.\nOutput:\n{output}"
    )
    assert "stable mounted content" not in output, (
        "lore file diff must not surface stable mounted content as a "
        f"change when only the link pin signature moved.\nOutput:\n{output}"
    )
    # The unrelated outside/ file lives outside the link's source_path and
    # must never appear in the parent's diff.
    assert "outside" not in output, (
        "Files outside the link's mounted source_path must not appear in "
        f"the parent's file diff.\nOutput:\n{output}"
    )


@pytest.mark.smoke
def test_link_remove_diff_reports_link_only(new_lore_repo):
    """Removing a link is a parent-tree change, not per-file deletions of
    the files that were visible through it.

    This test pairs two independent assertions reaching different code paths:

      - Positive proof (parent-tree path): `lore status` reports the link
        path as a staged removal after `lore link remove`. This signal
        comes from `state::diff_collect` (state-vs-staged).

      - Negative proof (filesystem-walker path): `lore file diff` against
        the pre-remove revision emits no unified-diff hunk for any file
        that was previously visible through the link.

    The negative-proof half is a contract assertion. The walker's
    liveness is pinned by the symmetric content tests, which prove
    `file diff` does emit hunks when the linked repository's content
    actually changes.
    """
    link_repo = make_repo(new_lore_repo, {"shared.txt": "main content\n"})
    pinned_revision = link_repo.branch_info().local_latest
    parent_repo = make_repo(new_lore_repo, {"README.txt": "baseline\n"})

    link_path = "libs/shared"
    linked_file = f"{link_path}/shared.txt"

    add_a_link(parent_repo, link_repo, link_path=link_path, pin=pinned_revision)
    pre_remove_revision = parent_repo.branch_info().local_latest

    parent_repo.link_remove(link_path)

    # Positive proof: before committing, `lore status` must report the link
    # path as a staged removal, and must not list files that were visible
    # through the link as separate staged deletions.
    staged_paths = list(status_by_path(parent_repo))
    assert link_path in staged_paths, (
        f"`lore status` must report the link path {link_path!r} as staged "
        f"after `lore link remove`. Staged paths: {staged_paths}"
    )
    assert linked_file not in staged_paths, (
        f"`lore status` must not list files inside the link as separate "
        f"staged deletions. Staged paths: {staged_paths}"
    )

    parent_repo.commit("Remove link")
    parent_repo.push()

    output = parent_repo.file_diff(source=pre_remove_revision, no_pager=True)

    # The diff must not show files inside the (now-removed) link as
    # individual file deletions in the parent.
    assert f"--- {linked_file}" not in output, (
        "lore file diff must not emit a '--- <link>/<file>' header for a "
        f"file inside a removed link.\nOutput:\n{output}"
    )
    assert "-main content" not in output, (
        "lore file diff must not surface deleted-link content as a parent "
        f"file deletion.\nOutput:\n{output}"
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "v1, v2, expected",
    [
        (
            {"existing.txt": "already here\n"},
            {"new.txt": "brand new content\n"},
            ["--- /dev/null\n+++ libs/shared/new.txt", "+brand new content"],
        ),
        (
            {"shared.txt": "before\n"},
            {"shared.txt": "after\n"},
            [
                "--- libs/shared/shared.txt",
                "+++ libs/shared/shared.txt",
                "-before",
                "+after",
            ],
        ),
        (
            {"keep.txt": "keep me\n", "doomed.txt": "delete me\n"},
            {"doomed.txt": None},
            ["--- libs/shared/doomed.txt", "+++ /dev/null", "-delete me"],
        ),
    ],
    ids=["added", "modified", "removed"],
)
def test_link_diff_file_changed_in_linked_repo(new_lore_repo, v1, v2, expected):
    """When a link is updated and the new pin adds, modifies or removes a file
    inside the linked repository, `lore file diff` against the pin-bump must
    show that change, with its content, under the link path.
    """
    link_path = "libs/shared"
    parent_repo, _link_repo, pre_update_revision, pin_v2 = (
        parent_linking_the_first_of_two_pins(
            new_lore_repo,
            link_path,
            v1,
            {path: content for path, content in v2.items() if content is not None},
            deleted=tuple(path for path, content in v2.items() if content is None),
        )
    )
    update_link(parent_repo, link_path, "Bump link to v2", pin=pin_v2)

    output = parent_repo.file_diff(source=pre_update_revision, no_pager=True)

    for fragment in expected:
        assert fragment in output, (
            f"lore file diff must report {fragment!r} under the link path."
            f"\nOutput:\n{output}"
        )


@pytest.mark.smoke
def test_link_diff_scoped_to_mount_matches_unscoped_over_a_nested_link(
    new_lore_repo,
):
    """A link added inside a linked repository is reported the same way by a
    diff scoped to the outer mount as by a diff over the whole parent, and a
    status scoped to the outer mount reports nothing while it is untouched and
    an edit inside the nested link under its full mount path.
    """
    outer_mount = "libs/b"
    outer_file = f"{outer_mount}/b-root.txt"
    nested_file = f"{outer_mount}/nested/c-data/inner.txt"

    parent_repo, _ = make_parent_with_link(
        new_lore_repo, outer_mount, {"b-root.txt": "b\n"}
    )
    pre_nested_revision = parent_repo.branch_info().local_latest
    repo_c = make_repo(new_lore_repo, {"c-data/inner.txt": "c v1\n"})
    add_a_link(parent_repo, repo_c, link_path=f"{outer_mount}/nested")
    assert unstaged_actions(parent_repo, outer_mount) == []

    parent_repo.write_files({outer_file: "b edited\n"})

    unscoped = changed_paths(
        parent_repo.file_diff(source=pre_nested_revision, no_pager=True)
    )
    scoped = changed_paths(
        parent_repo.file_diff(
            paths=outer_mount, source=pre_nested_revision, no_pager=True
        )
    )
    assert scoped == [outer_file]
    assert scoped == [path for path in unscoped if path.startswith(f"{outer_mount}/")]

    parent_repo.write_files({nested_file: "locally modified\n"})

    assert unstaged_actions(parent_repo, outer_mount) == [
        (outer_file, "keep"),
        (nested_file, "keep"),
    ]


@pytest.mark.smoke
def test_link_pin_update_revision_diff_reports_link_and_content(new_lore_repo):
    """A pin update must surface both the link itself and the linked
    repository's file changes.

    The contract for the "pin updated" case:

      - the link path is reported as a modification (the pin moved),
      - the linked repository's changed files are reported under the mount
        path,
      - an unrelated parent-side change in the same revision is still
        reported.
    """
    link_path = "libs/shared"
    parent_repo, _, pre_update_revision, pin_v2 = parent_linking_the_first_of_two_pins(
        new_lore_repo,
        link_path,
        {"a.txt": "v1\n", "sub/b.txt": "b1\n"},
        {"a.txt": "v2\n", "sub/c.txt": "c1\n"},
    )

    # The pin update has to come first: `lore link update` refuses to run once
    # a scan has marked the mount point dirty.
    parent_repo.link_update(link_path, pin=pin_v2)
    parent_repo.write_files({"README.txt": "baseline touched on this revision\n"})
    parent_repo.stage("README.txt")
    parent_repo.commit("Bump link to v2 and touch README")
    parent_repo.push()

    output = parent_repo.revision_diff(pre_update_revision, no_pager=True)
    entries = parse_revision_diff(output)
    paths = {path: action for action, path in entries}

    assert paths.get(link_path) == "M", (
        f"`lore revision diff` must report the link path {link_path!r} as a "
        "modification when its pin moved, so a consumer can tell the pin "
        f"changed and which paths belong to the link.\nOutput:\n{output}"
    )
    assert paths.get(f"{link_path}/a.txt") == "M", (
        "`lore revision diff` must report the modified file inside the "
        f"linked repository under the mount path.\nOutput:\n{output}"
    )
    assert paths.get(f"{link_path}/sub/c.txt") == "A", (
        "`lore revision diff` must report the file added inside the linked "
        f"repository under the mount path.\nOutput:\n{output}"
    )
    assert paths.get("README.txt") == "M", (
        "`lore revision diff` must still report the parent's own change in a "
        f"revision that also moved a link pin.\nOutput:\n{output}"
    )
    assert f"{link_path}/sub/b.txt" not in paths, (
        "`lore revision diff` must not report unchanged files inside the "
        f"linked repository.\nOutput:\n{output}"
    )


def test_link_pin_update_revision_diff_no_view_reports_content_below_an_excluded_mount(
    new_lore_repo, scratch_dir
):
    """In a clone whose view excludes a link's mount, `lore revision diff` lists
    the link's own entry when its pin moved, but not the linked repository's
    changed files below it. With `--no-view` it lists them too, read from the
    remote, as the parent that moved the pin lists them. Offline, the clone does
    not hold the linked repository's state, and the diff fails as not found."""
    link_path = "libs/shared"
    parent_repo, _, pre_update_revision, pin_v2 = parent_linking_the_first_of_two_pins(
        new_lore_repo,
        link_path,
        {"a.txt": "v1\n", "sub/b.txt": "b1\n"},
        {"a.txt": "v2\n", "sub/c.txt": "c1\n"},
    )
    parent_repo.link_update(link_path, pin=pin_v2)
    parent_repo.write_files({"README.txt": "baseline touched on this revision\n"})
    parent_repo.stage("README.txt")
    parent_repo.commit("Bump link to v2 and touch README")
    parent_repo.push()
    expected = parse_revision_diff(
        parent_repo.revision_diff(pre_update_revision, no_pager=True)
    )
    assert ("A", f"{link_path}/sub/c.txt") in expected, expected

    clone = parent_repo.clone(view=view_file(scratch_dir, "view", ["/libs/"]))
    through_view = parse_revision_diff(
        clone.revision_diff(pre_update_revision, no_pager=True)
    )
    assert through_view == [
        entry for entry in expected if not entry[1].startswith(f"{link_path}/")
    ], through_view
    with pytest.raises(NotFound):
        clone.revision_diff(pre_update_revision, no_view=True, offline=True)
    without_view = parse_revision_diff(
        clone.revision_diff(pre_update_revision, no_view=True, no_pager=True)
    )
    assert without_view == expected, without_view


@pytest.mark.smoke
def test_link_pin_update_revision_diff_reports_link_when_content_identical(
    new_lore_repo,
):
    """A pin bump that leaves the mounted subtree byte-identical must still
    be visible in `lore revision diff`.

    Setup mirrors `test_link_update_diff_reports_link_only`: the parent mounts
    only `mounted/`, and between the two pins nothing inside it changes, so the
    content walk finds nothing. Without an entry for the link node the diff
    comes back empty, reading as "this revision changed nothing".
    """
    link_path = "libs/shared"
    parent_repo, _, pre_update_revision, pin_v2 = parent_linking_the_first_of_two_pins(
        new_lore_repo,
        link_path,
        STABLE_MOUNTED_FILES,
        {"outside/v2.txt": "outside v2\n"},
        source_path="/mounted",
    )
    update_link(parent_repo, link_path, pin=pin_v2)

    output = parent_repo.revision_diff(pre_update_revision, no_pager=True)
    entries = parse_revision_diff(output)
    paths = {path: action for action, path in entries}

    assert paths.get(link_path) == "M", (
        "`lore revision diff` must report the link path as a modification "
        "when the pin moved, even though no mounted file changed. Otherwise "
        f"the revision looks empty.\nOutput:\n{output}"
    )
    under_link = [path for path in paths if path.startswith(f"{link_path}/")]
    assert not under_link, (
        "`lore revision diff` must not report any file under the link path "
        f"when the mounted subtree is unchanged. Got: {under_link}"
        f"\nOutput:\n{output}"
    )


@pytest.mark.smoke
def test_link_add_remove_revision_diff_reports_link_only(new_lore_repo):
    """Adding or removing a link is reported as a single entry for the link
    path; the mounted contents are never expanded into per-file changes.

    Guards the asymmetry with the pin-update tests above: only an *updated*
    link expands into the linked repository's changes.
    """
    link_repo = make_repo(new_lore_repo, {"shared.txt": "main content\n"})
    pinned_revision = link_repo.branch_info().local_latest
    parent_repo = make_repo(new_lore_repo, {"README.txt": "baseline\n"})
    baseline_revision = parent_repo.branch_info().local_latest

    link_path = "libs/shared"
    linked_file = f"{link_path}/shared.txt"

    add_a_link(parent_repo, link_repo, link_path=link_path, pin=pinned_revision)
    post_add_revision = parent_repo.branch_info().local_latest

    add_output = parent_repo.revision_diff(baseline_revision, no_pager=True)
    add_paths = {path: action for action, path in parse_revision_diff(add_output)}

    assert add_paths.get(link_path) == "A", (
        f"Adding a link must report {link_path!r} as an addition."
        f"\nOutput:\n{add_output}"
    )
    assert linked_file not in add_paths, (
        "Adding a link must not expand the mounted contents into per-file "
        f"additions.\nOutput:\n{add_output}"
    )

    remove_link(parent_repo, link_path)

    remove_output = parent_repo.revision_diff(post_add_revision, no_pager=True)
    remove_paths = {path: action for action, path in parse_revision_diff(remove_output)}

    assert remove_paths.get(link_path) == "D", (
        f"Removing a link must report {link_path!r} as a deletion."
        f"\nOutput:\n{remove_output}"
    )
    assert linked_file not in remove_paths, (
        "Removing a link must not expand the previously mounted contents "
        f"into per-file deletions.\nOutput:\n{remove_output}"
    )


# ---------------------------------------------------------------------------
# Link tracking on the thin-client wire.
# ---------------------------------------------------------------------------


@pytest.mark.smoke
def test_thin_client_tree_discriminates_tracking_from_pinned(
    new_lore_repo, lore_grpc_target
):
    """One tree holding both link kinds and a plain file: only the link left on
    its parent's branch reports tracking. Asserting all three off a single
    response is what proves the field is populated rather than left at its
    default."""
    tracking_source = make_repo(new_lore_repo, {"inner.txt": "initial content\n"})
    pinned_source = make_repo(new_lore_repo, {"inner.txt": "initial content\n"})
    repo = make_repo(new_lore_repo, {"own.txt": "initial content\n"})

    repo.link_add("tracked", tracking_source.get_id(), "/")
    repo.link_add("pinned", pinned_source.get_id(), "/", disable_branching=True)
    repo.commit()
    repo.push()

    repository_id, signature = wire_identity(repo)
    nodes = {
        node.path: node
        for node in revision_tree(lore_grpc_target, repository_id, signature).nodes
    }
    for path in ("tracked", "pinned", "own.txt"):
        assert path in nodes, f"{path} missing from tree: {sorted(nodes)}"

    assert nodes["tracked"].node_type == NODE_TYPE_LINK, (
        f"Mount path must be reported as a link, got {nodes['tracked']}"
    )
    assert nodes["tracked"].tracking, (
        f"A link following its parent's branch must report tracking, "
        f"got {nodes['tracked']}"
    )

    assert nodes["pinned"].node_type == NODE_TYPE_LINK, (
        f"Mount path must be reported as a link, got {nodes['pinned']}"
    )
    assert nodes["pinned"].tracking is False, (
        f"A link pinned to its own branch must report tracking False, "
        f"got {nodes['pinned']}"
    )

    assert nodes["own.txt"].node_type == NODE_TYPE_FILE, (
        f"Parent's own file must be reported as a file, got {nodes['own.txt']}"
    )
    assert nodes["own.txt"].tracking is False, (
        f"Tracking is a link property, so a file must report False, "
        f"got {nodes['own.txt']}"
    )


@pytest.mark.smoke
def test_thin_client_tree_at_a_mount_lists_what_the_root_lists_below_it(
    new_lore_repo, lore_grpc_target
):
    """A tree scoped to a mount, of a whole linked repository or of a folder
    in it, lists the linked entries the tree from the root lists below that
    mount, in the linked repository's partition."""
    files = {"inner.txt": "inner\n", "dir/deep.txt": "deep\n"}
    whole = make_repo(new_lore_repo, files)
    folder = make_repo(new_lore_repo, files)
    repo = make_repo(new_lore_repo, {"own.txt": "own\n"})
    repo.link_add("vendor/lib", whole.get_id(), "/")
    repo.link_add("vendor/sub", folder.get_id(), "dir")
    repo.commit()
    repo.push()

    repository_id, signature = wire_identity(repo)
    root = revision_tree(lore_grpc_target, repository_id, signature).nodes
    for mount, source, paths in [
        (
            "vendor/lib",
            whole,
            ["vendor/lib/dir", "vendor/lib/dir/deep.txt", "vendor/lib/inner.txt"],
        ),
        ("vendor/sub", folder, ["vendor/sub/deep.txt"]),
    ]:
        scoped = revision_tree(
            lore_grpc_target, repository_id, signature, path_prefix=mount
        ).nodes
        assert sorted(node.path for node in scoped) == paths
        assert {node.partition for node in scoped} == {source.get_id()}
        assert [(node.path, node.node_type, node.partition) for node in scoped] == [
            (node.path, node.node_type, node.partition)
            for node in root
            if node.path.startswith(f"{mount}/")
        ]


@pytest.mark.smoke
@pytest.mark.parametrize(
    "how, action",
    [("added", ACTION_ADD), ("removed", ACTION_DELETE), ("moved", None)],
    ids=["added", "removed", "moved"],
)
def test_thin_client_diff_reports_a_tracking_link_under_linked_repository(
    new_lore_repo, lore_grpc_target, how, action
):
    """Adding or removing a tracking link, or committing content through it to move its pin,
    is reported as a tracking link entry on the thin-client revision diff. The content it names
    is a revision of the linked repository, so the entry must be partitioned there for a
    consumer to find that revision. A delete resolves against the "from" side, the only action
    that does. The parent's own file change is neither tracking nor in the linked repository's
    partition."""
    link_repo = make_repo(new_lore_repo, {"inner.txt": "initial content\n"})
    repo = make_repo(new_lore_repo, {"own.txt": "initial content\n"})

    link_path = "linked"
    if how != "added":
        add_a_link(repo, link_repo, link_path=link_path)

    _, before = wire_identity(repo)

    if how == "added":
        repo.link_add(link_path, link_repo.get_id(), "/")
    elif how == "removed":
        repo.link_remove(link_path)
    else:
        repo.write_files(
            {
                f"{link_path}/inner.txt": "linked content, revised\n",
                "own.txt": "parent content, revised\n",
            }
        )
        repo.stage(scan=True)
    repo.commit()
    repo.push()

    changes = changes_since(lore_grpc_target, repo, before)

    mount_changes = changes_at_mount(changes, link_path)
    assert mount_changes, f"Mount path must be reported as a link entry, got {changes}"
    if action is not None:
        assert all(change.action == action for change in mount_changes), (
            f"A {how} link must be reported with action {action}, got {mount_changes}"
        )
    assert all(change.tracking for change in mount_changes), (
        f"A link following its parent's branch must report tracking, "
        f"got {mount_changes}"
    )
    assert all(change.partition == link_repo.get_id() for change in mount_changes), (
        f"A link entry's content is a revision of the linked repository "
        f"{link_repo.get_id()}, so it must be partitioned there, got {mount_changes}"
    )

    if how == "moved":
        own_changes = [change for change in changes if change.path == "own.txt"]
        assert own_changes, f"Parent's own file change missing from diff: {changes}"
        assert all(change.tracking is False for change in own_changes), (
            f"Tracking is a link property, so a file change must report False, "
            f"got {own_changes}"
        )
        assert all(change.partition == repo.get_id() for change in own_changes), (
            f"The parent's own file lives in {repo.get_id()}, so its change must be "
            f"partitioned there, got {own_changes}"
        )


@pytest.mark.smoke
def test_thin_client_diff_partitions_each_link_under_its_own_repository(
    new_lore_repo, lore_grpc_target
):
    """Two links added in one commit take separate partition indices, and each
    mount entry resolves to the repository it mounts."""
    first_repo = make_repo(new_lore_repo, {"first.txt": "initial content\n"})
    second_repo = make_repo(new_lore_repo, {"second.txt": "initial content\n"})
    repo = make_repo(new_lore_repo, {"own.txt": "initial content\n"})

    _, before = wire_identity(repo)

    repo.link_add("first", first_repo.get_id(), "/")
    repo.link_add("second", second_repo.get_id(), "/")
    repo.commit()
    repo.push()

    changes = changes_since(lore_grpc_target, repo, before)

    for link_path, link_repo in (("first", first_repo), ("second", second_repo)):
        mount_changes = changes_at_mount(changes, link_path)
        assert mount_changes, (
            f"Mount path {link_path} must be reported as a link entry, got {changes}"
        )
        assert all(
            change.partition == link_repo.get_id() for change in mount_changes
        ), (
            f"Mount path {link_path} mounts {link_repo.get_id()}, so its entries "
            f"must be partitioned there, got {mount_changes}"
        )


@pytest.mark.smoke
def test_thin_client_three_way_diff_partitions_pin_moved_over_unchanged_content(
    new_lore_repo, lore_grpc_target
):
    """A branch that moves a link's pin to a revision with the same mounted
    content diverges from main in a 3-way diff. The content walk finds nothing
    under the link, and the stream must still announce the linked repository,
    as it does to a caller who may not read it."""
    link_path = "libs/shared"
    repo, link_repo, _, pin_v2 = parent_linking_the_first_of_two_pins(
        new_lore_repo,
        link_path,
        STABLE_MOUNTED_FILES,
        {"outside/v2.txt": "v2\n"},
        source_path="/mounted",
    )

    repo.branch_create("feature")
    update_link(repo, link_path, pin=pin_v2)
    repository_id, source = wire_identity(repo)

    repo.branch_switch("main")
    repo.write_commit_push("Diverge main", {"README.txt": "main moved on\n"})
    _, target = wire_identity(repo)

    _, partitions = revision_diff_with_partitions(
        lore_grpc_target, repository_id, source, target
    )
    assert partitions == [link_repo.get_id()], (
        f"The moved pin names revisions of {link_repo.get_id()}, so the stream "
        f"must announce it, got {partitions}"
    )


@pytest.mark.smoke
def test_branch_diff_file_diff_patches_a_linked_file_the_source_branch_repins(
    new_lore_repo,
):
    """A branch that repins a link to a revision editing a linked file gets that file's patch from
    `lore branch diff --file-diff`, read from the linked repository: the patch `lore file diff
    --diff3` prints from the target branch's latest to the source branch's."""
    parent, link_repo = make_parent_with_link(
        new_lore_repo, link_files={"linked.txt": "before\n"}
    )
    link_repo.write_commit_push("Edit the linked file", {"linked.txt": "after\n"})
    pin = link_repo.branch_info().local_latest

    parent.branch_create("feature-branch")
    update_link(parent, DEFAULT_LINK_MOUNT, pin=pin)
    feature = parent.revision_info().signature
    parent.branch_switch("main")
    parent.write_commit_push("Main changes", {DEFAULT_PARENT_FILE: "main\n"})
    main = parent.revision_info().signature

    listed = parent.branch_diff("main", source="feature-branch")
    patched = parent.branch_diff("main", source="feature-branch", file_diff=True)
    patches = parent.file_diff(
        DEFAULT_LINKED_FILE, source=main, target=feature, diff3=True
    )

    assert "-before" in patches and "+after" in patches, patches
    assert without_lines(patched, listed) == patches.splitlines(), patched
