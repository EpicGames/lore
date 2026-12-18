# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import os
import re
import subprocess
import time
from pathlib import Path

import pytest
from error_types import ImproperArgumentsError, NotALinkError, NothingStagedError
from link_helpers import (
    DEFAULT_LINK_MOUNT,
    DEFAULT_LINKED_FILE,
    DEFAULT_PARENT_FILE,
    add_a_link,
    assert_pin_committed,
    build_nested_link_repos_at,
    diverge,
    link_pin_at,
    make_parent_with_link,
    make_parent_with_links,
    make_repo,
    mount_listing,
    parent_linking_the_first_of_two_pins,
    parse_revision_diff,
    push_revision,
    remount,
    revision_delta,
    scoped_link_commit,
    update_link,
)
from lore_parsers import parse_commit_stats_json, parse_jsonl, parse_status_json
from service_util import LORE_SERVICE_ENVIRONMENT, SERVICE_UNAVAILABLE
from test_utils import metadata_value, status_by_path, working_tree_files

from lore import Lore

pytestmark = pytest.mark.own_vfs(
    "links a repository, which a virtual clone does not hold"
)


@pytest.mark.smoke
def test_link_unchanged_commit(new_lore_repo):
    """Test that links are not committed when their content hasn't changed."""
    source_text_file = "source-file.txt"
    repo = make_repo(
        new_lore_repo,
        {
            source_text_file: "initial source content\n",
            "source/subdir/file.txt": "initial source subdir content\n",
        },
    )
    link_repo = make_repo(
        new_lore_repo,
        {
            "link-file1.txt": "initial link content 1\n",
            "linkdir/link-file2.txt": "initial link content 2\n",
        },
    )

    link_relative_path = "linked"
    repo.link_add(link_relative_path, link_repo.get_id(), "/")

    expected_link_file1 = "linked/link-file1.txt"
    expected_link_subdir_file = "linked/linkdir/link-file2.txt"

    # Verify initial link files are present
    assert repo.compare_file(repo, expected_link_file1)
    assert repo.compare_file(repo, expected_link_subdir_file)

    # Commit the initial link setup
    repo.commit()
    repo.push()

    repo.write_files(
        {
            source_text_file: "modified source content\n",
            "new-source-file.txt": "new source file content\n",
        }
    )

    # Stage and commit changes to source repository only
    output = repo.stage(scan=True)
    assert "2 files" in output, "Expected 2 files to be staged"

    # Commit the source repository changes
    output = repo.commit("Modify source files only", debug=True)
    assert "Before committing link node" not in output, "Expected no link changes"

    repo.write_files({expected_link_file1: "modified link content\n"})

    repo.stage(scan=True)
    commit_output = repo.commit("Modify link content", debug=True)

    assert "Before committing link node" in commit_output, (
        "Link should have changed when content was modified"
    )

    repo.write_files({"final-source.txt": "final source content\n"})

    repo.stage(scan=True)
    commit_output = repo.commit("Final source changes", debug=True)

    assert "Before committing link node" not in commit_output, (
        "Expected link unchanged message after link content was modified"
    )


@pytest.mark.smoke
def test_link_commit_records_no_time_a_later_write_could_share(new_lore_repo):
    """A file committed through a link while its time is in the commit's clock tick, saved again
    after the commit at the same size and time, is reported by the next status: the commit
    recorded no time a later write could share. One committed with an older time has it
    recorded: saved again the same way, the status answers for it by that time."""
    link_path = "linked"
    urc, _ = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "initial link content\n",
            "older.txt": "initial older content\n",
        },
        {"main-file.txt": "initial main content\n"},
    )

    linked_file = os.path.join(link_path, "link-file.txt")
    host_file = os.path.join(urc.path, linked_file)
    older_file = os.path.join(link_path, "older.txt")
    older_host = os.path.join(urc.path, older_file)
    tick = time.time() + 3600
    older = time.time() - 3600
    with urc.open_file(linked_file, "w") as f:
        f.write("saved: one\n")
    os.utime(host_file, (tick, tick))
    with urc.open_file(older_file, "w") as f:
        f.write("older: one\n")
    os.utime(older_host, (older, older))
    urc.stage(scan=True)
    urc.commit("Link update", non_interactive=True)

    with urc.open_file(linked_file, "w") as f:
        f.write("saved: two\n")
    os.utime(host_file, (tick, tick))
    with urc.open_file(older_file, "w") as f:
        f.write("older: two\n")
    os.utime(older_host, (older, older))

    reported = [
        entry["path"]
        for entry in parse_status_json(urc.status(json=True, unstaged=True, scan=True))
    ]
    assert not any(path.endswith("older.txt") for path in reported), (
        f"the commit recorded no time for the file older than its clock: {reported}"
    )
    assert any(path.endswith("link-file.txt") for path in reported), (
        f"the save after the commit is not reported: {reported}"
    )


