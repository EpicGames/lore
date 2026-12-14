# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import logging
import os

import grpc
import grpc_probe
import pytest
from error_types import LoreException
from lore_parsers import parse_jsonl, parse_push_stats_json, parse_revision_list_json
from protobuf_wire import (
    encode_bytes_field,
    encode_varint_field,
    field_bool,
    field_bytes,
    parse_fields,
)

from lore import Lore

logger = logging.getLogger(__name__)

# Size of each of the three large files in `test_push`: many dozens of
# fragments, and deliberately not a multiple of any block size. It was ten times
# this, a gigabyte of random data written, pushed, cloned and compared, which
# made the test one of the slowest in the suite without covering more.
LARGE_FILE_SIZE = 34567890


@pytest.mark.smoke
def test_push(new_lore_repo):
    repo: Lore = new_lore_repo()
    # Generate some files
    text_file = "text-File.txt"
    other_file = "some_other.uasset"
    large_file = "some_large_file.uasset"
    my_feature_file = "my_feature_file.uasset"
    my_mega_feature_file = "my_mega_feature_file.uasset"

    with repo.open_file(text_file, "w+") as output_file:
        output_file.writelines(["One line\n", "Another line\n", "Third line\n"])

    with repo.open_file(other_file, "w+b") as output_file:
        output_file.write(os.urandom(1234))

    # Generate a larger file
    with repo.open_file(large_file, "w+b") as output_file:
        output_file.write(os.urandom(LARGE_FILE_SIZE))

    # Stage the files
    repo.stage(scan=True)

    # Commit offline
    repo.commit("Test commit", offline=True)

    # Create the feature branch without pushing the main branch
    repo.branch_create("my-feature", offline=True)

    # Generate another large file
    with repo.open_file(my_feature_file, "w+b") as output_file:
        output_file.write(os.urandom(LARGE_FILE_SIZE))

    # Stage the repository again
    repo.stage(scan=True)

    # Commit the files again
    repo.commit("My feature commit", offline=True)

    # Create the mega feature branch
    repo.branch_create("my-mega-feature", offline=True)

    # Generate another large file
    with repo.open_file(my_mega_feature_file, "w+b") as output_file:
        output_file.write(os.urandom(LARGE_FILE_SIZE))

    # Stage the repository again
    repo.stage(scan=True)

    # Commit the files again
    repo.commit("My mega feature commit", offline=True)

    # Push the feature branch
    repo.push()

    # Push the feature branch again
    output = repo.push()
    assert "Revision is already pushed" in output, (
        "Missing message that nothing needs to be pushed"
    )

    # Clone the repository
    clone = repo.clone()

    # Switch to my-mega-feature branch
    clone.branch_switch("my-mega-feature")

    # Verify files contents, mode and last modified timestamp
    assert repo.compare_file(clone, text_file)
    assert repo.compare_file(clone, other_file)
    assert repo.compare_file(clone, large_file)
    assert repo.compare_file(clone, my_feature_file)
    assert repo.compare_file(clone, my_mega_feature_file)

    # Try pushing the main branch while current branch is the feature branch
    output = repo.branch_info("main")
    local_latest = output.local_latest
    remote_latest = output.remote_latest
    assert local_latest != remote_latest, (
        "Local and remote LATEST are unexpectedly the same"
    )

    repo.push("main")

    output = repo.branch_info("main")
    local_latest = output.local_latest
    remote_latest = output.remote_latest
    assert local_latest == remote_latest, (
        "Local and remote LATEST are unexpectedly different"
    )


def _collect_repo_files(repo: Lore) -> set[str]:
    """Collect all file paths in a repo, relative to root, excluding .lore directory."""
    files = set()
    for dirpath, dirnames, filenames in os.walk(repo.path):
        dirnames[:] = [d for d in dirnames if d not in (".urc", ".lore")]
        for filename in filenames:
            rel = os.path.relpath(os.path.join(dirpath, filename), repo.path)
            files.add(rel.replace("\\", "/"))
    return files


