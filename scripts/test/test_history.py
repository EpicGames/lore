# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import logging
import time

import pytest
from lore_ffi import DISCONNECTED
from lore_parsers import parse_jsonl
from test_json_output import completed, json_events, run_json

from lore import Lore

logger = logging.getLogger(__name__)


@pytest.mark.smoke
def test_history(new_lore_repo):
    repo: Lore = new_lore_repo()

    # Generate a file
    text_file = "text.txt"

    with repo.open_file(text_file, "w+") as output_file:
        output_file.writelines(["One line\n", "Another line\n", "Third line\n"])

    # Stage and commit the file
    repo.stage(scan=True)
    repo.commit(local=True)

    # Add some more revisions
    for i in range(5):
        with repo.open_file(text_file, "a+") as output_file:
            output_file.writelines([f"Adding line {i + 4}\n"])
        repo.stage(scan=True)
        repo.commit(f"Test commit {i + 2}", local=True)

    # Push changes
    repo.push()
    # Clone repository
    clone = repo.clone()

    # Add some more revisions
    for i in range(5):
        with clone.open_file(text_file, "a+") as output_file:
            output_file.writelines([f"Adding line {i + 9}\n"])
        clone.stage(scan=True)
        clone.commit(f"Test commit {i + 7}", local=True)

    clone.sync("main@4")
    assert clone.revision_info().revision == "4"
    assert clone.history(1)[0].revision == "4"
    assert clone.history(1, "main@head", remote=True)[0].revision == "6"
    assert clone.history(1, "main@head", local=True)[0].revision == "11"
    assert clone.history(1, "main@head")[0].revision == "11"


def _history_json(
    repo: Lore, *flags: str, history_args: tuple[str, ...] = ()
) -> tuple[int, list[dict]]:
    """Exit status and events of `lore history --json` with the global `flags`."""
    result = run_json(repo, [*flags, "history", *history_args])
    return result.returncode, json_events(result)


def _history_entries(events: list[dict]) -> list[dict]:
    return [event for event in events if event["tagName"] == "revisionHistoryEntry"]


def _assert_one_result(returncode: int, events: list[dict], status: int):
    """`events` end in one complete event of `status`, the exit status."""
    assert completed(events) == [status], events
    assert events[-1]["tagName"] == "complete", events
    assert returncode == status, events


@pytest.mark.smoke
def test_history_reports_one_result(new_lore_repo):
    repo: Lore = new_lore_repo()
    repo.write_commit_push("First", {"one.txt": "one"})

    for flags in ((), ("--remote",)):
        returncode, events = _history_json(repo, *flags)
        _assert_one_result(returncode, events, 0)
        assert len(_history_entries(events)) == 1, events


@pytest.mark.smoke
def test_history_with_server_unreachable(new_lore_repo):
    """With nothing listening at the remote, `--remote` fails as disconnected and the
    local history lists the local revisions as its only result."""
    # Nothing listens on port 1, so the connection is refused rather than
    # left to time out.
    repo: Lore = new_lore_repo(remote_url="lore://127.0.0.1:1/", create_repo=False)
    repo.repository_create(offline=True)
    with repo.open_file("d.txt", "w+") as output_file:
        output_file.write("d1\n")
    repo.stage(scan=True)
    repo.commit(local=True)

    for history_args in ((), ("--branch", "main"), ("--revision", "main@1")):
        returncode, events = _history_json(repo, "--remote", history_args=history_args)
        _assert_one_result(returncode, events, DISCONNECTED)
        assert not _history_entries(events), events

    returncode, events = _history_json(repo)
    _assert_one_result(returncode, events, 0)
    assert len(_history_entries(events)) == 1, events