@pytest.mark.smoke
def test_link_commit_per_link_message(new_lore_repo):
    """Test that per-link commit messages, keyed by an unnormalized link path, are applied to
    linked repositories."""
    link_path = "linked"
    urc, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"link-file.txt": "initial link content\n"},
        {"main-file.txt": "initial main content\n"},
    )

    urc.write_files(
        {
            "main-file.txt": "updated main content\n",
            f"{link_path}/link-file.txt": "updated link content\n",
        }
    )
    urc.stage(scan=True)

    # Commit with per-link message
    urc.commit(
        "Main repo update",
        link_messages={"./linked/": "Link-specific update message"},
        non_interactive=True,
    )
    urc.push()

    # Verify main repo message
    main_info = urc.revision_info(check=True, no_pager=True)
    assert main_info.message == "Main repo update", (
        f"Expected main message 'Main repo update', got '{main_info.message}'"
    )

    # Verify link repo message by checking revision info on the link repo directly
    link_repo.sync()
    link_info = link_repo.revision_info(check=True, no_pager=True)
    assert link_info.message == "Link-specific update message", (
        f"Expected link message 'Link-specific update message', got '{link_info.message}'"
    )


@pytest.mark.smoke
def test_link_commit_invalid_link_message_errors(new_lore_repo):
    """Test that --link-message with an invalid path produces an error."""
    urc = make_repo(
        new_lore_repo,
        {
            "main-file.txt": "content\n",
        },
    )

    urc.write_files({"main-file.txt": "updated content\n"})
    urc.stage(scan=True)

    # Record revision before the failed commit attempt
    info_before = urc.revision_info(check=True, no_pager=True)

    # Try to commit with an invalid link-message path — should fail
    with pytest.raises(ImproperArgumentsError):
        urc.commit(
            "Main message",
            link_messages={"nonexistent/path": "Some message"},
            non_interactive=True,
        )

    # Verify no new revision was created
    info_after = urc.revision_info(check=True, no_pager=True)
    assert info_before.revision == info_after.revision, (
        "Commit should not have proceeded with an invalid --link-message path"
    )


@pytest.mark.smoke
@pytest.mark.parametrize(
    "link_messages",
    [
        {"link-a": "Update A specifically", "link-b": "Update B specifically"},
        {"link-a": "Specific A message"},
        {},
    ],
    ids=["every-link", "partial", "none"],
)
def test_link_commit_multiple_link_messages(new_lore_repo, link_messages):
    """Test that --link-message flags apply to their links, and that links without one
    get the main message as fallback."""
    urc, (link_repo_a, link_repo_b) = make_parent_with_links(
        new_lore_repo,
        {
            "link-a": {"file-a.txt": "link A content\n"},
            "link-b": {"file-b.txt": "link B content\n"},
        },
        {"main.txt": "main content\n"},
    )

    urc.write_files(
        {
            "main.txt": "updated main\n",
            "link-a/file-a.txt": "updated A\n",
            "link-b/file-b.txt": "updated B\n",
        }
    )
    urc.stage(scan=True)

    urc.commit("Main update", link_messages=link_messages, non_interactive=True)
    urc.push()

    # Verify main repo message
    main_info = urc.revision_info(check=True, no_pager=True)
    assert main_info.message == "Main update"

    for link_path, link_repo in [("link-a", link_repo_a), ("link-b", link_repo_b)]:
        expected = link_messages.get(link_path, "Main update")
        link_repo.sync()
        info = link_repo.revision_info(check=True, no_pager=True)
        assert info.message == expected, (
            f"{link_path}: expected '{expected}', got '{info.message}'"
        )


@pytest.mark.smoke
def test_link_commit_on_a_pin_that_is_a_merge_has_the_pin_as_its_only_parent(
    new_lore_repo,
):
    """A change committed through a link pinned at a merge revision is a revision on top of the
    pin. The pin's own second parent is not carried onto it, so it is not a merge."""
    link_path = "linked/repo"
    urc, link_repo = make_parent_with_link(
        new_lore_repo, link_path, {"a.txt": "a\n", "b.txt": "b\n"}, {"p.txt": "p\n"}
    )

    diverge(link_repo, {"b.txt": "side\n"}, {"a.txt": "main\n"}, branch="side")
    link_repo.branch_merge("side", message="Merge side")
    link_repo.push()
    pin = link_repo.revision_info().signature

    urc.link_update(link_path)
    urc.commit("Repin the link", non_interactive=True)
    urc.push()

    urc.write_files({f"{link_path}/a.txt": "edited through the mount\n"})
    urc.stage(f"{link_path}/a.txt")
    urc.commit("Edit through the link", non_interactive=True)
    urc.push()

    link_repo.sync()
    committed = link_repo.revision_info()
    assert committed.message == "Edit through the link"
    assert committed.merge == ""
    assert committed.parent == pin