@pytest.mark.smoke
def test_push_fast_forward_merge(new_lore_repo):
    """Fast-forward merge push succeeds when target branch head has moved with
    non-conflicting changes, and subsequent sync resolves cleanly."""
    repo: Lore = new_lore_repo()

    # Create initial content with a deep directory tree on main
    repo.make_dirs(os.path.join("src", "core", "utils"))
    with repo.open_file(os.path.join("src", "core", "utils", "helpers.txt"), "w+") as f:
        f.write("initial helpers content\n")
    with repo.open_file(os.path.join("src", "core", "engine.txt"), "w+") as f:
        f.write("initial engine content\n")
    with repo.open_file("readme.txt", "w+") as f:
        f.write("initial readme\n")
    repo.stage(scan=True)
    repo.commit("Initial commit with deep tree", offline=True)
    repo.push()

    # Create a feature branch with changes in the deep tree
    repo.branch_create("feature-branch")
    repo.make_dirs(os.path.join("src", "core", "utils", "extra"))
    with repo.open_file(
        os.path.join("src", "core", "utils", "extra", "new_util.txt"), "w+"
    ) as f:
        f.write("new utility from feature branch\n")
    with repo.open_file(os.path.join("src", "core", "utils", "helpers.txt"), "w+") as f:
        f.write("modified helpers from feature branch\n")
    repo.stage(scan=True, offline=True)
    repo.commit("Feature branch changes in deep tree", offline=True)
    repo.push()

    # Switch back to main (no additional changes on main before the merge)
    repo.branch_switch("main")

    # Merge the feature branch into main locally
    repo.branch_merge_start("feature-branch")

    # At this point the merge commit's parent_self = main rev 1 (the initial push).
    # Now advance main from another clone to simulate a concurrent push.
    clone_b = repo.clone()
    clone_b.make_dirs(os.path.join("assets", "textures", "hdr"))
    with clone_b.open_file(
        os.path.join("assets", "textures", "hdr", "sky.bin"), "w+b"
    ) as f:
        f.write(os.urandom(4096))
    clone_b.make_dirs(os.path.join("docs", "api", "v2"))
    with clone_b.open_file(
        os.path.join("docs", "api", "v2", "reference.txt"), "w+"
    ) as f:
        f.write("API reference docs\n")
    clone_b.stage(scan=True, offline=True)
    clone_b.commit("Concurrent push from clone B", offline=True)
    clone_b.push()

    # Record the local revision number before the fast-forward merge push
    pre_push_revision = int(repo.revision_info().revision)

    # Push from the original repo with fast-forward merge — the server should
    # create a new merge revision combining the merge and clone_b's changes
    repo.push(fast_forward_merge=True)

    # Sync to pick up the server-created revision
    repo.sync()

    # The server creates a new revision for the fast-forward merge, so the
    # resulting revision number must be strictly greater than what we pushed
    post_sync_revision = int(repo.revision_info().revision)
    assert post_sync_revision > pre_push_revision, (
        f"Expected revision after fast-forward merge ({post_sync_revision}) "
        f"to be greater than the pushed revision ({pre_push_revision})"
    )

    # The expected set of files after fast-forward merge includes content from:
    # - initial commit (engine.txt, readme.txt)
    # - feature branch (helpers.txt modified, extra/new_util.txt added)
    # - concurrent push from clone_b (sky.bin, reference.txt)
    expected_files = {
        "src/core/utils/helpers.txt",
        "src/core/utils/extra/new_util.txt",
        "src/core/engine.txt",
        "readme.txt",
        "docs/api/v2/reference.txt",
        "assets/textures/hdr/sky.bin",
    }

    # Verify local repo after sync has exactly the expected files
    local_files = _collect_repo_files(repo)
    assert local_files == expected_files, (
        f"Local files after sync differ from expected.\n"
        f"  Extra: {local_files - expected_files}\n"
        f"  Missing: {expected_files - local_files}"
    )

    # Verify via a fresh clone that the server state is correct
    verify = repo.clone()
    clone_files = _collect_repo_files(verify)
    assert clone_files == expected_files, (
        f"Cloned files differ from expected.\n"
        f"  Extra: {clone_files - expected_files}\n"
        f"  Missing: {expected_files - clone_files}"
    )

    # Verify file contents match between synced repo and fresh clone
    for file_path in expected_files:
        assert repo.compare_file(verify, file_path), (
            f"File content mismatch: {file_path}"
        )

    # Verify the server-created revision carries the fast-forward-merge metadata
    ff_metadata = repo.revision_metadata_get("fast-forward-merge")
    assert ff_metadata.strip(), (
        "Expected 'fast-forward-merge' metadata to be set on the server-created revision"
    )

    # Verify merged-by is present (server fallback or preserved from incoming)
    merged_by = repo.revision_metadata_get("merged-by")
    assert merged_by.strip(), (
        "Expected 'merged-by' metadata to be set on the server-created revision"
    )

    # Also verify on a fresh clone
    ff_metadata_clone = verify.revision_metadata_get("fast-forward-merge")
    assert ff_metadata_clone.strip(), (
        "Expected 'fast-forward-merge' metadata on fresh clone's latest revision"
    )


@pytest.mark.smoke
def test_push_fast_forward_merge_conflict(new_lore_repo):
    """Fast-forward merge push fails when the concurrent push modifies a file
    that was also changed by the merge, producing a conflict in the server-side
    diff3."""
    repo: Lore = new_lore_repo()

    # Create initial content with deep tree
    repo.make_dirs(os.path.join("src", "core", "utils"))
    with repo.open_file(os.path.join("src", "core", "utils", "shared.txt"), "w+") as f:
        f.write("initial shared content\n")
    repo.stage(scan=True)
    repo.commit("Initial commit", offline=True)
    repo.push()

    # Create feature branch that modifies the shared file
    repo.branch_create("feature-conflict")
    with repo.open_file(os.path.join("src", "core", "utils", "shared.txt"), "w+") as f:
        f.write("feature branch modified shared content\n")
    repo.stage(scan=True, offline=True)
    repo.commit("Feature modifies shared file", offline=True)
    repo.push()

    # Switch to main (no local changes) and merge the feature branch cleanly
    repo.branch_switch("main")
    repo.branch_merge_start("feature-conflict")

    # Now advance main from another clone by modifying the same file — this
    # creates a conflict between the merge (which changed shared.txt via the
    # feature branch) and the concurrent push (which also changes shared.txt)
    clone_b = repo.clone()
    with clone_b.open_file(
        os.path.join("src", "core", "utils", "shared.txt"), "w+"
    ) as f:
        f.write("concurrent change to shared file on main\n")
    clone_b.stage(scan=True, offline=True)
    clone_b.commit("Concurrent conflicting push", offline=True)
    clone_b.push()

    # Fast-forward merge push should fail due to conflict in server-side diff3
    with pytest.raises(LoreException) as refused:
        repo.push(fast_forward_merge=True)
    assert refused.value.returncode == 41, "the server's refusal exits with BranchAdvanced"


