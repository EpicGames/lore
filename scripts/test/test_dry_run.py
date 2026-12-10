# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import os
import re

import pytest

from lore import Lore


def _repository_state(repo: Lore) -> dict[str, list[str]]:
    """The lines the commands that report the repository's state print, which a dry run must
    leave as it found them. Sorted, since `branch list` prints branches in no fixed order."""
    return {
        " ".join(command): sorted(
            repo.run(command, offline=True, no_pager=True).splitlines()
        )
        for command in (
            ["branch", "list"],
            ["branch", "info"],
            ["history"],
            ["status"],
            ["file", "dependency", "list", os.path.join(repo.path, "a.txt")],
        )
    }


def _stage_changes(repo: Lore):
    repo.write_files({"a.txt": b"staged\n", "c.txt": b"staged\n"})
    repo.stage(["a.txt", "c.txt"], offline=True)


DRY_RUN_COMMANDS = {
    "branch create": (None, ["branch", "create", "dry-run"]),
    "branch reset": (None, ["branch", "reset", "@1"]),
    "branch archive": (None, ["branch", "archive", "other"]),
    "revision amend": (None, ["revision", "amend", "Amended"]),
    "unstage": (_stage_changes, ["unstage", "a.txt"]),
    "file dependency add": (
        _stage_changes,
        ["file", "dependency", "add", "a.txt", "c.txt"],
    ),
}


@pytest.mark.smoke
@pytest.mark.parametrize("command", DRY_RUN_COMMANDS)
def test_dry_run_leaves_the_repository_state(new_lore_repo, command):
    """A command run with `--dry-run` changes nothing the repository reports, where the same
    command run without it does."""
    repo: Lore = new_lore_repo("DryRun")
    repo.write_commit_push("First", {"a.txt": b"first\n"}, offline=True)
    repo.write_commit_push("Second", {"a.txt": b"second\n"}, offline=True)
    repo.branch_create("other", offline=True)
    repo.write_commit_push("Other", {"b.txt": b"other\n"}, offline=True)
    repo.branch_switch("main", offline=True)

    setup, args = DRY_RUN_COMMANDS[command]
    if setup:
        setup(repo)
    args = [
        os.path.join(repo.path, arg) if arg.endswith(".txt") else arg for arg in args
    ]

    before = _repository_state(repo)
    repo.run(args, dry_run=True, offline=True)
    assert _repository_state(repo) == before, (
        f"`{command} --dry-run` changed the repository state"
    )

    repo.run(args, offline=True)
    assert _repository_state(repo) != before, f"`{command}` had nothing to change"


def _remote_branches(repo: Lore) -> list[str]:
    return sorted(repo.run(["branch", "list"], remote=True, no_pager=True).splitlines())


def _committed_repository(new_lore_repo) -> Lore:
    repo: Lore = new_lore_repo("DryRunRemote")
    repo.write_commit_push("First", {"a.txt": b"first\n"})
    return repo


@pytest.mark.smoke
def test_dry_run_branch_create_force_keeps_the_remote_branch(new_lore_repo):
    """`branch create --force --dry-run` of an existing branch reports the branch it would
    create and leaves the existing one on the remote."""
    repo = _committed_repository(new_lore_repo)
    repo.branch_create("feature")
    repo.write_commit_push("Feature", {"b.txt": b"feature\n"})
    repo.branch_switch("main")
    branches = _remote_branches(repo)

    output = repo.branch_create("feature", force=True, dry_run=True)

    assert "Would create branch feature" in output, output
    assert _remote_branches(repo) == branches, "a dry run deleted the remote branch"


@pytest.mark.smoke
def test_dry_run_branch_archive_keeps_the_remote_branch(new_lore_repo):
    """`branch archive --dry-run` of a pushed branch reports where it would archive the branch
    and leaves it on the remote, where `branch archive` archives it there."""
    repo = _committed_repository(new_lore_repo)
    repo.branch_create("feature")
    repo.write_commit_push("Feature", {"b.txt": b"feature\n"})
    repo.branch_switch("main")
    branches = _remote_branches(repo)

    output = repo.branch_archive("feature", dry_run=True)

    assert "Would archive branch feature locally and on the remote" in output, output
    assert _remote_branches(repo) == branches, "a dry run archived the remote branch"

    repo.branch_archive("feature")
    assert _remote_branches(repo) != branches