@pytest.mark.smoke
def test_link_update_onto_a_fast_forward_merge_commits_nothing_in_the_link(
    new_lore_repo,
):
    """A commit of a link that `link update` moved onto a merge a `push --fast-forward-merge`
    made records the new pin and commits no revision in the linked repository, so the push
    goes through and the linked branch stays at the merge."""
    link_path = "linked/repo"
    urc, link_repo = make_parent_with_link(
        new_lore_repo, link_path, {"a.txt": "a\n", "b.txt": "b\n"}, {"p.txt": "p\n"}
    )

    other = link_repo.clone()
    other.write_commit_push("Other change", {"b.txt": "other\n"})
    link_repo.write_files({"a.txt": "mine\n"})
    link_repo.stage("a.txt")
    link_repo.commit("My change", non_interactive=True)
    link_repo.push(fast_forward_merge=True)
    link_repo.sync()
    pin = link_repo.revision_info()
    assert pin.merge != "", "the fast-forward merge is a merge revision"

    urc.link_update(link_path)
    urc.commit("Repin the link", non_interactive=True)
    urc.push()

    assert link_pin_at(urc, link_path) == pin.signature
    link_repo.sync()
    assert link_repo.revision_info().signature == pin.signature


@pytest.mark.smoke
def test_link_list_staged(new_lore_repo):
    """Test that urc link list --staged shows linked repos with staged changes."""
    link_path = "linked"
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link content\n",
        },
        {
            "main.txt": "main content\n",
        },
    )

    urc.write_files(
        {"main.txt": "updated main\n", f"{link_path}/link-file.txt": "updated link\n"}
    )
    urc.stage(scan=True)

    # link list --staged should show the linked repo with file count
    output = urc.link_list(staged=True)
    assert link_path in output, (
        f"Expected link path '{link_path}' in output, got: {output}"
    )
    assert "file" in output and "changed" in output, (
        f"Expected file count in output, got: {output}"
    )


@pytest.mark.smoke
def test_link_list_staged_no_changes(new_lore_repo):
    """Test that urc link list --staged shows nothing when no links have staged changes, and
    that the commit then works normally even with --non-interactive."""
    urc, _link_repo = make_parent_with_link(
        new_lore_repo,
        "linked",
        {
            "link-file.txt": "link content\n",
        },
        {
            "main.txt": "main content\n",
        },
    )

    urc.write_files({"main.txt": "updated main only\n"})
    urc.stage(scan=True)

    # link list --staged should show no links
    output = urc.link_list(staged=True)
    assert "No linked repositories with staged changes" in output, (
        f"Expected no-links message, got: {output}"
    )

    urc.commit("Main only change", non_interactive=True)
    urc.push()

    main_info = urc.revision_info(check=True, no_pager=True)
    assert main_info.message == "Main only change"


@pytest.mark.smoke
def test_link_list_staged_relays_when_the_service_is_in_use(
    new_lore_repo, stops_background_services, global_dir_name
):
    """Listing staged links goes to the service when one is in use, as other
    commands do, rather than opening the repository in the client, where it
    waits on the lock of a service holding the repository. Shown with no
    service reachable: the listing reports that, and so does a commit that
    lists the links to ask for their messages or to check a `--link-message`
    path, stopping at that listing rather than asking about no link or
    rejecting the path."""
    link_repo = make_repo(new_lore_repo, {"link-file.txt": "link content\n"})
    urc = make_repo(new_lore_repo, {"main.txt": "main content\n"})
    urc.link_add("linked", link_repo.get_id(), "/")
    urc.commit("Add link")
    urc.write_files({"linked/link-file.txt": "updated link\n"})
    urc.stage(scan=True)

    env = urc.sandboxed_env(
        **LORE_SERVICE_ENVIRONMENT,
        LORE_SERVICE_EXECUTABLE=str(Path(global_dir_name) / "no-such-lore-binary"),
    )

    def relayed(*args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [urc.lore_executable_path, "--repository", urc.path, *args],
            capture_output=True,
            text=True,
            env=env,
            cwd=urc.path,
            stdin=subprocess.DEVNULL,
            check=False,
        )

    listed = relayed("link", "list", "--staged")
    assert listed.returncode == SERVICE_UNAVAILABLE, listed.stdout + listed.stderr

    committed = relayed("commit", "Main message")
    output = committed.stdout + committed.stderr
    assert committed.returncode == SERVICE_UNAVAILABLE, output
    assert "Linked repositories with staged changes" not in committed.stdout, output
    assert output.count("Failed to send command to Lore service") == 1, output

    messaged = relayed(
        "commit", "Main message", "--link-message", "linked", "Linked message"
    )
    output = messaged.stdout + messaged.stderr
    assert messaged.returncode == SERVICE_UNAVAILABLE, output
    assert "does not match" not in output, output