@pytest.mark.smoke
def test_push_fast_forward_merge_non_merge(new_lore_repo):
    """Fast-forward merge also works for non-merge (regular) revisions when the
    target branch head has moved with non-conflicting changes."""
    repo: Lore = new_lore_repo()

    # Create initial content with a deep tree
    repo.make_dirs(os.path.join("src", "core", "utils"))
    with repo.open_file(os.path.join("src", "core", "utils", "config.txt"), "w+") as f:
        f.write("initial config\n")
    with repo.open_file("readme.txt", "w+") as f:
        f.write("initial readme\n")
    repo.stage(scan=True)
    repo.commit("Initial", offline=True)
    repo.push()

    # Make a regular (non-merge) commit modifying a file
    with repo.open_file(os.path.join("src", "core", "utils", "config.txt"), "w+") as f:
        f.write("modified config\n")
    repo.stage(scan=True, offline=True)
    repo.commit("Regular commit", offline=True)

    # Advance main from another clone with a non-conflicting change
    clone_b = repo.clone()
    repo_b_dir = os.path.join("docs", "guides", "setup")
    clone_b.make_dirs(repo_b_dir)
    with clone_b.open_file(os.path.join(repo_b_dir, "install.txt"), "w+") as f:
        f.write("installation guide\n")
    clone_b.stage(scan=True, offline=True)
    clone_b.commit("Concurrent push with docs", offline=True)
    clone_b.push()

    # Record the local revision number before the fast-forward merge push
    pre_push_revision = int(repo.revision_info().revision)

    # Push with --fast-forward-merge should succeed for non-merge revision too
    repo.push(fast_forward_merge=True)

    # Sync to pick up the server-created revision
    repo.sync()

    # The server creates a new revision for the fast-forward merge, so the
    # resulting revision number must be strictly greater than what we pushed
    post_sync_revision = int(repo.revision_info().revision)
    assert post_sync_revision > pre_push_revision, (
        f"Expected revision after fast-forward merge ({post_sync_revision}) "
        f"to be greater than the pushed revision ({pre_push_revision})"
    )

    # Verify all files present
    expected_files = {
        "src/core/utils/config.txt",
        "readme.txt",
        "docs/guides/setup/install.txt",
    }
    local_files = _collect_repo_files(repo)
    assert local_files == expected_files, (
        f"Local files after sync differ from expected.\n"
        f"  Extra: {local_files - expected_files}\n"
        f"  Missing: {expected_files - local_files}"
    )

    # Verify via fresh clone
    verify = repo.clone()
    clone_files = _collect_repo_files(verify)
    assert clone_files == expected_files, (
        f"Cloned files differ from expected.\n"
        f"  Extra: {clone_files - expected_files}\n"
        f"  Missing: {expected_files - clone_files}"
    )

    for file_path in expected_files:
        assert repo.compare_file(verify, file_path), (
            f"File content mismatch: {file_path}"
        )

    # Verify the server-created revision carries the fast-forward-merge metadata
    ff_metadata = repo.revision_metadata_get("fast-forward-merge")
    assert ff_metadata.strip(), (
        "Expected 'fast-forward-merge' metadata on the server-created revision"
    )


@pytest.mark.smoke
def test_push_fast_forward_merge_of_several_revisions_keeps_the_merged_changes(new_lore_repo):
    """Two revisions pushed with a fast-forward merge after another instance pushed two of its
    own. A fresh clone of the remote's latest has both instances' changes, and so does the instance
    once it syncs."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("First", {"a.txt": "first"})
    other = repo.clone()
    repo.write_commit_push("Mine", {"b.txt": "mine"}, offline=True)
    repo.write_commit_push("Mine again", {"b.txt": "mine again"}, offline=True)
    other.write_commit_push("Theirs", {"c.txt": "theirs"})
    other.write_commit_push("Theirs again", {"c.txt": "theirs again"})

    repo.push(fast_forward_merge=True)

    verify = repo.clone()
    assert _collect_repo_files(verify) == {"a.txt", "b.txt", "c.txt"}
    with verify.open_file("b.txt", "r") as f:
        assert f.read() == "mine again"
    with verify.open_file("c.txt", "r") as f:
        assert f.read() == "theirs again"
    repo.sync()
    assert _collect_repo_files(repo) == {"a.txt", "b.txt", "c.txt"}
    with repo.open_file("c.txt", "r") as f:
        assert f.read() == "theirs again"


@pytest.mark.smoke
def test_push_fast_forward_merge_of_a_conflicting_later_revision_keeps_it(new_lore_repo):
    """Two revisions pushed with a fast-forward merge after another instance changed the file the
    second changes: the remote merges the first and refuses the second, the push fails, and the
    branch's local latest stays at the second: status reports it diverged, and a sync merges it
    rather than discarding it."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("First", {"a.txt": "first", "c.txt": "first"})
    other = repo.clone()
    repo.write_commit_push("Mine", {"b.txt": "mine"}, offline=True)
    repo.write_commit_push("Mine on c", {"c.txt": "mine"}, offline=True)
    mine_on_c = repo.branch_info("main").local_latest
    other.write_commit_push("Theirs on c", {"c.txt": "theirs"})

    with pytest.raises(Exception):
        repo.push(fast_forward_merge=True)

    after = repo.branch_info("main")
    merged = repo.revision_info(after.remote_latest, remote=True)
    assert after.local_latest == mine_on_c
    assert merged.message == "Mine"
    assert merged.merge != ""
    status = parse_jsonl(repo.status(json=True), "repositoryStatusRevision")[0]
    assert (status["isLocalAhead"], status["isRemoteAhead"]) == (1, 1)

    repo.sync(check=False)
    with repo.open_file("b.txt", "r") as f:
        assert f.read() == "mine"
    with repo.open_file("c.txt", "r") as f:
        conflicted = f.read()
    assert "mine" in conflicted and "theirs" in conflicted, conflicted