@pytest.mark.smoke
def test_file_history_oneline(new_lore_repo):
    repo: Lore = new_lore_repo()

    text_file = "text.txt"

    # Create the file and commit with a message
    with repo.open_file(text_file, "w+") as f:
        f.write("Initial content\n")
    repo.stage(scan=True)
    repo.commit("First commit", local=True)

    # Modify and commit a few more times
    for i in range(3):
        with repo.open_file(text_file, "a+") as f:
            f.write(f"Line {i + 2}\n")
        repo.stage(scan=True)
        repo.commit(f"Commit number {i + 2}", local=True)

    repo.push()

    # Get file history in oneline mode
    output = repo.file_history(text_file, oneline=True)
    lines = [line for line in output.strip().splitlines() if line.strip()]

    # Should have 4 entries (one per commit that touched the file)
    assert len(lines) == 4, f"Expected 4 oneline entries, got {len(lines)}: {lines}"

    # Each line should match the format: "{revision_number} {message}"
    for line in lines:
        parts = line.split(maxsplit=1)
        assert len(parts) == 2, f"Expected 'revision message' format, got: {line}"
        revision_number, message = parts
        assert revision_number.isdigit(), (
            f"Revision should be numeric, got: {revision_number}"
        )
        assert len(message) > 0, (
            f"Message should not be empty for revision {revision_number}"
        )

    # Verify the messages match what we committed (newest first)
    parts = [line.split(maxsplit=1) for line in lines]
    messages = [p[1] for p in parts]
    assert messages[0] == "Commit number 4"
    assert messages[1] == "Commit number 3"
    assert messages[2] == "Commit number 2"
    assert messages[3] == "First commit"


@pytest.mark.smoke
def test_history_only_branch(new_lore_repo):
    repo: Lore = new_lore_repo()

    text_file = "text.txt"

    # Create initial commits on main
    for i in range(3):
        with repo.open_file(text_file, "w+") as f:
            f.write(f"Main content {i}\n")
        repo.stage(scan=True)
        repo.commit(f"Main commit {i + 1}", local=True)

    repo.push()

    main_history = repo.history(branch="main")
    main_head_signature = main_history[-1].signature

    # Create a feature branch and add commits
    repo.branch_create("feature")
    repo.branch_switch("feature")

    for i in range(4):
        with repo.open_file(text_file, "w+") as f:
            f.write(f"Feature content {i}\n")
        repo.stage(scan=True)
        repo.commit(f"Feature commit {i + 1}", local=True)

    repo.push()

    feature_history = repo.history()
    feature_branch = feature_history[-1].branch

    # --- Case 1: No starting revision (uses current anchor branch) ---
    branch_history = repo.history(only_branch=True)
    assert len(branch_history) == 5, (
        f"Case 1: Expected 5 revisions (4 feature + 1 branch point), got {len(branch_history)}"
    )
    assert branch_history[0].signature == main_head_signature, (
        "Case 1: First entry (branch point) should match main head"
    )
    for entry in branch_history[1:]:
        assert entry.branch == feature_branch, (
            f"Case 1: Expected feature branch, got {entry.branch}"
        )

    # --- Case 2: --branch option ---
    branch_history = repo.history(branch="feature", only_branch=True)
    assert len(branch_history) == 5, (
        f"Case 2: Expected 5 revisions, got {len(branch_history)}"
    )
    assert branch_history[0].signature == main_head_signature, (
        "Case 2: First entry (branch point) should match main head"
    )

    # --- Case 3: branch@revnr specifier from latest ---
    # Revision numbers continue from main (main has 1-3, feature has 4-7)
    branch_history = repo.revision_history(revision="feature@7", only_branch=True)
    assert len(branch_history) == 5, (
        f"Case 3: Expected 5 revisions (4 feature + 1 branch point), got {len(branch_history)}"
    )
    assert branch_history[0].signature == main_head_signature, (
        "Case 3: First entry (branch point) should match main head"
    )

    # --- Case 4: branch@revnr starting mid-branch ---
    branch_history = repo.revision_history(revision="feature@5", only_branch=True)
    # feature@5 is the second feature commit, walk: rev5 -> rev4 -> branch point
    assert len(branch_history) == 3, (
        f"Case 4: Expected 3 revisions, got {len(branch_history)}"
    )
    assert branch_history[0].signature == main_head_signature, (
        "Case 4: First entry (branch point) should match main head"
    )

    # --- Case 5: Raw hash signature (branch inferred from first revision metadata) ---
    # Use the signature of the latest feature commit
    latest_sig = feature_history[-1].signature
    branch_history = repo.revision_history(revision=latest_sig, only_branch=True)
    assert len(branch_history) == 5, (
        f"Case 5: Expected 5 revisions, got {len(branch_history)}"
    )
    assert branch_history[0].signature == main_head_signature, (
        "Case 5: First entry (branch point) should match main head"
    )

    # --- Case 6: Empty branch (no revisions, anchor at branch point) ---
    repo.branch_create("empty-branch")
    repo.branch_switch("empty-branch")

    branch_history = repo.history(only_branch=True)
    assert len(branch_history) == 1, (
        f"Case 6: Expected 1 revision (branch point only), got {len(branch_history)}"
    )
    assert branch_history[0].signature == feature_history[-1].signature, (
        "Case 6: Single entry should be the branch point (feature head)"
    )

    # --- Case 7: --branch on empty branch ---
    branch_history = repo.history(branch="empty-branch", only_branch=True)
    assert len(branch_history) == 1, (
        f"Case 7: Expected 1 revision (branch point only), got {len(branch_history)}"
    )

    # --- Case 8: branch@revnr targeting the branch point revision ---
    # feature@3 is the branch point (main rev 3), which is on main, not feature.
    # Should return just that one revision.
    repo.branch_switch("feature")
    branch_history = repo.revision_history(revision="feature@3", only_branch=True)
    assert len(branch_history) == 1, (
        f"Case 8: Expected 1 revision (branch point only), got {len(branch_history)}"
    )
    assert branch_history[0].signature == main_head_signature, (
        "Case 8: Single entry should be the branch point (main head)"
    )