@pytest.mark.smoke
def test_link_list_staged_through_the_service(new_lore_repo, background_lore_service):
    """With the service in use, listing staged links is carried out by the
    service, which holds the repository, rather than by a client that would
    wait on the service's lock. An interactive commit lists them twice: to ask
    for a message per link, and to check each `--link-message` path."""
    link_repo = make_repo(new_lore_repo, {"link-file.txt": "link content\n"})
    urc = make_repo(
        new_lore_repo,
        {"main.txt": "main content\n"},
        environment_vars=LORE_SERVICE_ENVIRONMENT.copy(),
    )
    link_path = "linked"
    urc.link_add(link_path, link_repo.get_id(), "/")
    urc.commit("Add link")

    urc.write_files({f"{link_path}/link-file.txt": "updated link\n"})
    urc.stage(scan=True)

    output = urc.link_list(staged=True)
    assert f"{link_path} (1 file changed)" in output, output

    urc.commit("Main message")

    urc.write_files({f"{link_path}/link-file.txt": "updated link again\n"})
    urc.stage(scan=True)
    urc.commit("Main message", link_messages={link_path: "Link message"})
    assert "No linked repositories with staged changes" in urc.link_list(staged=True)


@pytest.mark.smoke
def test_link_scoped_commit_reports_statistics(new_lore_repo):
    """A commit scoped to a link is a commit, and has to report what it cost. The
    scoped paths return before the one every other commit takes, so a report bound
    to that path alone would leave every link and layer commit silent."""
    link_path = "linked"
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"link-file.txt": "initial link content\n"},
        {"parent-file.txt": "parent content\n"},
    )

    linked_file = f"{link_path}/link-file.txt"
    repo.write_files({linked_file: "modified link content\n"})
    repo.stage(linked_file)

    stats = parse_commit_stats_json(
        repo.commit("Link-scoped commit", link=link_path, json=True, stats=1)
    )
    assert stats is not None, "a link-scoped commit must emit its statistics event"

    files = stats["files"]
    assert files["modified"] == 1, (
        f"the one file changed inside the link was committed as a modification, "
        f"got {files}"
    )
    assert files["files"] == 1, f"and it is the only file committed, got {files}"
    assert stats["fragments"]["fragmentsProduced"] > 0, (
        f"the commit wrote fragments, got {stats['fragments']}"
    )


@pytest.mark.smoke
def test_link_scoped_commit_no_parent_change(new_lore_repo):
    """Test that link-scoped commit preserves parent's own staged changes."""
    link_path = "linked"
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"link-file.txt": "initial link content\n"},
        {"parent-file.txt": "parent content\n"},
    )

    repo.write_files({"parent-file.txt": "modified parent content\n"})
    repo.stage("parent-file.txt")

    linked_file = f"{link_path}/link-file.txt"
    repo.write_files({linked_file: "modified link content\n"})
    repo.stage(linked_file)

    pin = scoped_link_commit(repo, "Link-only commit", link_path)
    assert "parent-file.txt" in status_by_path(repo), (
        "the parent's own staged change must survive the scoped commit"
    )

    repo.commit("Parent commit with file and link pin")
    assert_pin_committed(repo, link_path, pin)


@pytest.mark.smoke
def test_link_scoped_commit_not_a_link(new_lore_repo):
    """Test that --link on a non-link path fails."""
    repo = make_repo(
        new_lore_repo,
        {
            "regular-dir/file.txt": "content\n",
        },
    )

    repo.write_files({"regular-dir/file.txt": "modified\n"})
    repo.stage(scan=True)

    # Try to commit with --link pointing to a regular directory
    with pytest.raises(NotALinkError):
        repo.commit("Should fail", link="regular-dir")


@pytest.mark.smoke
def test_link_scoped_commit_nothing_staged(new_lore_repo):
    """Test that --link with no staged changes in the link fails."""
    link_path = "linked"
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "link content\n",
        },
        {
            "parent-file.txt": "parent content\n",
        },
    )

    # No changes in the link — commit should fail
    with pytest.raises(NothingStagedError):
        repo.commit("Should fail", link=link_path)


@pytest.mark.smoke
def test_link_scoped_commit_consecutive(new_lore_repo):
    """Test two consecutive --link commits without committing the parent in between."""
    link_path = "linked"
    repo, _link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {"link-file.txt": "initial link content\n"},
        {"parent-file.txt": "parent content\n"},
    )

    repo.write_files({f"{link_path}/first.txt": "first file\n"})
    repo.stage(f"{link_path}/first.txt")

    scoped_link_commit(repo, "First link commit", link_path)

    # No parent revision in between
    repo.write_files({f"{link_path}/second.txt": "second file\n"})
    repo.stage(f"{link_path}/second.txt")

    second = scoped_link_commit(repo, "Second link commit", link_path)

    repo.commit("Update link pin")
    assert_pin_committed(repo, link_path, second)