@pytest.mark.smoke
def test_push_fast_forward_merge_case_rename(new_lore_repo):
    """A fast-forward merge of a revision that renames a directory only in case
    keeps the new name and every file below it, an instance that pushed the
    other side renames the directory on disk when it syncs, and a revision
    committed on top of the merge records no move. The follow-up stages online,
    as a sync doesn't cache the file metadata blocks an offline stage reads."""
    repo: Lore = new_lore_repo()
    repo.make_dirs("Docs")
    for path in ["Config.txt", "Docs/Guide.txt", "Docs/notes.txt"]:
        with repo.open_file(path, "w+") as f:
            f.write(f"initial {path}\n")
    repo.stage(scan=True)
    repo.commit("Initial", offline=True)
    repo.push()

    repo.move("Docs", "docs")
    repo.stage(scan=True, case="rename", offline=True)
    repo.commit("Rename in case", offline=True)

    clone_b = repo.clone()
    with clone_b.open_file("other.txt", "w+") as f:
        f.write("concurrent\n")
    clone_b.stage(scan=True, offline=True)
    clone_b.commit("Concurrent push", offline=True)
    clone_b.push()

    repo.push(fast_forward_merge=True)

    expected = {"Config.txt", "docs/Guide.txt", "docs/notes.txt", "other.txt"}
    assert _collect_repo_files(repo.clone()) == expected
    repo.sync()
    assert _collect_repo_files(repo) == expected
    clone_b.sync()
    assert _collect_repo_files(clone_b) == expected

    with repo.open_file("follow.txt", "w+") as f:
        f.write("follow\n")
    repo.stage(scan=True)
    repo.commit("Follow-up", offline=True)
    deltas = parse_jsonl(
        repo.revision_info(delta=True, json=True, offline=True), "revisionInfoDelta"
    )
    assert [delta for delta in deltas if delta["action"] == "move"] == [], deltas


@pytest.mark.smoke
def test_push_non_current_branch_preserves_anchor(new_lore_repo):
    """Pushing a branch that is not the current branch must not corrupt the
    workspace anchor. Regression test for UCS-19529: a previous bug had
    ``branch::push`` write the pushed branch's latest revision into the
    workspace-wide ``ANCHOR_CURRENT`` slot, which then leaked into the next
    ``branch::create`` as the new branch's branch-point revision."""
    repo: Lore = new_lore_repo()

    # Initial commit on main, pushed so main exists on the remote.
    with repo.open_file("file.txt", "w+") as f:
        f.write("initial\n")
    repo.stage(scan=True)
    repo.commit("Initial commit")
    repo.push()
    main_head = repo.branch_info("main").local_latest

    # Create branch-a off main (this also switches to it).
    repo.branch_create("branch-a")

    # Local-only commit on branch-a. NOT pushed yet — this revision is
    # what the buggy anchor leak would later surface.
    with repo.open_file("file.txt", "w+") as f:
        f.write("on branch-a\n")
    repo.stage(scan=True)
    repo.commit("Branch-a local commit", offline=True)
    branch_a_head = repo.branch_info("branch-a").local_latest
    assert branch_a_head != main_head, (
        "branch-a should have advanced past main with the local commit"
    )

    # Switch back to main.
    repo.branch_switch("main")

    # Create branch-b off main (this also switches to it). Workspace anchor
    # should now describe branch-b at main_head.
    repo.branch_create("branch-b")

    # Push branch-a while checked out on branch-b. With the bug this writes
    # ANCHOR_CURRENT = branch_a_head even though the working directory is
    # branch-b at main_head.
    repo.push("branch-a")

    # Create branch-c off branch-b. Its first stack entry must record
    # branch-b at main_head, not branch-a's leaked head.
    repo.branch_create("branch-c")

    info = repo.branch_info("branch-c")
    assert info.parent.startswith("branch-b at "), (
        f"branch-c's parent should be branch-b, got {info.parent!r}"
    )
    branch_c_branch_point = info.parent.split(" at ", 1)[1].strip()
    assert branch_c_branch_point == main_head, (
        f"branch-c's branch-point should be main_head ({main_head}); "
        f"got {branch_c_branch_point} "
        f"(matches branch-a's leaked head: {branch_c_branch_point == branch_a_head})"
    )


_OFFLINE_FILE = "offline.txt"