@pytest.mark.smoke
def test_dry_run_branch_archive_of_a_branch_only_the_remote_holds(new_lore_repo):
    """`branch archive --dry-run` of a branch archived locally and live on the remote reports it
    would archive the branch on the remote and leaves it there, where `branch archive` archives
    it there."""
    repo = _committed_repository(new_lore_repo)
    repo.branch_create("feature")
    repo.write_commit_push("Feature", {"b.txt": b"feature\n"})
    repo.branch_switch("main")
    repo.branch_archive("feature", local=True)
    branches = _remote_branches(repo)

    output = repo.branch_archive("feature", dry_run=True)

    assert "Would archive branch feature on the remote" in output, output
    assert _remote_branches(repo) == branches, "a dry run archived the remote branch"

    repo.branch_archive("feature")
    assert _remote_branches(repo) != branches


@pytest.mark.smoke
def test_dry_run_layer_add_creates_no_remote_branch(new_lore_repo):
    """`layer add --dry-run` on a branch the layer repository lacks creates no branch there,
    where `layer add` without it does."""
    repo = _committed_repository(new_lore_repo)
    source: Lore = new_lore_repo(repo.name + "_source")
    source.write_commit_push("Source", {"lay/source.txt": b"source\n"})
    repo.branch_create("feature")
    repo.write_commit_push("Feature", {"b.txt": b"feature\n"})
    branches = _remote_branches(source)

    repo.layer_add("lay", source, "lay/", dry_run=True)
    assert _remote_branches(source) == branches, "a dry run created the layer branch"

    repo.layer_add("lay", source, "lay/")
    assert _remote_branches(source) != branches


@pytest.mark.smoke
@pytest.mark.parametrize("scope", ["branch", "repository"])
def test_dry_run_metadata_set_changes_no_remote_metadata(new_lore_repo, scope):
    """`metadata set --dry-run` stores no value on the remote, where `metadata set` does."""
    repo = _committed_repository(new_lore_repo)
    set_metadata = getattr(repo, f"{scope}_metadata_set")
    get_metadata = getattr(repo, f"{scope}_metadata_get")

    set_metadata(["probe", "dry-run"], dry_run=True)
    assert "dry-run" not in get_metadata("probe", check=False)

    set_metadata(["probe", "real"])
    assert "real" in get_metadata("probe")


@pytest.mark.smoke
def test_dry_run_merge_into_pushes_nothing(new_lore_repo):
    """`branch merge into --dry-run` leaves the target branch on the remote where it was,
    where `branch merge into` moves it."""
    repo = _committed_repository(new_lore_repo)
    repo.branch_create("feature")
    repo.write_commit_push("Feature", {"b.txt": b"feature\n"})

    def remote_latest() -> list[str]:
        info = repo.run(["branch", "info", "main"], no_pager=True)
        return [line for line in info.splitlines() if "Remote Latest" in line]

    latest = remote_latest()

    repo.branch_merge_into("main", "Merge feature", dry_run=True)
    assert remote_latest() == latest, "a dry run moved the target branch on the remote"

    repo.branch_merge_into("main", "Merge feature")
    assert remote_latest() != latest


@pytest.mark.smoke
@pytest.mark.parametrize("purge", [False, True])
def test_dry_run_reset_reports_what_it_would_reset(new_lore_repo, purge):
    """`reset --dry-run` reports what it would reset and delete, where `reset` reports what it
    reset and deleted."""
    repo = _committed_repository(new_lore_repo)
    repo.write_files({"a.txt": b"changed\n", "new.txt": b"new\n"})
    paths = "." if purge else "a.txt"
    deleted = 1 if purge else 0

    output = repo.reset(paths, purge=purge, dry_run=True)
    assert (
        f"Would reset 1 (0 directories, 1 files), would delete {deleted} "
        f"(0 directories, {deleted} files)"
    ) in output, output
    assert "Resetting" not in output, output

    output = repo.reset(paths, purge=purge)
    assert (
        f"Reset 1 (0 directories, 1 files), deleted {deleted} "
        f"(0 directories, {deleted} files)"
    ) in output, output
    assert "Would" not in output, output


@pytest.mark.smoke
def test_dry_run_reset_of_nothing_reports_it_would_reset_nothing(new_lore_repo):
    """`reset --dry-run` of an unchanged file reports that no file would be reset, where
    `reset` reports that no file was reset."""
    repo = _committed_repository(new_lore_repo)

    assert "No files would be reset" in repo.reset("a.txt", dry_run=True)
    assert "No files reset" in repo.reset("a.txt")