@pytest.mark.smoke
def test_link_scoped_commit_push_propagates_to_link(new_lore_repo):
    """Pushing after a `commit --link` must push the linked repo's new revision,
    which a later push then leaves alone, querying the parent's branch only.

    Regression test: `commit --link <path>` creates a new revision in the linked
    repo and advances its branch, but does NOT create a new revision in the parent.
    A subsequent `lore push` from the parent checked only whether the parent had
    new revisions to push; if not, it returned early without walking the link list,
    leaving the new link revision unpushed.
    """
    link_path = "linked"
    repo, link_repo = make_parent_with_link(
        new_lore_repo,
        link_path,
        {
            "link-file.txt": "initial link content\n",
        },
        {
            "parent-file.txt": "parent content\n",
        },
    )

    # Snapshot parent's remote latest — should be unchanged after the link-scoped push
    parent_remote_before = repo.branch_info().remote_latest

    repo.write_files({f"{link_path}/link-file.txt": "updated link content\n"})
    repo.stage(f"{link_path}/link-file.txt")

    link_commit_message = "Link-only update via --link"
    repo.commit(link_commit_message, link=link_path)

    # Parent should have no new revision to push (the commit only advanced the link)
    assert repo.branch_info().local_latest == parent_remote_before, (
        "Parent should have no new revision after commit --link"
    )

    # Push from the parent — should propagate the link's new revision to the remote
    repo.push()

    # Pull the link's remote into the standalone clone we made earlier. If the
    # link revision was pushed, its message will now be the linked repo's latest.
    link_repo.sync()
    link_info = link_repo.revision_info(check=True, no_pager=True)
    assert link_info.message == link_commit_message, (
        f"Link revision created by `commit --link` was not pushed to the linked repository's remote. "
        f"Expected message '{link_commit_message}', got '{link_info.message}'"
    )
    output = repo.push(level="debug")
    queried = re.findall(r"Query branch: .* in repository (\w+)$", output, re.MULTILINE)
    assert set(queried) == {repo.get_id()}, queried


@pytest.mark.smoke
def test_link_scoped_commit_subdirectory_source_path_translation(new_lore_repo):
    """When a link's source_path is a subdirectory of the source repo (e.g.
    FolderProvidingLink) and the link is mounted under a different name in
    the parent (e.g. FolderReceivingLink), a link-scoped commit (--link
    FolderReceivingLink) for a newly-added file used to fail with:

      Failed writing file FolderProvidingLink/<file> to immutable store:
      ... <link_path>/FolderProvidingLink/<file>: cannot find the path

    The path translation from remote tree path -> local filesystem path
    erroneously concatenated the source folder name onto the local link
    folder, instead of substituting it.
    """
    # Source repo with a subdirectory we will link out of.
    source_repo = make_repo(
        new_lore_repo,
        {
            "FolderProvidingLink/SharedFile.txt": "AAAA\n",
        },
    )

    pinned_revision = source_repo.branch_info().local_latest

    # Receiving repo with a folder that will receive the link, mounted under
    # a different name than the source folder.
    receiving_repo: Lore = new_lore_repo()
    receiving_repo.make_dirs("FolderReceivingLink")
    receiving_repo.stage(scan=True)
    receiving_repo.commit("Create FolderReceivingLink")
    receiving_repo.push()

    add_a_link(
        receiving_repo,
        source_repo,
        "FolderProvidingLink",
        "FolderReceivingLink",
        pin=pinned_revision,
    )

    # Sanity: linked file is mounted directly under the link path, not
    # nested inside FolderProvidingLink.
    assert receiving_repo.file_exists("FolderReceivingLink/SharedFile.txt"), (
        "SharedFile.txt should be mounted directly under FolderReceivingLink"
    )
    assert not receiving_repo.file_exists(
        "FolderReceivingLink/FolderProvidingLink/SharedFile.txt"
    ), "Source folder name must not appear nested inside the link path"

    new_file = "FolderReceivingLink/SharedFile2.txt"
    receiving_repo.write_files({new_file: "BBBB\n"})
    receiving_repo.stage(new_file)

    # Link-scoped commit must succeed. The bug caused this to fail because
    # the commit code looked for the file at
    # FolderReceivingLink/FolderProvidingLink/SharedFile2.txt on disk.
    scoped_link_commit(
        receiving_repo, "File added to linked folder", "FolderReceivingLink"
    )

    # Finalize the parent so the new link pin is recorded.
    receiving_repo.commit("Update link pin")
    receiving_repo.push()

    # The new file must be reachable through the link in a fresh clone.
    sync_repo = receiving_repo.clone()
    assert sync_repo.file_exists("FolderReceivingLink/SharedFile2.txt"), (
        "Newly committed file must be present under the link in a fresh clone"
    )
    assert sync_repo.file_exists("FolderReceivingLink/SharedFile.txt"), (
        "Original linked file must still be present under the link"
    )


@pytest.mark.smoke
def test_link_commit_deletes_a_staged_file_gone_from_the_mount(new_lore_repo):
    """A commit of a staged edit of a linked file that the working tree no longer holds deletes
    the file from the linked revision, the rest of the mount kept."""
    repo, _ = make_parent_with_link(
        new_lore_repo, link_files={"linked.txt": "linked\n", "keep.txt": "keep\n"}
    )
    linked = os.path.join("vendor", "lib", "linked.txt")
    repo.write_files({linked: "edited\n"})
    repo.stage([linked])
    repo.remove_file(linked)
    repo.commit("Edit, then remove, through the link")

    assert not parse_status_json(repo.status(scan=True, json=True))
    assert repo.file_exists(os.path.join("vendor", "lib", "keep.txt"))