def _revision_info(repo: Lore, revision: str | None = None, **kwargs) -> dict:
    """The one revision a `revision info` reports, with the metadata keys it records."""
    revisions = parse_revision_list_json(
        repo.revision_info(revision, json=True, **kwargs)
    )
    assert len(revisions) == 1, (
        f"revision info reported {len(revisions)} revision(s) for {revision}"
    )
    return revisions[0]


def _offline_line_against_an_advancing_remote(repo: Lore) -> tuple[Lore, list[str]]:
    """Leave a clone holding three revisions committed offline while the remote moved on
    two revisions underneath it, and answer with that clone and the signatures it
    committed.

    The signatures have to be captured as they are made. Whichever way the two lines are
    joined, the merge reaches the offline ones through its second parent, which the
    history walk does not follow, so afterwards there is nowhere to read them back from.
    """
    offline = repo.clone()
    advancing = repo.clone()

    offline_revisions = []
    for index in range(3):
        with offline.open_file(_OFFLINE_FILE, "w+") as output_file:
            output_file.write(f"offline change {index}\n")
        offline.stage(_OFFLINE_FILE, offline=True)
        offline.commit(f"Offline commit {index}", offline=True)
        offline_revisions.append(_revision_info(offline, offline=True)["revision"])

    for index in range(2):
        with advancing.open_file("advancing.txt", "w+") as output_file:
            output_file.write(f"remote change {index}\n")
        advancing.stage("advancing.txt", offline=True)
        advancing.commit(f"Remote commit {index}", offline=True)
        advancing.push()

    return offline, offline_revisions


def _assert_offline_line_is_readable(
    reader: Lore, offline_revisions: list[str]
) -> None:
    """Every revision of the offline line has to be readable from a clone that has only
    ever talked to the server.

    The signature alone does not tell whether it arrived: a revision whose metadata blob
    never reached the peer still reports its signature and its parent. So this reads the
    branch, timestamp and message, which come from that blob, and then syncs to each
    revision, which needs its tree.
    """
    for index, revision in enumerate(offline_revisions):
        info = _revision_info(reader, revision)
        assert info["revision"] == revision, (
            f"revision info reported {info['revision']} for {revision}"
        )
        assert info["metadata"].get("branch"), f"revision {revision} reports no branch"
        assert info["metadata"].get("timestamp"), (
            f"revision {revision} reports no timestamp"
        )
        assert info["metadata"].get("message") == f"Offline commit {index}", (
            f"revision {revision} reports message {info['metadata'].get('message')!r}"
        )

    for index, revision in enumerate(offline_revisions):
        reader.sync(revision)
        with reader.open_file(_OFFLINE_FILE, "r") as input_file:
            assert input_file.read() == f"offline change {index}\n", (
                f"revision {revision} realized the wrong content"
            )


@pytest.mark.smoke
def test_push_uploads_the_line_a_sync_merged(new_lore_repo):
    """A line committed offline reaches the peer only through the merge a later sync
    builds, which names it as its second parent instead of putting it on the branch
    history a push walks. An online commit uploads what it writes as it writes it, so it
    is the offline case that leaves the whole line to the push, and nothing else uploads
    it.
    """
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Shared base", {"shared.txt": ["base\n"]})

    offline, offline_revisions = _offline_line_against_an_advancing_remote(repo)

    offline.sync()
    offline.push()

    _assert_offline_line_is_readable(repo.clone(), offline_revisions)


@pytest.mark.smoke
def test_push_uploads_the_line_a_server_merge_joined(new_lore_repo):
    """The same offline line, joined the other way: rather than a sync building the merge
    locally, the push hands the line to the server and the server merges.

    Nothing merged the line before it was pushed, so it arrives as the branch history the
    push walks from the local latest, and the merge naming it is one the server builds
    afterwards. That is a route of its own rather than the one a line reached only through
    a merge takes, and what it has to leave behind is the same: every revision of the line
    readable from a clone that has only ever talked to the server.
    """
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Shared base", {"shared.txt": ["base\n"]})

    offline, offline_revisions = _offline_line_against_an_advancing_remote(repo)

    offline.push(fast_forward_merge=True)

    reader = repo.clone()

    # What followed the merge the server made was rebased onto it and answers to a new
    # signature, so the line is picked back up off the branch history, oldest first
    history = parse_revision_list_json(reader.history(json=True))
    landed = [
        info["revision"]
        for info in reversed(history)
        if info["metadata"].get("message", "").startswith("Offline commit ")
    ]
    assert len(landed) == 3, f"the offline line landed as {len(landed)} revision(s)"

    _assert_offline_line_is_readable(reader, landed)

    # The revision the server merged in kept the signature it was committed with, and is
    # reachable only through the second parent of that merge — where a sync leaves the
    # whole line
    merged_in = _revision_info(reader, offline_revisions[0])
    assert merged_in["metadata"].get("message") == "Offline commit 0", (
        f"the merged-in revision reports message {merged_in['metadata'].get('message')!r}"
    )


_MERGED_BRANCH_FILE = "feature.txt"
_MERGED_BRANCH_REVISIONS = 16
# The merge carries one file's content over from the line it joins, which the peer holds
# already. Walking the line adds about one fragment per revision on it to that, so a count
# in this range says the line was left alone and one past it says it was walked.
_MERGED_LINE_HELD_FRAGMENTS = 6


