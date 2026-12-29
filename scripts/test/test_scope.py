# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""The `lore scope` commands, and the scope `lore branch create` and `lore branch info` report."""

import uuid

import pytest
from error_types import INVALID_ARGUMENTS
from error_types import NOT_FOUND
from error_types import LoreException
from lore_parsers import parse_jsonl

from lore import Lore


def scope_event(output: str, tag: str) -> dict:
    """The data of the one `tag` event of `output`, a command's JSON output."""
    events = parse_jsonl(output, tag)
    assert len(events) == 1, f"expected one {tag} event in {output}"
    return events[0]


def branch_scope(output: str) -> dict:
    """The scope a branch create or a branch info reports in `output`, its JSON output."""
    return scope_event(output, "branchScope")


def refused_with(command) -> int:
    """The exit status of `command`, which must fail."""
    with pytest.raises(LoreException) as refused:
        command()
    return refused.value.returncode


def committed_repo(new_lore_repo) -> Lore:
    """A repository whose `main` holds one pushed revision."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("First", {"a.txt": b"first\n"})
    return repo


@pytest.mark.smoke
def test_scope_lifecycle_round_trip(new_lore_repo):
    """A scope is created, looked up by name and by id, renamed, archived, and restored by a
    create of its id, and `lore scope info` shows each change: a new name, an archived scope
    found by id only, and the name it is restored under, with its creator and creation time.
    Each write reports the scope it leaves, and the create names a creator and a creation time.
    A repeat of the restoring create answers the scope."""
    repo: Lore = new_lore_repo()

    created = scope_event(repo.scope_create("release", json=True), "scopeCreate")
    scope_id = created["id"]
    assert (created["name"], created["archived"]) == ("release", False)
    assert created["creator"] and created["created"] > 0
    assert scope_event(repo.scope_info("release", json=True), "scopeInfo") == created
    assert scope_event(repo.scope_info(scope_id, json=True), "scopeInfo") == created

    renamed = scope_event(repo.scope_rename(scope_id, "release-2", json=True), "scopeRename")
    assert renamed == {**created, "name": "release-2"}
    assert scope_event(repo.scope_info(scope_id, json=True), "scopeInfo") == renamed
    assert refused_with(lambda: repo.scope_info("release")) == NOT_FOUND

    archived = scope_event(repo.scope_archive(scope_id, json=True), "scopeArchive")
    assert archived == {**created, "name": "", "archived": True}
    assert scope_event(repo.scope_info(scope_id, json=True), "scopeInfo") == archived
    assert refused_with(lambda: repo.scope_info("release-2")) == NOT_FOUND

    repo.scope_create("release-3", id=scope_id)
    restored = scope_event(repo.scope_info("release-3", json=True), "scopeInfo")
    assert restored == {**created, "name": "release-3"}
    again = scope_event(repo.scope_create("release-3", id=scope_id, json=True), "scopeCreate")
    assert again == restored


@pytest.mark.smoke
def test_scope_writes_in_a_dry_run_report_what_they_would_do(new_lore_repo):
    """A dry run of `lore scope create`, `rename` and `archive` prints the write it would make,
    and the remote keeps its scopes as they were."""
    repo: Lore = new_lore_repo()
    release = scope_event(repo.scope_create("release", json=True), "scopeCreate")
    scope_id = release["id"]

    assert "Would create scope staging" in repo.scope_create("staging", dry_run=True)
    renamed = repo.scope_rename(scope_id, "release-2", dry_run=True)
    assert f"Would rename scope {scope_id} to release-2" in renamed
    assert f"Would archive scope {scope_id}" in repo.scope_archive(scope_id, dry_run=True)

    assert refused_with(lambda: repo.scope_info("staging")) == NOT_FOUND
    assert scope_event(repo.scope_info(scope_id, json=True), "scopeInfo") == release


@pytest.mark.smoke
def test_scope_create_default_is_refused(new_lore_repo):
    """The name `default` is reserved in any case, and a create of it fails as invalid
    arguments."""
    repo: Lore = new_lore_repo()

    for name in ["default", "Default"]:
        assert refused_with(lambda: repo.scope_create(name)) == INVALID_ARGUMENTS


@pytest.mark.smoke
def test_the_default_scope_takes_no_lifecycle_write(new_lore_repo):
    """The default scope takes no rename, no archive and no purge of its id, and no create of
    its id."""
    repo: Lore = new_lore_repo()
    default = scope_event(repo.scope_info("default", json=True), "scopeInfo")

    for refused in [
        lambda: repo.scope_rename(default["id"], "renamed"),
        lambda: repo.scope_archive(default["id"]),
        lambda: repo.scope_purge(default["id"]),
        lambda: repo.scope_create("restored", id=default["id"]),
    ]:
        assert refused_with(refused) == INVALID_ARGUMENTS


@pytest.mark.smoke
def test_branch_create_prints_the_scope_it_inherits(new_lore_repo):
    """A branch created without `--scope` reports the scope it inherits from its parent, and so
    does `lore branch info` until the branch is pushed."""
    repo = committed_repo(new_lore_repo)
    default = scope_event(repo.scope_info("default", json=True), "scopeInfo")

    reported = branch_scope(repo.branch_create("feature", json=True))

    inherited = (default["id"], "default", True)
    assert (reported["scope"], reported["name"], reported["inherited"]) == inherited
    shown = branch_scope(repo.branch_info(json=True))
    assert (shown["scope"], shown["name"], shown["inherited"]) == inherited


@pytest.mark.smoke
def test_branch_create_with_scope_and_its_children(new_lore_repo):
    """`--scope` puts a branch in the named scope, which `lore branch info` shows before and after
    the first push. A child created off it inherits that scope, which the create names online and
    shows by its ID alone offline, one created offline and pushed later included, and
    `--scope default` takes a child back to the default scope."""
    repo = committed_repo(new_lore_repo)
    release = scope_event(repo.scope_create("release", json=True), "scopeCreate")
    default = scope_event(repo.scope_info("default", json=True), "scopeInfo")
    named = (release["id"], "release", False)

    def scope_of(output: str) -> tuple:
        reported = branch_scope(output)
        return reported["scope"], reported["name"], reported["inherited"]

    assert scope_of(repo.branch_create("release-line", scope="release", json=True)) == named
    assert scope_of(repo.branch_info(json=True)) == named
    repo.branch_push()
    assert scope_of(repo.branch_info(json=True)) == named

    assert scope_of(repo.branch_create("child", json=True)) == (release["id"], "release", True)
    repo.branch_push()
    assert scope_of(repo.branch_info(json=True)) == named

    repo.branch_switch("release-line")
    assert scope_of(repo.branch_create("offline-child", json=True, offline=True)) == (release["id"], "", True)
    repo.branch_push()
    assert scope_of(repo.branch_info(json=True)) == named

    repo.branch_switch("release-line")
    back = (default["id"], "default", False)
    assert scope_of(repo.branch_create("back", scope="default", json=True)) == back
    repo.branch_push()
    assert scope_of(repo.branch_info(json=True)) == back


@pytest.mark.smoke
def test_a_restore_takes_the_scope_it_names_and_keeps_its_own_otherwise(new_lore_repo):
    """`lore branch create --id` of an archived branch restores it in the scope `--scope` names,
    which `lore branch info` shows once a push restores the branch on the server, and without
    `--scope` the branch keeps its scope."""
    repo = committed_repo(new_lore_repo)
    release = scope_event(repo.scope_create("release", json=True), "scopeCreate")
    branch_id = uuid.uuid4().hex
    repo.branch_create("feature", id=branch_id)
    repo.push()

    def restored(**scope) -> tuple:
        repo.branch_switch("main")
        repo.branch_archive("feature")
        repo.branch_create("feature", id=branch_id, **scope)
        repo.push()
        shown = branch_scope(repo.branch_info(json=True))
        return shown["scope"], shown["name"], shown["inherited"]

    named = (release["id"], "release", False)
    assert restored(scope="release") == named
    assert restored() == named


@pytest.mark.smoke
def test_branch_create_naming_an_archived_scope_is_refused(new_lore_repo):
    """An archived scope named by id fails as invalid arguments, and by its old name as not found,
    before the branch is created. A branch created in a scope archived before its first push is
    refused by that push, which fails as invalid arguments and leaves the server without the
    branch, and reaches the server once the scope is restored."""
    repo = committed_repo(new_lore_repo)
    retired = scope_event(repo.scope_create("retired", json=True), "scopeCreate")
    pending = scope_event(repo.scope_create("pending", json=True), "scopeCreate")
    repo.branch_create("waiting", scope="pending")
    repo.branch_switch("main")
    repo.scope_archive(retired["id"])
    repo.scope_archive(pending["id"])

    assert (
        refused_with(lambda: repo.branch_create("by-id", scope=retired["id"]))
        == INVALID_ARGUMENTS
    )
    assert refused_with(lambda: repo.branch_create("by-name", scope="retired")) == NOT_FOUND
    listing = repo.branch_list()
    assert not listing.has_local_branch("by-id") and not listing.has_local_branch("by-name")

    repo.branch_switch("waiting")
    assert refused_with(repo.branch_push) == INVALID_ARGUMENTS
    assert not repo.branch_list(remote=True).has_remote_branch("waiting")
    repo.scope_create("pending", id=pending["id"])
    repo.branch_push()
    assert repo.branch_list(remote=True).has_remote_branch("waiting")


@pytest.mark.smoke
def test_scope_info_reports_the_live_latest_count(new_lore_repo):
    """`lore scope info` reports the live latest count of a scope from a server with a causal lock
    store, in its text and in its JSON output: a count of 0 for a scope nothing has concluded in."""
    repo: Lore = new_lore_repo()
    release = scope_event(repo.scope_create("release", json=True), "scopeCreate")

    counted = scope_event(repo.scope_info("release", json=True), "scopeLiveLatest")

    assert counted == {"id": release["id"], "count": 0}
    assert "Live latest count: 0" in repo.scope_info("release")


@pytest.mark.smoke
def test_scope_purge_waits_for_its_live_branches_and_leaves_their_restore_refused(new_lore_repo):
    """`lore scope purge` takes a scope's ID and not its name, is refused while a live branch is
    in the scope, which leaves the scope archived, and a dry run purges nothing. Once the branch is
    archived the purge succeeds: the scope is gone, and a push that restores the archived branch
    that names it fails with invalid arguments."""
    repo = committed_repo(new_lore_repo)
    release = scope_event(repo.scope_create("release", json=True), "scopeCreate")
    scope_id = release["id"]
    branch_id = uuid.uuid4().hex
    repo.branch_create("release-line", id=branch_id, scope="release")
    repo.push()
    repo.branch_switch("main")

    assert refused_with(lambda: repo.scope_purge("release")) == INVALID_ARGUMENTS
    assert scope_event(repo.scope_info(scope_id, json=True), "scopeInfo") == release

    assert refused_with(lambda: repo.scope_purge(scope_id)) == INVALID_ARGUMENTS
    archived = scope_event(repo.scope_info(scope_id, json=True), "scopeInfo")
    assert archived == {**release, "name": "", "archived": True}

    repo.branch_archive("release-line")
    assert f"Would purge scope {scope_id}" in repo.scope_purge(scope_id, dry_run=True)
    assert scope_event(repo.scope_info(scope_id, json=True), "scopeInfo") == archived

    purged = scope_event(repo.scope_purge(scope_id, json=True), "scopePurge")
    assert purged["id"] == scope_id
    assert refused_with(lambda: repo.scope_info(scope_id)) == NOT_FOUND

    repo.branch_create("release-line", id=branch_id)
    assert refused_with(repo.push) == INVALID_ARGUMENTS
    assert not repo.branch_list(remote=True).has_remote_branch("release-line")