@pytest.mark.smoke
def test_link_commit_keeps_a_merged_move_moved_back_on_disk_at_its_source(
    new_lore_repo,
):
    """A commit of a merge into a link drawn from a subtree, which moved a file within it, keeps
    the file at its committed path in the link's revision where the working tree moved it back
    there since, the merge's move left out."""
    repo, link_repo = make_parent_with_link(
        new_lore_repo,
        link_files={"sub/a.txt": "a\n", "sub/k.txt": "k\n"},
        source_path="sub/",
    )
    mount = "vendor/lib"
    repo.branch_create("feature")
    repo.write_commit_push(
        "Edit k.txt on feature", {f"{mount}/k.txt": "k on feature\n"}
    )
    link_repo.branch_switch("feature")
    link_repo.move("sub/a.txt", "sub/moved.txt")
    link_repo.stage_move("sub/a.txt", "sub/moved.txt")
    link_repo.commit("Move a.txt")
    link_repo.push()
    repo.branch_switch("main")

    repo.branch_merge_start("feature", link=mount, no_commit=True)
    assert repo.file_exists(f"{mount}/moved.txt"), mount_listing(repo, mount)
    repo.move(f"{mount}/moved.txt", f"{mount}/a.txt")
    repo.commit("Merge the move, moved back")
    repo.push()

    fresh = repo.clone()
    assert fresh.file_exists(f"{mount}/a.txt"), "the file stays at its source"
    assert not fresh.file_exists(f"{mount}/moved.txt"), "the move is left out"


@pytest.mark.smoke
@pytest.mark.parametrize("mount", ["vendor/lib", "vendor/deep/lib"])
def test_commit_keeps_a_removed_directory_holding_a_link_and_the_link(
    new_lore_repo, mount
):
    """A commit of a staged edit in a directory that holds a link's mount, at any depth below it,
    the directory removed from the working tree since, deletes the edited file alone: the
    directory, what else it holds and the link stay, as a mount leaves only by the link's
    removal."""
    repo, _ = make_parent_with_link(
        new_lore_repo,
        mount,
        parent_files={
            "vendor/other.txt": "other\n",
            "vendor/keep.txt": "keep\n",
            "o.txt": "o\n",
        },
    )
    other = os.path.join("vendor", "other.txt")
    repo.write_files({other: "edited\n"})
    repo.stage([other])
    repo.rmtree("vendor")
    repo.commit("Remove the vendor directory")

    deltas = parse_jsonl(
        repo.revision_info(delta=True, json=True, offline=True), "revisionInfoDelta"
    )
    deleted = sorted(delta["path"] for delta in deltas if delta["action"] == "delete")
    assert deleted == ["vendor/other.txt"], deltas
    repo.push()

    fresh = repo.clone()
    assert working_tree_files(fresh) == sorted(
        ["o.txt", "vendor/keep.txt", f"{mount}/linked.txt"]
    ), f"The branch keeps the link mounted, got {working_tree_files(fresh)}"


@pytest.mark.smoke
def test_revision_info_delta_lists_the_files_a_pin_bump_changed(new_lore_repo):
    """A revision moving a link's pin lists, beside the mount, each file the pin move changed
    inside the link, as `revision diff` does."""
    parent, _, before_bump, pin_v2 = parent_linking_the_first_of_two_pins(
        new_lore_repo,
        "libs/shared",
        {"a.txt": "v1\n", "sub/b.txt": "b1\n", "old.txt": "old\n"},
        {"a.txt": "v2\n", "sub/c.txt": "c1\n"},
        deleted=("old.txt",),
    )
    parent.link_update("libs/shared", pin=pin_v2)
    parent.write_files({"README.txt": "touched\n"})
    parent.stage("README.txt")
    parent.commit("Bump the link and touch README")
    parent.push()

    delta = revision_delta(parent)
    assert delta == [
        ("README.txt", "keep", True),
        ("libs", "keep", False),
        ("libs/shared", "keep", False),
        ("libs/shared/a.txt", "keep", True),
        ("libs/shared/old.txt", "delete", False),
        ("libs/shared/sub/c.txt", "add", False),
    ], delta
    diff_paths = {
        path for _, path in parse_revision_diff(parent.revision_diff(before_bump))
    }
    assert {path for path, _, _ in delta} - {"libs"} == diff_paths


@pytest.mark.smoke
def test_revision_info_delta_lists_a_file_committed_through_the_mount(new_lore_repo):
    """A commit through the mount lists the linked file it changed under the mount."""
    parent, _ = make_parent_with_link(new_lore_repo)
    parent.write_files({DEFAULT_LINKED_FILE: "changed through the mount\n"})
    parent.stage(DEFAULT_LINKED_FILE)
    parent.commit("Change the linked file")

    assert revision_delta(parent) == [
        ("vendor", "keep", False),
        ("vendor/lib", "keep", False),
        (DEFAULT_LINKED_FILE, "keep", True),
    ]