@pytest.mark.smoke
def test_push_leaves_a_merged_line_the_peer_holds_alone(new_lore_repo):
    """A merge whose second parent is a branch the peer carries in full leaves that line
    alone.

    The walk of a merged line stops where the peer's latest for the branch that line
    belongs to sits, so a line pushed revision by revision is walked no further. Walking
    it queries the peer for what every revision on it names, which the peer answers that
    it holds, so the fragments a push reports as deduplicated grow with the length of the
    line rather than staying with what the merge itself carries over.
    """
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Shared base", {"shared.txt": ["base\n"]})

    repo.branch_create("feature")
    for index in range(_MERGED_BRANCH_REVISIONS):
        repo.write_commit_push(
            f"Feature commit {index}",
            {_MERGED_BRANCH_FILE: [f"feature change {index}\n"]},
        )

    repo.branch_switch("main")
    repo.branch_merge("feature", message="Merge feature")

    stats = parse_push_stats_json(repo.push(json=True, stats=True))
    assert stats is not None, "the push reported no statistics"
    assert stats["deduplicated"] <= _MERGED_LINE_HELD_FRAGMENTS, (
        f"the push accounted for {stats['deduplicated']} fragment(s) the peer already "
        f"holds against a merged line of {_MERGED_BRANCH_REVISIONS} revision(s): {stats}"
    )

    with repo.open_file(_MERGED_BRANCH_FILE, "r") as input_file:
        assert (
            input_file.read() == f"feature change {_MERGED_BRANCH_REVISIONS - 1}\n"
        ), "the merge did not carry the line's last change"


_UNSEEN_BRANCH_FILE = "unpushed.txt"
_UNSEEN_HISTORY_REVISIONS = 12


@pytest.mark.smoke
def test_push_bounds_a_merged_line_the_peer_never_saw(new_lore_repo):
    """A merge whose second parent is a branch the peer never saw walks that branch's own
    revisions and stops there, rather than carrying on into the history behind it.

    The peer names no latest for a branch it does not have, so the walk of the line falls
    back on where the line meets the one the merge sits on. Without that fallback it
    reaches the branch point and keeps going, taking every revision back to the root with
    it - all of which the peer holds, which is what the count of deduplicated fragments
    exposes.
    """
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Shared base", {"shared.txt": ["base\n"]})
    for index in range(_UNSEEN_HISTORY_REVISIONS):
        repo.write_commit_push(
            f"Main commit {index}", {"main.txt": [f"main change {index}\n"]}
        )

    repo.branch_create("unpushed", offline=True)
    repo.write_commit_push(
        "Unpushed commit", {_UNSEEN_BRANCH_FILE: ["unpushed\n"]}, offline=True
    )

    repo.branch_switch("main")
    repo.branch_merge("unpushed", message="Merge the unpushed branch")

    stats = parse_push_stats_json(repo.push(json=True, stats=True))
    assert stats is not None, "the push reported no statistics"
    assert stats["deduplicated"] <= _MERGED_LINE_HELD_FRAGMENTS, (
        f"the push accounted for {stats['deduplicated']} fragment(s) the peer already "
        f"holds against a line of one revision, behind which the branch carries "
        f"{_UNSEEN_HISTORY_REVISIONS} pushed revision(s): {stats}"
    )

    with repo.open_file(_UNSEEN_BRANCH_FILE, "r") as input_file:
        assert input_file.read() == "unpushed\n", (
            "the merge did not carry the unpushed branch's file"
        )


_NESTED_BRANCH_FILE = "nested.txt"


@pytest.mark.smoke
def test_push_uploads_a_line_merged_into_a_merged_line(new_lore_repo):
    """A merge on a line that is itself reached only through a merge has its own second
    line uploaded too.

    The walk follows the second parent of every merge it reaches, including the ones on the
    lines it is already following, so a branch merged into a line committed offline travels
    with it. Nothing else uploads either: both sit behind the merge a sync builds, which is
    not on the branch history a push walks.
    """
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Shared base", {"shared.txt": ["base\n"]})

    # The remote moves on, so the sync below has a line of its own to join
    advancing = repo.clone()
    advancing.write_commit_push("Remote commit", {"advancing.txt": ["remote\n"]})

    repo.write_commit_push(
        "Offline commit", {"offline.txt": ["offline\n"]}, offline=True
    )
    offline_commit = _revision_info(repo, offline=True)["revision"]

    # A branch the peer never saw, merged into that offline line
    repo.branch_create("side", offline=True)
    repo.write_commit_push(
        "Side commit", {_NESTED_BRANCH_FILE: ["side\n"]}, offline=True
    )
    side_commit = _revision_info(repo, offline=True)["revision"]

    repo.branch_switch("main", local=True)
    repo.branch_merge("side", message="Merge side into the offline line", offline=True)
    merge_commit = _revision_info(repo, offline=True)["revision"]

    repo.sync()
    repo.push()

    reader = repo.clone()
    for revision, message in (
        (offline_commit, "Offline commit"),
        (side_commit, "Side commit"),
        (merge_commit, "Merge side into the offline line"),
    ):
        info = _revision_info(reader, revision)
        assert info["metadata"].get("message") == message, (
            f"revision {revision} reports message {info['metadata'].get('message')!r}"
        )

    reader.sync(side_commit)
    with reader.open_file(_NESTED_BRANCH_FILE, "r") as input_file:
        assert input_file.read() == "side\n", (
            f"revision {side_commit} realized the wrong content"
        )