@pytest.mark.smoke
def test_dry_run_push_reports_the_revision_it_would_push(new_lore_repo):
    """`push --dry-run` reports the revision it would push, where `push` reports the revision
    it pushed."""
    repo = _committed_repository(new_lore_repo)
    repo.write_files({"a.txt": b"second\n"})
    repo.stage("a.txt")
    repo.commit("Second")

    output = repo.push(dry_run=True)
    assert re.search(
        r"^Would push revision 2 -> \S+ to branch main$", output, re.MULTILINE
    ), output
    assert "Pushed revision" not in output, output
    assert "pushing all revisions" not in output, output
    assert not re.search(r"^Pushing ", output, re.MULTILINE), output

    output = repo.push()
    assert re.search(
        r"^Pushed revision 2 -> \S+ to branch main$", output, re.MULTILINE
    ), output


@pytest.mark.smoke
def test_dry_run_push_of_a_new_branch_reports_the_branch_it_would_create(new_lore_repo):
    """`push --dry-run` of a branch the remote lacks reports the branch it would create there,
    where `push` reports the branch it creates."""
    repo = _committed_repository(new_lore_repo)
    repo.branch_create("feature", offline=True)
    repo.write_files({"b.txt": b"feature\n"})
    repo.stage("b.txt")
    repo.commit("Feature")

    output = repo.push(dry_run=True)
    assert re.search(r"^Would create branch feature at \S+$", output, re.MULTILINE), (
        output
    )
    assert "Creating branch" not in output, output
    assert "Would push 1 fragment(s)" in output, output
    assert not re.search(r"^Pushing ", output, re.MULTILINE), output

    output = repo.push()
    assert re.search(r"^Creating branch feature at \S+$", output, re.MULTILINE), output


@pytest.mark.smoke
def test_dry_run_repository_verify_marks_the_output_as_a_dry_run(new_lore_repo):
    """`repository verify --dry-run` marks its output as a dry run, where `repository verify`
    reports the verification alone."""
    repo = _committed_repository(new_lore_repo)

    output = repo.repository_verify(dry_run=True)
    assert "Verified repository state integrity (dry-run)" in output, output

    output = repo.repository_verify()
    assert "Verified repository state integrity" in output, output
    assert "dry-run" not in output, output


@pytest.mark.smoke
def test_dry_run_link_add_update_and_remove_report_what_they_would_do(new_lore_repo):
    """`link add`, `link update` and `link remove` with `--dry-run` report the change they would
    make and list no staged change, where the real commands report the change they staged."""
    repo = _committed_repository(new_lore_repo)
    source: Lore = new_lore_repo(repo.name + "_source")
    source.write_commit_push("Source", {"lib/source.txt": b"source\n"})

    output = repo.link_add("vendor", source.get_id(), "lib", dry_run=True)
    assert re.search(r"^Would clone repository ", output, re.MULTILINE), output
    assert "Would add link at vendor/" in output, output
    assert not re.search(r"^A ", output, re.MULTILINE), output
    assert "staged" not in output, output
    assert "Cloned" not in output, output

    output = repo.link_add("vendor", source.get_id(), "lib")
    assert "Added link and staged for commit" in output, output
    assert re.search(r"^A vendor/$", output, re.MULTILINE), output
    repo.commit("Link")
    source.write_commit_push("Update", {"lib/source.txt": b"update\n"})

    output = repo.link_update("vendor", dry_run=True)
    assert "Would update link at vendor/" in output, output
    assert not re.search(r"^M ", output, re.MULTILINE), output

    output = repo.link_remove("vendor", dry_run=True)
    assert "Would remove link at vendor/" in output, output
    assert "staged" not in output, output

    output = repo.link_remove("vendor")
    assert "Removed link and staged for commit" in output, output


@pytest.mark.smoke
def test_dry_run_layer_add_and_remove_report_what_they_would_do(new_lore_repo):
    """`layer add --dry-run` and `layer remove --dry-run` report the layer they would add or
    remove, where `layer add` and `layer remove` report the layer added or removed."""
    repo = _committed_repository(new_lore_repo)
    source: Lore = new_lore_repo(repo.name + "_source")
    source.write_commit_push("Source", {"lay/source.txt": b"source\n"})

    output = repo.layer_add("lay", source, "lay/", dry_run=True)
    assert re.search(r"^Would add layer at \S+$", output, re.MULTILINE), output
    assert "successfully" not in output, output

    output = repo.layer_add("lay", source, "lay/")
    assert "Layer added successfully" in output, output

    output = repo.layer_remove("lay", dry_run=True)
    assert re.search(
        r"^Would remove layer at \S+ \(1 files, \d+ directories\)$",
        output,
        re.MULTILINE,
    ), output
    assert "successfully" not in output, output

    output = repo.layer_remove("lay")
    assert re.search(
        r"^Removed layer at \S+ \(1 files, \d+ directories\)$", output, re.MULTILINE
    ), output
    assert "Layer removed successfully" in output, output