@pytest.mark.smoke
def test_revision_info_delta_lists_only_the_mount_when_the_mounted_part_is_unchanged(
    new_lore_repo,
):
    """A pin bump that changes only content outside a subtree mount lists the mount alone."""
    parent, link_repo = make_parent_with_link(
        new_lore_repo,
        link_files={"mounted/a.txt": "a\n", "outside/b.txt": "b\n"},
        source_path="mounted",
    )
    pin = push_revision(
        link_repo, "Change outside the mount", {"outside/b.txt": "b2\n"}
    )
    update_link(parent, "vendor/lib", pin=pin)

    assert revision_delta(parent) == [
        ("vendor", "keep", False),
        ("vendor/lib", "keep", False),
    ]


@pytest.mark.smoke
def test_revision_info_delta_lists_a_file_changed_inside_a_nested_link(new_lore_repo):
    """A commit through a nested link lists the inner file under both mounts."""
    repo_a, _, _, outer, nested = build_nested_link_repos_at(new_lore_repo, "b", "c")
    inner = f"{nested}/c-data/inner.txt"
    repo_a.write_files({inner: "changed through both links\n"})
    repo_a.stage(inner)
    repo_a.commit("Change the inner file")

    assert revision_delta(repo_a) == [
        (outer, "keep", False),
        (inner, "keep", True),
    ]


@pytest.mark.smoke
def test_revision_info_delta_lists_an_added_link_as_its_mount_alone(new_lore_repo):
    """A revision adding a link lists the mount alone, as an add."""
    parent, _ = make_parent_with_link(new_lore_repo)

    assert revision_delta(parent) == [
        ("vendor", "add", False),
        ("vendor/lib", "add", False),
    ]


@pytest.mark.smoke
def test_revision_info_delta_lists_a_removed_link_as_its_mount_alone(new_lore_repo):
    """A revision removing a link lists the mount alone, as a delete."""
    parent, _ = make_parent_with_link(new_lore_repo, link_path="lib")
    parent.link_remove("lib")
    parent.commit("Remove the link")

    assert revision_delta(parent) == [("lib", "delete", False)]


@pytest.mark.smoke
def test_revision_info_delta_lists_a_move_inside_a_link_with_its_source(new_lore_repo):
    """A pin bump that moved a file inside the link lists the move with its source path."""
    parent, link_repo = make_parent_with_link(new_lore_repo)
    link_repo.move("linked.txt", "moved.txt")
    link_repo.stage_move("linked.txt", "moved.txt")
    link_repo.commit("Move linked.txt")
    link_repo.push()
    update_link(parent, "vendor/lib", pin=link_repo.branch_info().local_latest)

    deltas = revision_delta(parent, fields=("action", "fromPath"))
    assert deltas == [
        ("vendor", "keep", ""),
        ("vendor/lib", "keep", ""),
        ("vendor/lib/moved.txt", "move", "vendor/lib/linked.txt"),
    ], deltas


@pytest.mark.smoke
def test_revision_info_delta_lists_a_file_replaced_by_a_directory_inside_a_link(
    new_lore_repo,
):
    """A pin bump that replaced a linked file with a directory lists the file's deletion as a
    file and the directory's addition."""
    parent, link_repo = make_parent_with_link(
        new_lore_repo, link_files={"x": "file\n", "keep.txt": "keep\n"}
    )
    link_repo.remove_file("x")
    link_repo.write_files({"x/inner.txt": "inner\n"})
    link_repo.stage(scan=True)
    link_repo.commit("Replace x with a directory")
    link_repo.push()
    update_link(parent, "vendor/lib", pin=link_repo.branch_info().local_latest)

    deltas = revision_delta(parent, fields=("action", "flagFile"))
    assert deltas == [
        ("vendor", "keep", False),
        ("vendor/lib", "keep", False),
        ("vendor/lib/x", "add", False),
        ("vendor/lib/x", "delete", True),
        ("vendor/lib/x/inner.txt", "add", True),
    ], deltas


@pytest.mark.smoke
def test_revision_info_delta_lists_a_linked_file_the_view_leaves_out(new_lore_repo):
    """The changes inside a link are listed whatever the instance's view, as the revision's own
    are."""
    parent, link_repo = make_parent_with_link(
        new_lore_repo, link_files={"sub/a.txt": "a\n", "b.txt": "b\n"}
    )
    pin = push_revision(link_repo, "Change sub/a.txt", {"sub/a.txt": "a2\n"})
    update_link(parent, "vendor/lib", pin=pin)
    with open(os.path.join(parent.dot_path(), "view"), "w") as view_file:
        view_file.write("/vendor/lib/sub/*\n")

    assert revision_delta(parent) == [
        ("vendor", "keep", False),
        ("vendor/lib", "keep", False),
        ("vendor/lib/sub/a.txt", "keep", True),
    ]