@pytest.mark.smoke
def test_push_fast_forward_merge_records_the_merge_a_client_records(new_lore_repo):
    """A fast-forward merge of a revision that moves a file and edits another, onto a
    latest that edits a third, records what a client merge records: a second instance
    that syncs holds the merged tree, the moved file's history records the move at the
    merge revision and the add before it, the pushed edit is recorded at the merge
    revision and the edit on latest at latest, and the merge revision's delta records
    the move and the pushed edit and nothing the latest already holds."""
    repo: Lore = new_lore_repo()
    repo.make_dirs("Dir")
    for path in ["Dir/a.txt", "Dir/b.txt", "Top.txt"]:
        with repo.open_file(path, "w+") as f:
            f.write(f"{path}\n")
    repo.stage(scan=True, offline=True)
    repo.commit("Base", offline=True)
    repo.push()
    base = repo.revision_info().signature

    other = repo.clone()
    with other.open_file("Top.txt", "w+") as f:
        f.write("latest\n")
    other.stage(scan=True, offline=True)
    other.commit("Edit on latest", offline=True)
    other.push()
    latest = other.revision_info().signature

    repo.move("Dir/a.txt", "Dir/z.txt")
    repo.file_stage_move("Dir/a.txt", "Dir/z.txt", offline=True)
    with repo.open_file("Dir/b.txt", "w+") as f:
        f.write("pushed\n")
    repo.stage(scan=True, offline=True)
    repo.commit("Move and edit", offline=True)
    pushed = repo.revision_info().signature
    repo.push(fast_forward_merge=True)

    other.sync()
    merged = other.revision_info()
    assert merged.merge.split() == [latest, pushed]
    assert _collect_repo_files(other) == {"Dir/z.txt", "Dir/b.txt", "Top.txt"}
    with other.open_file("Dir/b.txt", "r") as f:
        assert f.read() == "pushed\n"
    with other.open_file("Top.txt", "r") as f:
        assert f.read() == "latest\n"

    def history(path: str) -> list[tuple[str, str, str, str]]:
        entries = parse_jsonl(other.file_history(path, json=True), "fileHistory")
        return [
            (entry["revision"], entry["action"], entry["path"], entry["fromPath"])
            for entry in entries
        ]

    assert history("Dir/z.txt") == [
        (merged.signature, "move", "Dir/z.txt", "Dir/a.txt"),
        (base, "add", "Dir/a.txt", ""),
    ]
    assert [entry[0] for entry in history("Dir/b.txt")] == [merged.signature, base]
    assert [entry[0] for entry in history("Top.txt")] == [latest, base]

    deltas = parse_jsonl(
        other.revision_info(delta=True, json=True, offline=True), "revisionInfoDelta"
    )
    files = {
        delta["path"]: (delta["action"], delta["fromPath"])
        for delta in deltas
        if delta["path"] in ("Dir/z.txt", "Dir/b.txt", "Top.txt")
    }
    assert files["Dir/z.txt"] == ("move", "Dir/a.txt"), deltas
    assert "Dir/b.txt" in files, deltas
    assert "Top.txt" not in files, deltas


def _branch_push(
    grpc_target: str, repo: Lore, branch_id: str, revision: str
) -> tuple[str, bool]:
    """A direct `BranchPush` of `revision` onto `branch_id`, with `fast_forward_merge`. Returns
    the resulting tip, and whether the server merged."""
    request = (
        encode_bytes_field(1, bytes.fromhex(branch_id))
        + encode_bytes_field(2, bytes.fromhex(revision))
        + encode_varint_field(4, 1)
    )
    status, body, message = grpc_probe.call(
        grpc_target,
        "/lore.revision.v1.RevisionService/BranchPush",
        request,
        metadata=grpc_probe.repository_metadata(repo.get_id()),
        timeout=30,
    )
    assert status == grpc.StatusCode.OK, f"{status}: {message}"
    fields = parse_fields(body)
    return field_bytes(fields, 1).hex(), field_bool(fields, 3)


def _commit_file(repo: Lore, path: str, message: str, offline: bool = True) -> None:
    repo.write_files({path: f"{path}\n"})
    repo.stage(scan=True, offline=offline)
    repo.commit(message, offline=offline)


def _two_commit_feature(repo: Lore) -> tuple[str, str]:
    """Base on main, then `feature` with two commits. Returns main's id and feature's tip."""
    _commit_file(repo, "readme.txt", "Base")
    repo.push()
    main = repo.branch_info().id
    repo.branch_create("feature")
    _commit_file(repo, "first.txt", "First")
    _commit_file(repo, "second.txt", "Second")
    repo.push()
    return main, repo.branch_info().local_latest


@pytest.mark.smoke
def test_server_push_of_several_revisions_onto_an_unmoved_latest_keeps_them_all(
    new_lore_repo, lore_grpc_target
):
    """A revision two revisions ahead of an unmoved latest, pushed with a fast-forward merge,
    is stored as it is: the latest is where the two histories meet, so both revisions' changes
    reach main and the server builds no merge.
    """
    repo: Lore = new_lore_repo()
    main, tip = _two_commit_feature(repo)

    result, merged = _branch_push(lore_grpc_target, repo, main, tip)

    assert _collect_repo_files(repo.clone()) == {
        "readme.txt",
        "first.txt",
        "second.txt",
    }
    assert (result, merged) == (tip.lower(), False), (
        "the push should be a plain fast-forward"
    )