@pytest.mark.smoke
def test_history_branch_remote_fallback(new_lore_repo):
    repo: Lore = new_lore_repo()

    text_file = "text.txt"

    # A couple of revisions on main so the branch has a branch point
    for i in range(2):
        with repo.open_file(text_file, "w+") as f:
            f.write(f"Main content {i}\n")
        repo.stage(scan=True)
        repo.commit(f"Main commit {i + 1}", local=True)

    repo.push()

    # A branch that the clone below will only ever know from the remote
    repo.branch_create("remote-only")
    repo.branch_switch("remote-only")

    for i in range(3):
        with repo.open_file(text_file, "w+") as f:
            f.write(f"Remote content {i}\n")
        repo.stage(scan=True)
        repo.commit(f"Remote commit {i + 1}", local=True)

    repo.push()

    remote_head = repo.history(branch="remote-only")[-1].signature

    # The clone only syncs main, so it has no local history for "remote-only"
    clone = repo.clone()

    # --local pins the lookup to the local branch, which does not exist here
    assert clone.history(branch="remote-only", local=True) == [], (
        "--local should not fall back to the remote branch"
    )

    # Without a location flag the missing local branch falls back to the remote
    fallback = clone.history(branch="remote-only")
    assert fallback, "expected remote history for a branch missing locally"
    assert fallback[-1].signature == remote_head
    assert clone.history(branch="remote-only", remote=True)[-1].signature == remote_head

    # `history --branch <name>` matches `branch switch <name>; history`
    clone.branch_switch("remote-only")
    assert [entry.signature for entry in clone.history()] == [
        entry.signature for entry in fallback
    ]

    # Now that the branch exists locally the local tip wins over the remote tip
    with clone.open_file(text_file, "w+") as f:
        f.write("Local only content\n")
    clone.stage(scan=True)
    clone.commit("Local only commit", local=True)

    local_head = clone.history(branch="remote-only")[-1].signature
    assert local_head != remote_head, "expected the unpushed local revision"
    assert clone.history(branch="remote-only", remote=True)[-1].signature == remote_head
    assert clone.history(branch="remote-only", local=True)[-1].signature == local_head