@pytest.mark.smoke
def test_revision_info_delta_lists_a_remounted_link_as_its_mount_alone(new_lore_repo):
    """A revision remounting a link onto another subtree at a new pin lists the mount alone, as
    the two subtrees don't correspond."""
    parent, link_repo = make_parent_with_link(
        new_lore_repo,
        link_files={"a/x.txt": "x\n", "b/y.txt": "y\n"},
        source_path="a",
    )
    pin = push_revision(
        link_repo, "Change both subtrees", {"a/x.txt": "x2\n", "b/y.txt": "y2\n"}
    )
    remount(parent, "vendor/lib", link_repo.get_id(), "b", pin=pin)

    assert revision_delta(parent) == [
        ("vendor", "keep", False),
        ("vendor/lib", "keep", False),
    ]


@pytest.mark.smoke
def test_revision_info_metadata_reads_a_linked_file_from_its_repository(new_lore_repo):
    """`revision info --metadata` reports the metadata of a file changed inside a link as the
    linked repository records it."""
    parent, link_repo = make_parent_with_link(new_lore_repo)
    link_repo.write_files({"linked.txt": "changed\n"})
    link_repo.stage("linked.txt")
    link_repo.file_metadata_set("linked.txt", ["owner", "linked@example.com"])
    link_repo.commit("Change linked.txt with metadata")
    link_repo.push()
    update_link(parent, "vendor/lib", pin=link_repo.branch_info().local_latest)

    metadata = parse_jsonl(parent.revision_info(metadata=True, json=True), "metadata")
    assert {"key": "owner", "value": "linked@example.com"} in [
        {"key": entry["key"], "value": entry["value"]["data"]} for entry in metadata
    ], metadata


@pytest.mark.smoke
def test_revision_info_metadata_reads_each_file_of_a_shared_block_and_revision(
    new_lore_repo,
):
    """`revision info --metadata` reports each file's own metadata where several files share a
    metadata block, inside the link and in the revision itself, as it reuses the block it read
    last."""
    parent, link_repo = make_parent_with_link(
        new_lore_repo, link_files={"a.txt": "a\n", "b.txt": "b\n"}
    )
    link_repo.write_files({"a.txt": "a changed\n", "b.txt": "b changed\n"})
    link_repo.stage(["a.txt", "b.txt"])
    link_repo.file_metadata_set("a.txt", ["owner", "a@example.com"])
    link_repo.file_metadata_set("b.txt", ["owner", "b@example.com"])
    link_repo.commit("Change both linked files with metadata")
    link_repo.push()
    parent.write_files({DEFAULT_PARENT_FILE: "changed\n"})
    parent.stage(DEFAULT_PARENT_FILE)
    parent.file_metadata_set(DEFAULT_PARENT_FILE, ["owner", "parent@example.com"])
    parent.link_update(DEFAULT_LINK_MOUNT, pin=link_repo.branch_info().local_latest)
    parent.commit("Change the parent file and bump the link")

    metadata = parse_jsonl(parent.revision_info(metadata=True, json=True), "metadata")
    owners = sorted(
        entry["value"]["data"] for entry in metadata if entry["key"] == "owner"
    )
    assert owners == ["a@example.com", "b@example.com", "parent@example.com"], metadata


@pytest.mark.smoke
def test_link_commit_of_a_nested_link_sets_the_metadata_on_each_revision_it_creates(
    new_lore_repo,
):
    """`commit --link` of a nested link sets --metadata on the revision it creates in the linked
    repository holding the link, as on the revision in the nested one."""
    repo_a, repo_b, repo_c, _, nested = build_nested_link_repos_at(
        new_lore_repo, "b", "c"
    )
    inner = f"{nested}/c-data/inner.txt"
    repo_a.write_files({inner: "changed through both links\n"})
    repo_a.stage(inner)
    repo_a.commit(
        "Change the inner file", link=nested, metadata={"change-request": "CR-9"}
    )
    repo_a.commit("Take the link's commit")
    repo_a.push()

    for name, repo in (("holding", repo_b), ("nested", repo_c)):
        repo.sync()
        got = metadata_value(repo.revision_metadata_get("change-request"))
        assert got == "CR-9", (name, got)


@pytest.mark.smoke
def test_link_commit_sets_the_metadata_on_the_linked_revision(new_lore_repo):
    """`commit --metadata` of a change inside a link sets the entries on the revision it creates
    in the linked repository, as on the parent's revision."""
    parent, link_repo = make_parent_with_link(new_lore_repo)
    parent.write_files({f"{DEFAULT_LINK_MOUNT}/changed.txt": "changed\n"})
    parent.stage(scan=True)

    parent.commit("Change the link", metadata={"change-request": "CR-9"})
    parent.push()

    for repo in (parent, link_repo.clone()):
        got = metadata_value(repo.revision_metadata_get("change-request"))
        assert got == "CR-9", got