@pytest.mark.smoke
def test_server_push_of_several_revisions_onto_a_moved_latest_keeps_them_all(
    new_lore_repo, lore_grpc_target
):
    """As above, with the latest moved: the server builds a merge from where the two histories
    meet, which holds both pushed revisions' changes and the latest's own.
    """
    repo: Lore = new_lore_repo()
    main, tip = _two_commit_feature(repo)

    repo.branch_switch("main")
    clone = repo.clone()
    _commit_file(clone, "docs.txt", "Concurrent")
    clone.push()

    _, merged = _branch_push(lore_grpc_target, repo, main, tip)

    assert _collect_repo_files(repo.clone()) == {
        "readme.txt",
        "first.txt",
        "second.txt",
        "docs.txt",
    }
    assert merged, "the latest moved, so the server should build a merge"


@pytest.mark.smoke
def test_server_push_of_a_sync_merge_onto_an_unmoved_latest_keeps_both_sides(
    new_lore_repo, lore_grpc_target
):
    """A branch whose latest is a sync merge, pushed onto an unmoved latest with a fast-forward
    merge, is stored as it is, with the changes of both sides of the sync merge.
    """
    repo: Lore = new_lore_repo()
    _commit_file(repo, "readme.txt", "Base")
    repo.push()
    main = repo.branch_info().id
    repo.branch_create("feature")
    _commit_file(repo, "feature.txt", "Feature")
    repo.push()

    other = repo.clone()
    other.branch_switch("feature")
    # Online: a fresh clone switched to feature has none of its metadata blocks cached
    _commit_file(other, "remote.txt", "Remote", offline=False)
    other.push()

    with repo.open_file("local.txt", "w+") as f:
        f.write("local.txt\n")
    repo.stage("local.txt")
    repo.commit("Local", local=True)
    repo.sync()
    repo.push()
    tip = repo.branch_info().local_latest
    assert len(repo.revision_info(tip).merge.split()) == 2, (
        "the case needs a sync merge tip"
    )

    result, merged = _branch_push(lore_grpc_target, repo, main, tip)

    assert _collect_repo_files(repo.clone()) == {
        "readme.txt",
        "feature.txt",
        "remote.txt",
        "local.txt",
    }
    assert (result, merged) == (tip.lower(), False), (
        "the push should be a plain fast-forward"
    )


@pytest.mark.smoke
def test_server_push_of_work_after_a_merge_of_the_latest_keeps_both_sides(
    new_lore_repo, lore_grpc_target
):
    """A branch that merged main's latest in and then committed again, pushed onto that unmoved
    latest with a fast-forward merge, is merged onto it, with the changes of both branches.
    """
    repo: Lore = new_lore_repo()
    _commit_file(repo, "readme.txt", "Base")
    repo.push()
    main = repo.branch_info().id
    repo.branch_create("feature")
    _commit_file(repo, "feature.txt", "Feature")
    repo.push()

    other = repo.clone()
    _commit_file(other, "main.txt", "Main")
    other.push()

    repo.branch_merge("main")
    _commit_file(repo, "after.txt", "After")
    repo.push()
    tip = repo.branch_info().local_latest

    _, merged = _branch_push(lore_grpc_target, repo, main, tip)

    assert _collect_repo_files(repo.clone()) == {
        "readme.txt",
        "feature.txt",
        "main.txt",
        "after.txt",
    }
    assert merged, "the latest is in the pushed history only through a merge"


@pytest.mark.smoke
def test_push_fast_forward_merge_of_a_merge_made_twice_keeps_a_later_removal(
    new_lore_repo,
):
    """Two instances merge `feature` into the same revision of main. The second, pushed with a
    fast-forward merge after the first removed a file of main's, keeps the file removed.
    """
    repo: Lore = new_lore_repo()
    _commit_file(repo, "readme.txt", "Base")
    repo.push()
    repo.branch_create("feature")
    _commit_file(repo, "first.txt", "First")
    _commit_file(repo, "second.txt", "Second")
    repo.push()
    repo.branch_switch("main")
    _commit_file(repo, "removed.txt", "Removed later")
    repo.push()
    other = repo.clone()

    repo.branch_merge("feature")
    repo.push()
    os.remove(os.path.join(repo.path, "removed.txt"))
    repo.stage(scan=True)
    repo.commit("Remove")
    repo.push()

    other.branch_merge("feature")
    other.push(fast_forward_merge=True)

    assert _collect_repo_files(repo.clone()) == {
        "readme.txt",
        "first.txt",
        "second.txt",
    }


@pytest.mark.smoke
def test_push_fast_forward_merge_of_a_first_revision_keeps_both(new_lore_repo):
    """Two instances of an empty repository commit, the second one twice. A push of the second
    with a fast-forward merge keeps every file.
    """
    repo: Lore = new_lore_repo()
    other = repo.clone()
    _commit_file(repo, "first.txt", "First")
    _commit_file(other, "second.txt", "Second")
    _commit_file(other, "third.txt", "Third")
    repo.push()

    other.push(fast_forward_merge=True)

    assert _collect_repo_files(repo.clone()) == {"first.txt", "second.txt", "third.txt"}