@pytest.mark.smoke
def test_history_date_filter(new_lore_repo):
    repo: Lore = new_lore_repo()

    text_file = "text.txt"

    # Make an initial batch of commits
    for i in range(3):
        with repo.open_file(text_file, "w+") as f:
            f.write(f"Content {i}\n")
        repo.stage(scan=True)
        repo.commit(f"Early commit {i + 1}", local=True)

    repo.push()

    # Record a timestamp after the first batch — all subsequent commits will be newer
    mid_ts = time.time_ns() // 1_000_000

    # Make a second batch of commits
    for i in range(2):
        with repo.open_file(text_file, "w+") as f:
            f.write(f"Later content {i}\n")
        repo.stage(scan=True)
        repo.commit(f"Late commit {i + 1}", local=True)

    repo.push()

    # Without a date filter all 5 revisions are returned
    all_history = repo.history()
    assert len(all_history) == 5, f"Expected 5 revisions, got {len(all_history)}"

    # With the mid-point filter only the 2 later commits should be returned
    filtered_history = repo.history(date=mid_ts)
    assert len(filtered_history) == 2, (
        f"Expected 2 revisions after date filter, got {len(filtered_history)}"
    )
    assert filtered_history[0].message == "Late commit 1"
    assert filtered_history[1].message == "Late commit 2"

    # A far-future timestamp should return nothing
    future_ts = (time.time_ns() // 1_000_000) + 99_999_999
    assert repo.history(date=future_ts) == []


@pytest.mark.smoke
def test_file_history_move_entry_carries_the_source_path(new_lore_repo):
    """The move entry in a file's history must name the path the file moved
    from. The path only shows up on the following entry, so a consumer reading
    one entry cannot tell where the file came from without it."""
    repo: Lore = new_lore_repo()

    original_path = "original-file.txt"
    moved_path = "renamed-file.txt"

    with repo.open_file(original_path, "w+") as f:
        f.write("Initial content\n")
    repo.stage(scan=True)
    repo.commit("Add the file", local=True)

    repo.move(original_path, moved_path)
    repo.file_stage_move(original_path, moved_path, offline=True)
    repo.commit("Move the file", local=True)

    output = repo.file_history(moved_path, json=True, offline=True)
    entries = parse_jsonl(output, "fileHistory")

    assert len(entries) >= 2, f"Expected the move and the add, got {entries}"
    assert entries[0]["action"] == "move", (
        f"The newest entry should be the move, got {entries[0]}"
    )
    assert entries[0]["path"] == moved_path, (
        f"The move entry should be at {moved_path}, got {entries[0]}"
    )
    assert entries[0]["fromPath"] == original_path, (
        f"The move entry should report fromPath={original_path!r}, got {entries[0]}"
    )

    # Only a move has a source path to report.
    assert entries[1]["action"] == "add", (
        f"The oldest entry should be the add, got {entries[1]}"
    )
    assert entries[1]["fromPath"] == "", (
        f"The add entry must not report a source path, got {entries[1]}"
    )

    # The listing names both ends of the move, the add only its own path.
    output = repo.file_history(moved_path, offline=True)
    lines = [line.strip() for line in output.splitlines()]
    assert f"V {original_path} -> {moved_path}" in lines, (
        f"File history did not print the move source path, got:\n{output}"
    )
    assert f"A {original_path}" in lines, (
        f"File history did not print the add entry, got:\n{output}"
    )


@pytest.mark.smoke
def test_file_history_of_a_file_a_merge_brings_in_shows_the_merged_branch(
    new_lore_repo,
):
    """A file another branch added and `lore branch merge` brings in has its history on that
    branch: the revision that added it, and not the merge revision, which records the file as
    merged. A revision committed on the merge revision keeps that history."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Base", {"base.txt": "base\n"}, offline=True)
    repo.branch_create("feature", offline=True)
    repo.write_commit_push("Add a file", {"feature.txt": "feature\n"}, offline=True)
    added = repo.branch_info("feature").local_latest
    repo.write_commit_push("Edit the file", {"feature.txt": "edited\n"}, offline=True)
    edited = repo.branch_info("feature").local_latest
    repo.branch_switch("main", offline=True)
    repo.write_commit_push("Change main", {"base.txt": "main\n"}, offline=True)
    repo.branch_merge("feature", message="Merge the feature", offline=True)

    expected = [(edited, "keep"), (added, "add")]
    entries = parse_jsonl(
        repo.file_history("feature.txt", json=True, offline=True), "fileHistory"
    )
    assert [(entry["revision"], entry["action"]) for entry in entries] == expected, (
        entries
    )
    repo.write_commit_push("Change main again", {"base.txt": "next\n"}, offline=True)
    entries = parse_jsonl(
        repo.file_history("feature.txt", json=True, offline=True), "fileHistory"
    )
    assert [(entry["revision"], entry["action"]) for entry in entries] == expected, (
        entries
    )


@pytest.mark.smoke
def test_file_history_of_a_file_a_cherry_pick_adds_starts_at_the_cherry_pick(
    new_lore_repo,
):
    """A file `lore revision cherry-pick` adds has no history before the revision it commits,
    though the revision records the add as merged: its history is that revision's add."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Base", {"base.txt": "base\n"}, offline=True)
    repo.branch_create("feature", offline=True)
    repo.write_commit_push("Add a file", {"picked.txt": "picked\n"}, offline=True)
    picked = repo.branch_info("feature").local_latest
    repo.branch_switch("main", offline=True)
    repo.revision_cherry_pick(picked, message="Pick the file", offline=True)
    revision = repo.branch_info("main").local_latest
    assert revision != picked

    entries = parse_jsonl(
        repo.file_history("picked.txt", json=True, offline=True), "fileHistory"
    )
    assert [(entry["revision"], entry["action"]) for entry in entries] == [
        (revision, "add")
    ], entries


def _delete_a_file_with_history(repo: Lore) -> None:
    """Commits the add, an edit and the deletion of `old.txt`, which frees its node's slot for the
    next file the tree adds, with the history of `old.txt` left in it."""
    repo.write_commit_push("Add old", {"old.txt": "old\n"}, offline=True)
    repo.write_commit_push("Edit old", {"old.txt": "edited\n"}, offline=True)
    repo.remove_file("old.txt")
    repo.stage(["old.txt"], offline=True)
    repo.commit("Delete old", offline=True)


@pytest.mark.smoke
def test_file_history_of_a_merged_file_in_a_reused_slot_shows_its_own_history(
    new_lore_repo,
):
    """A file `lore branch merge` brings in, in a node slot a deleted file freed, has the history of
    the merged branch, and none of the deleted file's, at the merge revision and at a revision
    committed on it."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Base", {"base.txt": "base\n"}, offline=True)
    _delete_a_file_with_history(repo)
    repo.branch_create("feature", offline=True)
    repo.write_commit_push("Add a file", {"feature.txt": "feature\n"}, offline=True)
    added = repo.branch_info("feature").local_latest
    repo.branch_switch("main", offline=True)
    repo.write_commit_push("Change main", {"base.txt": "main\n"}, offline=True)
    repo.branch_merge("feature", message="Merge the feature", offline=True)

    for next_content in ("next\n", None):
        entries = parse_jsonl(
            repo.file_history("feature.txt", json=True, offline=True), "fileHistory"
        )
        assert [(entry["revision"], entry["action"]) for entry in entries] == [
            (added, "add")
        ], entries
        if next_content:
            repo.write_commit_push(
                "Change main again", {"base.txt": next_content}, offline=True
            )


@pytest.mark.smoke
def test_file_history_of_a_cherry_picked_file_in_a_reused_slot_starts_at_the_cherry_pick(
    new_lore_repo,
):
    """A file `lore revision cherry-pick` adds, in a node slot a deleted file freed, has the add of
    the revision it commits as its history, and none of the deleted file's."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Base", {"base.txt": "base\n"}, offline=True)
    repo.branch_create("feature", offline=True)
    repo.write_commit_push("Add a file", {"picked.txt": "picked\n"}, offline=True)
    picked = repo.branch_info("feature").local_latest
    repo.branch_switch("main", offline=True)
    _delete_a_file_with_history(repo)
    repo.revision_cherry_pick(picked, message="Pick the file", offline=True)
    revision = repo.branch_info("main").local_latest

    entries = parse_jsonl(
        repo.file_history("picked.txt", json=True, offline=True), "fileHistory"
    )
    assert [(entry["revision"], entry["action"]) for entry in entries] == [
        (revision, "add")
    ], entries


def _bring_in_a_file_the_remote_adds(remote: Lore, local: Lore) -> tuple[str, str]:
    """Has `remote` add `Dir/x.txt` while `local` adds `Dir/y.txt`, syncs `local`, whose merge of
    the divergent history brings `Dir/x.txt` in, then has `remote` edit `Dir/x.txt`. Answers the
    revisions of the add and of the edit."""
    remote.write_commit_push("Add x", {"Dir/x.txt": "x\n"})
    added = remote.branch_info("main").local_latest
    local.write_commit_push("Add y", {"Dir/y.txt": "y\n"}, offline=True)
    local.sync()
    remote.write_commit_push("Edit x", {"Dir/x.txt": "edited\n"})
    return added, remote.branch_info("main").local_latest


def _file_history(repo: Lore, path: str) -> list[tuple[str, str]]:
    """The revision and action of each entry of the history of `path`."""
    entries = parse_jsonl(repo.file_history(path, json=True), "fileHistory")
    return [(entry["revision"], entry["action"]) for entry in entries]


@pytest.mark.smoke
def test_file_history_of_a_merged_file_moved_on_the_local_side_holds_the_remote_edit(
    new_lore_repo,
):
    """A file the remote side added and edited, which a sync's merge of divergent history brought
    into the local tree, and which the local side moved before the next sync, has the remote side's
    edit in its history once that sync merges it, between the merge's move and the add, and so has
    the path it left."""
    remote: Lore = new_lore_repo()
    remote.write_commit_push("Base", {"Dir/a.txt": "a\n", "Top.txt": "top\n"})
    local = remote.clone()
    added, edited = _bring_in_a_file_the_remote_adds(remote, local)
    local.move("Dir/x.txt", "Dir/z.txt")
    local.stage_move("Dir/x.txt", "Dir/z.txt", offline=True)
    local.commit("Move x", offline=True)
    local.sync()
    merge = local.branch_info("main").local_latest

    history = [(merge, "move"), (edited, "keep"), (added, "add")]
    assert _file_history(local, "Dir/z.txt") == history
    assert _file_history(local, "Dir/x.txt") == history


@pytest.mark.smoke
def test_a_merge_records_the_remote_edit_on_the_moved_file_and_not_on_a_file_at_its_old_path_in_another_case(
    new_lore_repo,
):
    """Where the local side moved a file a sync's merge of divergent history brought in, and during
    the next sync's merge, stopped on a conflict, writes another file at the path the file left
    spelled in another case, the commit of the merge records the remote side's edit on the moved
    file, and none on the other file."""
    remote: Lore = new_lore_repo()
    remote.write_commit_push("Base", {"Dir/a.txt": "a\n", "Top.txt": "top\n"})
    local = remote.clone()
    added, edited = _bring_in_a_file_the_remote_adds(remote, local)
    remote.write_commit_push("Edit top", {"Top.txt": "remote\n"})
    local.move("Dir/x.txt", "Dir/z.txt")
    local.stage_move("Dir/x.txt", "Dir/z.txt", offline=True)
    local.write_commit_push("Move x", {"Top.txt": "local\n"}, offline=True)
    local.sync()
    with local.open_file("Top.txt") as top:
        assert "<<<<<<<" in top.read(), "the sync stops on the conflict on Top.txt"
    local.write_files({"Dir/X.txt": "another file\n", "Top.txt": "merged\n"})
    local.stage("Dir/X.txt", offline=True)
    local.branch_merge_resolve("Top.txt", offline=True)
    local.commit("Merge", offline=True)
    merge = local.branch_info("main").local_latest

    assert _file_history(local, "Dir/z.txt") == [(edited, "keep"), (added, "add")]
    assert [revision for revision, _ in _file_history(local, "Dir/X.txt")] == [merge]
