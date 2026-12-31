# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""`lore lock` against a server that serves causal locks, and a client of the original lock
service beside it."""

import glob
import hashlib
import logging
import re
import time
from pathlib import Path
from types import SimpleNamespace

import pytest
from error_types import (
    INVALID_ARGUMENTS,
    LOCK_CONTENTION,
    LOCK_NOT_FOUND,
    NOT_AUTHORIZED,
    LoreException,
)
from grpc_probe import call, repository_metadata
from lore_parsers import parse_jsonl, parse_lock_release, split_left_out
from lore_server import (
    _kill_server_by_pid,
    allocate_free_port,
    generate_server_config,
    launch_lore_server,
)
from protobuf_wire import (
    encode_bytes_field,
    encode_string_field,
    field_message,
    field_string,
    parse_fields,
)
from test_utils import unsigned_identity_token, view_file

from lore import Lore

logger = logging.getLogger(__name__)

pytestmark = pytest.mark.xdist_group("lock_causal")

#: The server setting under which Lore Server serves causal locks and says so to clients.
CAUSAL_LOCKS_SETTING = "LORE__ENVIRONMENT__CONFIG__CAUSAL_LOCKS"

LEGACY_LOCK = "/urc.lock.LockService/Lock"
LEGACY_QUERY = "/urc.lock.LockService/Query"


#: The server setting that caps the entries of one acquisition stream.
ENTRY_CAP_SETTING = "LORE__CAUSAL_LOCK_SERVICE__MAX_ACQUIRE_ENTRIES"

#: The server setting that takes each caller's user from its unsigned token.
TRUST_UNSIGNED_SETTING = "LORE__SERVER__TRUST_UNSIGNED_IDENTITY"


def serve_causal_locks(request, tmp_path_factory, lore_server_executable_path, settings):
    """Runs a server that serves causal locks, with the extra `settings`, for the life of the
    generator."""
    shared_port = allocate_free_port()
    ports = {
        "quic": shared_port,
        "grpc": shared_port,
        "http": allocate_free_port(),
        "internal": allocate_free_port(),
    }
    server_root, server_env = generate_server_config(request, tmp_path_factory, ports)
    server_env[CAUSAL_LOCKS_SETTING] = "true"
    server_env.update(settings)
    server_proc, server_log_path, server_log_fd = launch_lore_server(
        server_root, server_env, lore_server_executable_path
    )
    try:
        yield SimpleNamespace(
            remote_url=f"lore://127.0.0.1:{shared_port}/",
            target=f"127.0.0.1:{shared_port}",
        )
    finally:
        _kill_server_by_pid(server_proc.pid, server_log_path, label="causal lock server")
        server_log_fd.close()


@pytest.fixture(scope="module")
def causal_server(request, tmp_path_factory, lore_server_executable_path):
    """A server that serves causal locks."""
    yield from serve_causal_locks(request, tmp_path_factory, lore_server_executable_path, {})


@pytest.fixture(scope="module")
def capped_server(request, tmp_path_factory, lore_server_executable_path):
    """A server that serves causal locks and takes one entry in an acquisition stream."""
    yield from serve_causal_locks(
        request, tmp_path_factory, lore_server_executable_path, {ENTRY_CAP_SETTING: "1"}
    )


@pytest.fixture(scope="module")
def unsigned_identity_server(request, tmp_path_factory, lore_server_executable_path):
    """A server that serves causal locks and records each caller under the identity it sends."""
    yield from serve_causal_locks(
        request, tmp_path_factory, lore_server_executable_path, {TRUST_UNSIGNED_SETTING: "true"}
    )


@pytest.fixture(scope="module")
def original_identity_server(request, tmp_path_factory, lore_server_executable_path):
    """A server that serves the original lock service alone and records each caller under the
    identity it sends."""
    yield from serve_causal_locks(
        request,
        tmp_path_factory,
        lore_server_executable_path,
        {CAUSAL_LOCKS_SETTING: "false", TRUST_UNSIGNED_SETTING: "true"},
    )


@pytest.fixture
def causal_repo(causal_server, new_lore_repo):
    """A repository on the causal lock server whose `.psd` files are unmergeable, with two of them
    pushed on `main`."""

    def _causal_repo() -> Lore:
        repo: Lore = new_lore_repo(remote_url=causal_server.remote_url)
        repo.repository_metadata_set(["unmergeable", "psd"])
        repo.write_commit_push("Art", {"art/a.psd": "a\n", "art/b.psd": "b\n"})
        return repo

    return _causal_repo


def acquired(output: str) -> list[str]:
    """The paths a lock acquisition's JSON output reports acquired."""
    return sorted(event["path"] for event in parse_jsonl(output, "lockFileAcquire"))


def held(repo: Lore, paths: list[str]) -> list[str]:
    """Which of `paths` `lore lock status` reports locked."""
    return sorted(
        event["path"]
        for event in parse_jsonl(repo.lock_status(paths, json=True), "lockFileStatus")
    )


def renewed(output: str) -> dict[str, int]:
    """The expiry a renewal's JSON output reports for each lock it renewed."""
    return {event["path"]: event["expiresAt"] for event in parse_jsonl(output, "lockFileRenew")}


def not_renewed(output: str) -> dict[str, str]:
    """The name of the error code a renewal's JSON output reports for each file whose lock it didn't renew."""
    return {
        event["path"]: event["errorCode"] for event in parse_jsonl(output, "lockFileNotRenewed")
    }


def released_counts(output: str) -> list[int]:
    """The count of each `Released N lock(s)` line of a forced release's text output."""
    return [
        int(match.group(1))
        for line in output.splitlines()
        if (match := re.fullmatch(r"Released (\d+) lock\(s\)", line.strip()))
    ]


def failed_with(command) -> int:
    """The exit status of `command`, which must fail."""
    with pytest.raises(LoreException) as refused:
        command()
    return refused.value.returncode


@pytest.mark.smoke
def test_acquire_status_query_and_release_take_causal_locks(causal_repo):
    """Against a server that serves causal locks, `lore lock acquire` takes each file's lock, and
    `release` releases it. `query` with no `--branch` lists the locks of the current branch's scope,
    with when each expires, and with `--path` the lock on that file, with the same expiry. `status`
    reports the locks of its paths, and a path the revision doesn't hold as ignored."""
    repo = causal_repo()
    paths = ["art/a.psd", "art/b.psd"]

    assert acquired(repo.lock_acquire(paths, json=True)) == paths
    assert held(repo, paths) == paths
    status = repo.lock_status([*paths, "art/missing.psd"], json=True)
    assert [event["path"] for event in parse_jsonl(status, "pathIgnore")] == ["art/missing.psd"]
    listed = parse_jsonl(repo.lock_query(json=True), "lockFileQuery")
    assert sorted(event["path"] for event in listed) == paths
    assert all(event["expiresAt"] > time.time() * 1000 for event in listed)
    locks = repo.lock_query()
    assert all(lock.expires for lock in locks)
    assert repo.lock_query(path="art/a.psd") == [lock for lock in locks if lock.file == "art/a.psd"]

    released = parse_jsonl(repo.lock_release(paths, json=True), "lockFileRelease")
    assert sorted(event["path"] for event in released) == paths
    assert held(repo, paths) == []


@pytest.mark.smoke
@pytest.mark.own_vfs("links a repository, which a virtual clone does not hold")
def test_acquire_through_a_link_edited_before_its_branch_was_created(
    causal_server, causal_repo, new_lore_repo
):
    """On a branch created over an uncommitted edit inside a link, `lore lock acquire` through the
    link takes the edited file's lock on the linked branch."""
    linked = causal_repo()
    parent: Lore = new_lore_repo(remote_url=causal_server.remote_url)
    parent.write_commit_push("Parent", {"parent.txt": "parent\n"})
    parent.link_add("vendor", linked.get_id(), "/")
    parent.commit("Link the art")
    parent.push()
    parent.write_files({"vendor/art/a.psd": "edited\n"})
    parent.stage("vendor/art/a.psd")

    parent.branch_create("feature")

    assert acquired(parent.lock_acquire("vendor/art/a.psd", json=True)) == ["vendor/art/a.psd"]
    assert held(parent, ["vendor/art/a.psd"]) == ["vendor/art/a.psd"]


@pytest.mark.smoke
def test_a_forced_release_ends_with_how_many_locks_it_released(new_lore_repo):
    """A forced release ends its text output with the line `Released N lock(s)`, the count of the
    locks it released, which scripts read. The smoke server leaves `causal_locks` unset, so the
    client chooses the original lock service, which prints the line too."""
    repo: Lore = new_lore_repo()
    paths = ["art/a.psd", "art/b.psd"]
    repo.write_commit_push("Art", {path: f"{path}\n" for path in paths})
    repo.lock_acquire(paths)

    output = repo.run(["lock", "release", *paths], force=True)
    assert released_counts(output) == [len(paths)]


@pytest.mark.smoke
def test_a_forced_release_without_authentication_releases_the_callers_own_locks(causal_repo):
    """Against a causal lock server without authentication, which records every caller as one
    user, a forced release releases the caller's own locks, named by path and as the branch's
    whole set alike."""
    repo = causal_repo()
    repo.lock_acquire(["art/a.psd", "art/b.psd"])

    assert released_counts(repo.run(["lock", "release", "art/a.psd"], force=True)) == [1]
    assert held(repo, ["art/a.psd", "art/b.psd"]) == ["art/b.psd"]
    assert released_counts(repo.run(["lock", "release"], force=True)) == [1]
    assert held(repo, ["art/a.psd", "art/b.psd"]) == []


@pytest.mark.smoke
@pytest.mark.parametrize("force", [False, True], ids=["unforced", "forced"])
@pytest.mark.parametrize("server", ["unsigned_identity_server", "original_identity_server"])
def test_a_release_of_paths_for_a_user_keeps_the_locks_of_others(
    server, force, request, new_lore_repo
):
    """Through either lock service, a release of a user's own locks, named by owner beside the
    paths, releases those the user holds and keeps the lock another user holds. A file without a
    lock isn't listed, and a user who holds none of the locks is told that there is none."""
    repo: Lore = new_lore_repo(remote_url=request.getfixturevalue(server).remote_url)
    repo.repository_metadata_set(["unmergeable", "psd"])
    paths = [f"art/{name}.psd" for name in "abc"]
    repo.write_commit_push("Art", {path: "art\n" for path in paths})
    repo.lock_acquire(paths[0], identity="alice")
    repo.lock_acquire(paths[1], identity="bob")

    output = repo.lock_release(paths, owner="carol", identity="alice", force=force, json=True)
    [release] = parse_jsonl(output, "lockFileReleaseBegin")
    assert (release["count"], bool(release["notFound"])) == (0, True)
    assert held(repo, paths) == paths[:2]

    release = repo.lock_release(paths, owner="alice", identity="alice", force=force)
    assert release.released == paths[:1]
    assert held(repo, paths) == paths[1:2]


@pytest.mark.smoke
def test_a_forced_release_for_another_user_without_authentication_is_refused(
    unsigned_identity_server, new_lore_repo
):
    """Against a causal lock server without authentication, which lets no caller release another
    user's lock, a forced release for another user fails and keeps the lock."""
    repo: Lore = new_lore_repo(remote_url=unsigned_identity_server.remote_url)
    repo.repository_metadata_set(["unmergeable", "psd"])
    repo.write_commit_push("Art", {"art/a.psd": "a\n"})
    repo.lock_acquire("art/a.psd", identity="bob")

    release = lambda: repo.lock_release("art/a.psd", owner="bob", identity="alice", force=True)
    assert failed_with(release) == NOT_AUTHORIZED
    assert held(repo, ["art/a.psd"]) == ["art/a.psd"]


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("server", "own"),
    [("causal_server", []), ("unsigned_identity_server", ["art/a.psd"])],
    ids=["one_user", "unsigned_identities"],
)
def test_a_release_for_the_identity_sent_keeps_the_locks_of_unknown(
    server, own, request, new_lore_repo
):
    """Against a causal lock server without authentication, a release for the identity the caller
    sends keeps the locks recorded for `<unknown>`, which on a server that reads no identity are
    all of them, and a forced release for `<unknown>` releases those."""
    repo: Lore = new_lore_repo(remote_url=request.getfixturevalue(server).remote_url)
    repo.repository_metadata_set(["unmergeable", "psd"])
    paths = ["art/a.psd", "art/b.psd"]
    repo.write_commit_push("Art", {path: "art\n" for path in paths})
    repo.lock_acquire(paths[0], identity="alice")
    repo.lock_acquire(paths[1], identity="<unknown>")
    unknown = [path for path in paths if path not in own]

    assert repo.lock_release(paths, owner="alice", identity="alice").released == own
    assert held(repo, paths) == unknown
    token = unsigned_identity_token("alice")
    release = repo.lock_release(paths, owner="<unknown>", access_token=token, force=True)
    assert release.released == unknown
    assert held(repo, paths) == []


@pytest.mark.own_vfs("links a repository, which a virtual clone does not hold")
@pytest.mark.smoke
@pytest.mark.parametrize("causal", [True, False], ids=["causal", "original"])
def test_a_release_releases_locks_outside_the_view(
    causal, causal_server, new_lore_repo, scratch_dir
):
    """Through either lock service, a release of held locks releases those on a file the view leaves
    out, on one it keeps, and on one below a link it leaves out."""
    remote = {"remote_url": causal_server.remote_url} if causal else {}
    linked: Lore = new_lore_repo(**remote)
    repo: Lore = new_lore_repo(**remote)
    for each in (linked, repo):
        each.repository_metadata_set(["unmergeable", "psd"])
    linked.write_commit_push("Linked", {"c.psd": "c\n"})
    repo.write_commit_push("Art", {"art/a.psd": "a\n", "kept/b.psd": "b\n"})
    repo.link_add("lib", linked.get_id(), "/")
    repo.commit("Link")
    repo.push()
    paths = ["art/a.psd", "kept/b.psd", "lib/c.psd"]
    repo.lock_acquire(paths)
    repo.sync(view=view_file(scratch_dir, "kept", ["/art/", "/lib/"]))
    assert not repo.file_exists("art/a.psd") and not repo.file_exists("lib/c.psd")

    def locked() -> list[str]:
        output = repo.lock_status(paths, json=True, force=True)
        return sorted(event["path"] for event in parse_jsonl(output, "lockFileStatus"))

    assert locked() == paths
    released = parse_jsonl(repo.lock_release(paths, json=True), "lockFileRelease")
    assert sorted(event["path"] for event in released) == paths
    assert locked() == []


@pytest.mark.smoke
@pytest.mark.parametrize("causal", [True, False], ids=["causal", "original"])
def test_a_release_names_the_ignored_files_it_leaves_out(
    causal, causal_repo, new_lore_repo
):
    """Through either lock service, a release names an ignored file the revision doesn't hold and
    releases the held locks on the files named with it, here by a pattern that matches both as a
    shell expands it. Where it leaves out every file, it names them and doesn't say that a lock
    doesn't exist, and where it fails for another file, it names them too."""
    if causal:
        repo = causal_repo()
    else:
        repo: Lore = new_lore_repo()
        repo.write_commit_push("Art", {"art/a.psd": "a\n", "art/b.psd": "b\n"})
    repo.write_commit_push("Ignore", {".loreignore": "*.log\n"})
    repo.write_files({"art/build.log": "built\n"})
    repo.lock_acquire(["art/a.psd", "art/b.psd"])

    matched = sorted(glob.glob("art/*", root_dir=repo.path))
    assert [Path(path).name for path in matched] == ["a.psd", "b.psd", "build.log"]
    release = repo.lock_release(matched)
    assert release.released == ["art/a.psd", "art/b.psd"]
    assert release.left_out == ["art/build.log"]

    output = repo.run(["lock", "release", *matched])
    again = parse_lock_release(output)
    assert (again.released, again.left_out) == ([], ["art/build.log"])
    assert "the other requested files" in output

    output = repo.run(["lock", "release", "art/build.log"])
    assert parse_lock_release(output).left_out == ["art/build.log"]
    assert "does not exist" not in output

    failed = repo.run(["lock", "release", "art/build.log", "art/missing.psd"], check=False)
    lines = failed.splitlines()
    heading = lines.index("Lock not released, as the file is ignored, on files:")
    assert lines[heading + 1] == "art/build.log"


@pytest.mark.smoke
@pytest.mark.parametrize("causal", [True, False], ids=["causal", "original"])
def test_an_acquisition_a_status_and_a_query_name_the_files_they_leave_out(
    causal, causal_server, new_lore_repo, scratch_dir
):
    """Through either lock service, an acquisition, a status and a query by path name each file
    outside the view, and each ignored file the revision doesn't hold, once under a heading for its
    reason, and exit with 0. The acquisition takes the lock on the file named with them alone, and a
    forced one also that on a file outside the view."""
    remote = {"remote_url": causal_server.remote_url} if causal else {}
    repo: Lore = new_lore_repo(**remote)
    repo.repository_metadata_set(["unmergeable", "psd"])
    outside = ["art/a.psd", "art/c.psd"]
    repo.write_commit_push(
        "Art", {path: f"{path}\n" for path in [*outside, "kept/b.psd"]} | {".loreignore": "*.log\n"}
    )
    repo.sync(view=view_file(scratch_dir, "kept", ["/art/"]))
    repo.write_files({"kept/build.log": "built\n"})
    named = [outside[1], "kept/build.log", *outside, "kept/b.psd"]

    def left_out(done: str) -> dict[str, list[str]]:
        return {
            f"Lock not {done}, as the file is ignored, on files:": ["kept/build.log"],
            f"Lock not {done}, as the file is outside your view, on files:": outside,
        }

    def locked() -> list[str]:
        output = repo.lock_status([*outside, "kept/b.psd"], json=True, force=True)
        return sorted(event["path"] for event in parse_jsonl(output, "lockFileStatus"))

    planned = split_left_out(repo.run(["lock", "acquire", *named], dry_run=True))
    assert planned == (left_out("acquired"), ["Lock would be acquired on files:", "kept/b.psd"])
    assert locked() == []

    acquired_with = split_left_out(repo.run(["lock", "acquire", *named]))
    assert acquired_with == (left_out("acquired"), ["Lock acquired on files:", "kept/b.psd"])
    assert locked() == ["kept/b.psd"]
    assert split_left_out(repo.run(["lock", "acquire", *named[:4]])) == (left_out("acquired"), [])

    groups, listed = split_left_out(repo.run(["lock", "status", *named]))
    assert (groups, listed[0], len(listed)) == (left_out("checked"), "Files locked for edit:", 2)
    assert split_left_out(repo.run(["lock", "status", *named[:4]])) == (left_out("checked"), [])

    for heading, files in left_out("checked").items():
        query = repo.run(["lock", "query", "--path", files[0]])
        assert split_left_out(query) == ({heading: files[:1]}, [])

    status = repo.lock_status(named, json=True)
    assert [event["path"] for event in parse_jsonl(status, "filterExclude")] == named[:4]

    forced = split_left_out(repo.run(["lock", "acquire", outside[0]], force=True))
    assert forced == ({}, ["Lock acquired on files:", outside[0]])
    assert locked() == [outside[0], "kept/b.psd"]


@pytest.mark.smoke
def test_a_renewal_extends_the_callers_locks_and_names_the_others(
    unsigned_identity_server, new_lore_repo
):
    """`lore lock renew` gives each lock the branch holds for the caller a later expiry, names a
    file another user holds as not held and then fails, and with no paths renews the caller's locks
    alone."""
    repo: Lore = new_lore_repo(remote_url=unsigned_identity_server.remote_url)
    repo.repository_metadata_set(["unmergeable", "psd"])
    repo.write_commit_push("Art", {f"art/{name}.psd": "art\n" for name in "abc"})
    for name, identity in {"a": "alice", "b": "bob", "c": "<unknown>"}.items():
        repo.lock_acquire(f"art/{name}.psd", identity=identity)

    first = renewed(repo.lock_renew("art/a.psd", identity="alice", json=True))
    paths = ["art/a.psd", "art/b.psd"]
    output = repo.lock_renew(paths, identity="alice", json=True, check=False)
    second = renewed(output)
    assert list(second) == ["art/a.psd"]
    assert second["art/a.psd"] > first["art/a.psd"] > time.time() * 1000
    assert not_renewed(output) == {"art/b.psd": "LockNotFound"}
    assert list(renewed(repo.lock_renew(identity="alice", json=True))) == ["art/a.psd"]
    assert list(renewed(repo.lock_renew(identity="<unknown>", json=True))) == ["art/c.psd"]

    output = repo.lock_renew(paths, identity="alice", check=False).splitlines()
    renewed_at = next(at for at, line in enumerate(output) if line.startswith("art/a.psd until "))
    assert "art/b.psd" in output[renewed_at + 1 :]
    assert failed_with(lambda: repo.lock_renew(paths, identity="alice")) == LOCK_NOT_FOUND


@pytest.mark.smoke
def test_a_renewal_names_the_ignored_files_it_leaves_out(causal_repo):
    """A renewal names an ignored file the revision doesn't hold and renews the held locks on the
    files named with it, here by a pattern that matches both as a shell expands it. Where it leaves
    out every file, it names them, succeeds and doesn't say that there was no lock to renew."""
    repo = causal_repo()
    repo.write_commit_push("Ignore", {".loreignore": "*.log\n"})
    repo.write_files({"art/build.log": "built\n"})
    repo.lock_acquire(["art/a.psd", "art/b.psd"])
    left_out = ["Lock not renewed, as the file is ignored, on files:", "art/build.log"]

    matched = sorted(glob.glob("art/*", root_dir=repo.path))
    assert [Path(path).name for path in matched] == ["a.psd", "b.psd", "build.log"]
    lines = repo.run(["lock", "renew", *matched]).splitlines()
    assert lines[:3] == [*left_out, "Lock renewed on files:"]
    assert [line.partition(" until ")[0] for line in lines[3:]] == ["art/a.psd", "art/b.psd"]

    assert repo.run(["lock", "renew", "art/build.log"]).splitlines() == left_out


@pytest.mark.smoke
def test_a_denial_takes_no_lock_unless_partial(causal_repo):
    """A file another branch of the scope holds is denied for contention: the acquisition fails
    and takes no lock by default, and with `--partial` takes the locks the server grants."""
    repo = causal_repo()
    repo.lock_acquire("art/a.psd")
    other = repo.clone()
    other.branch_create("other")
    other.push()

    assert failed_with(lambda: other.lock_acquire(["art/a.psd", "art/b.psd"])) == LOCK_CONTENTION
    assert held(other, ["art/b.psd"]) == []

    assert (
        failed_with(lambda: other.run(["lock", "acquire", "art/a.psd", "art/b.psd", "--partial"]))
        == LOCK_CONTENTION
    )
    assert held(other, ["art/b.psd"]) == ["art/b.psd"]


#: The `lore_lock_file_not_acquired_reason_t` values the tests read.
REASON_CONTENTION = 1
REASON_CANCELLED = 8


@pytest.mark.smoke
def test_a_file_not_acquired_has_its_reason(causal_repo):
    """Each file an acquisition doesn't take is reported with its reason: the contended file as
    contention, and the file granted beside it as cancelled with its transaction."""
    repo = causal_repo()
    repo.lock_acquire("art/a.psd")
    other = repo.clone()
    other.branch_create("other")
    other.push()

    output = other.run(["lock", "acquire", "art/a.psd", "art/b.psd"], json=True, check=False)
    reasons = {
        event["path"]: event["reason"] for event in parse_jsonl(output, "lockFileNotAcquired")
    }
    assert reasons == {"art/a.psd": REASON_CONTENTION, "art/b.psd": REASON_CANCELLED}
    assert acquired(output) == []


@pytest.mark.smoke
def test_a_file_cancelled_with_its_transaction_is_listed(causal_repo):
    """The text output of an acquisition lists the file it didn't take because its transaction
    was cancelled, beside the denial of the contended file."""
    repo = causal_repo()
    repo.lock_acquire("art/a.psd")
    other = repo.clone()
    other.branch_create("other")
    other.push()

    output = other.run(["lock", "acquire", "art/a.psd", "art/b.psd"], check=False)
    assert any(line.strip().endswith("art/b.psd") for line in output.splitlines())


@pytest.mark.smoke
def test_a_set_past_the_cap_is_acquired_in_parts(capped_server, new_lore_repo):
    """Against a server that takes one entry in an acquisition, `lore lock acquire` of three files
    takes them in parts, one transaction each, and acquires every one."""
    repo: Lore = new_lore_repo(remote_url=capped_server.remote_url)
    repo.repository_metadata_set(["unmergeable", "psd"])
    paths = ["art/a.psd", "art/b.psd", "art/c.psd"]
    repo.write_commit_push("Art", {path: f"{path}\n" for path in paths})

    assert acquired(repo.lock_acquire(paths, json=True)) == paths
    assert held(repo, paths) == paths


def holding_branches(repo: Lore) -> dict[str, str]:
    """The id of the branch that holds the lock of each file `lore lock query` lists, by path."""
    return {
        event["path"]: event["branch"]
        for event in parse_jsonl(repo.lock_query(json=True), "lockFileQuery")
    }


def branch_id(repo: Lore) -> str:
    """The id of the branch `repo` is on."""
    return parse_jsonl(repo.branch_info(json=True), "branchInfo")[0]["id"]


def named_commands(output: str) -> list[str]:
    """The lock commands the warnings of `output` name, one a line."""
    return [
        line.strip() for line in output.splitlines() if line.strip().startswith("lore lock acquire")
    ]


@pytest.mark.smoke
def test_locks_move_to_the_branch_their_edits_went_to(causal_repo):
    """A branch create that carries an edit names the edited file whose lock the branch it leaves
    holds, and moves nothing. `lore lock acquire --from` then moves that lock, and with no paths
    every other lock the branch holds, taking no new one, and a switch back names the lock the same
    way. A path the source branch holds no lock on is acquired."""
    repo = causal_repo()
    repo.write_commit_push("More art", {"art/c.psd": "c\n"})
    main = branch_id(repo)
    repo.lock_acquire(["art/a.psd", "art/b.psd"])
    repo.write_files({"art/a.psd": "edited\n"})
    repo.dirty("art/a.psd")

    created = repo.branch_create("feature")
    assert named_commands(created) == ["lore lock acquire --from main art/a.psd"]
    assert holding_branches(repo) == {"art/a.psd": main, "art/b.psd": main}
    repo.push()
    feature = branch_id(repo)

    moved = repo.run(["lock", "acquire", "--from", "main", "art/a.psd"], json=True)
    assert acquired(moved) == ["art/a.psd"]
    assert holding_branches(repo) == {"art/a.psd": feature, "art/b.psd": main}
    moved = repo.run(["lock", "acquire", "--from", "main"], json=True)
    assert acquired(moved) == ["art/b.psd"]
    assert holding_branches(repo) == {"art/a.psd": feature, "art/b.psd": feature}
    taken = repo.run(["lock", "acquire", "--from", "main", "art/c.psd"], json=True)
    assert acquired(taken) == ["art/c.psd"]
    assert holding_branches(repo)["art/c.psd"] == feature

    switched = repo.branch_switch("main")
    assert named_commands(switched) == ["lore lock acquire --from feature art/a.psd"]


@pytest.mark.smoke
def test_a_move_names_a_file_outside_the_view_and_leaves_its_lock(causal_repo, scratch_dir):
    """An acquisition that moves the locks on named files names one outside the view, whose lock
    stays on the branch that holds it, and moves the other's."""
    repo = causal_repo()
    repo.write_commit_push("Kept", {"kept/c.psd": "c\n"})
    main = branch_id(repo)
    repo.lock_acquire(["art/a.psd", "kept/c.psd"])
    repo.branch_create("feature")
    repo.push()
    repo.sync(view=view_file(scratch_dir, "kept", ["/art/"]))

    moved = repo.run(["lock", "acquire", "--from", "main", "art/a.psd", "kept/c.psd"])

    heading = "Lock not acquired, as the file is outside your view, on files:"
    assert split_left_out(moved)[0] == {heading: ["art/a.psd"]}
    assert holding_branches(repo) == {"art/a.psd": main, "kept/c.psd": branch_id(repo)}


@pytest.mark.smoke
def test_a_denial_for_the_callers_own_lock_names_the_command_that_moves_it(causal_repo):
    """An acquisition of a file the caller holds on another branch of the scope is contention, and
    its message names the command that moves the lock."""
    repo = causal_repo()
    repo.lock_acquire(["art/a.psd"])
    repo.branch_create("feature")
    repo.push()

    with pytest.raises(LoreException) as refused:
        repo.lock_acquire(["art/a.psd"])
    assert refused.value.returncode == LOCK_CONTENTION
    lines = [line.partition("to move it:")[2] for line in str(refused.value).splitlines()]
    assert named_commands("\n".join(lines)) == ["lore lock acquire --from main art/a.psd"]


@pytest.mark.smoke
def test_a_lock_in_a_linked_repository_moves_with_its_edit(causal_server, new_lore_repo):
    """A branch switch that carries an edit below a link names the linked file whose lock the branch
    it leaves holds, and `lore lock acquire --from` moves that lock in the linked repository."""
    linked: Lore = new_lore_repo(remote_url=causal_server.remote_url)
    linked.repository_metadata_set(["unmergeable", "psd"])
    linked.write_commit_push("Art", {"lib/x.psd": "x\n"})
    repo: Lore = new_lore_repo(remote_url=causal_server.remote_url)
    repo.link_add("vendor", linked.get_id(), "lib")
    repo.commit("Link the library")
    repo.push()
    repo.branch_create("feature")
    repo.push()
    repo.branch_switch("main")
    repo.lock_acquire(["vendor/x.psd"])
    repo.write_files({"vendor/x.psd": "edited\n"})
    repo.dirty("vendor/x.psd")

    switched = repo.branch_switch("feature")
    assert named_commands(switched) == ["lore lock acquire --from main vendor/x.psd"]
    moved = repo.run(["lock", "acquire", "--from", "main", "vendor/x.psd"], json=True)
    assert acquired(moved) == ["vendor/x.psd"]
    assert named_commands(repo.branch_switch("main")) == [
        "lore lock acquire --from feature vendor/x.psd"
    ]


@pytest.mark.smoke
def test_no_lock_moves_to_another_scope(causal_repo):
    """A create that carries an edit into another scope names the command that takes the file's lock
    there, and a move from the branch it leaves is refused and leaves the lock where it is."""
    repo = causal_repo()
    main = branch_id(repo)
    repo.lock_acquire("art/a.psd")
    repo.write_files({"art/a.psd": "edited\n"})
    repo.dirty("art/a.psd")
    repo.scope_create("isolated")

    created = repo.branch_create("apart", scope="isolated")
    assert named_commands(created) == ["lore lock acquire art/a.psd"]
    repo.push()
    status = failed_with(lambda: repo.run(["lock", "acquire", "--from", "main", "art/a.psd"]))
    assert status == INVALID_ARGUMENTS
    repo.branch_switch("main")
    assert holding_branches(repo) == {"art/a.psd": main}


@pytest.mark.smoke
def test_a_move_the_server_does_not_check_checks_the_scope(causal_server, new_lore_repo, causal_repo):
    """A move from a branch in another scope is refused, as one the server refuses, where it opens no
    acquisition: where that branch holds no lock, where it holds a lock on a file the revision lacks,
    alone or beside others, each reported not acquired, where a named path isn't in the revision, and
    in a dry run. So is one that reaches only a linked repository, and one from a branch that isn't
    pushed. A move from a branch in the same scope that holds no lock succeeds, also between a branch
    that isn't pushed and the one it was created from."""
    repo = causal_repo()
    repo.branch_create("empty")
    repo.push()
    repo.scope_create("isolated")
    repo.branch_create("apart", scope="isolated")
    repo.push()

    def move(source: str, *paths: str, **options) -> str:
        return repo.run(["lock", "acquire", "--from", source, *paths], json=True, **options)

    def refused(source: str, *paths: str, **options) -> bool:
        return failed_with(lambda: move(source, *paths, **options)) == INVALID_ARGUMENTS

    assert refused("empty")
    repo.branch_create("child")
    assert acquired(move("apart")) == []
    assert refused("empty")
    repo.branch_switch("main")
    assert refused("child", "art/a.psd")
    linked: Lore = new_lore_repo(remote_url=causal_server.remote_url)
    linked.repository_metadata_set(["unmergeable", "psd"])
    linked.write_commit_push("Art", {"x.psd": "x\n"})
    repo.link_add("vendor", linked.get_id(), "/")
    repo.commit("Link the art")
    repo.push()
    assert refused("apart", "vendor/x.psd")
    assert refused("apart", "vendor/x.psd", "art/a.psd")
    assert refused("apart", "art/a.psd", "vendor/x.psd")
    assert held(repo, ["art/a.psd", "vendor/x.psd"]) == []
    repo.branch_create("sibling")
    repo.branch_switch("main")
    assert acquired(move("sibling", "art/b.psd")) == ["art/b.psd"]
    repo.lock_release("art/b.psd")
    repo.branch_switch("empty")
    assert refused("apart")
    assert acquired(move("main")) == []

    repo.branch_switch("main")
    repo.write_commit_push("Later art", {"art/later.psd": "later\n"})
    main = branch_id(repo)
    repo.lock_acquire("art/later.psd")
    repo.branch_switch("apart")
    assert refused("main")
    assert refused("main", "art/later.psd")
    repo.branch_switch("main")
    repo.lock_acquire("art/a.psd")
    repo.branch_switch("apart")
    assert refused("main", dry_run=True)
    output = move("main", check=False)
    assert parse_jsonl(output, "complete")[0]["status"] == INVALID_ARGUMENTS
    assert len(parse_jsonl(output, "lockFileNotAcquired")) == 2
    repo.branch_switch("main")
    assert holding_branches(repo) == {"art/a.psd": main, "art/later.psd": main}


def legacy_resource(branch: bytes, description: str) -> bytes:
    """A `urc.lock.Resource` of `description` on `branch`, with a 32-byte hash of `description`, which
    the original lock service keys the resource by and doesn't check."""
    return (
        encode_bytes_field(1, branch)
        + encode_bytes_field(2, hashlib.sha256(description.encode()).digest())
        + encode_string_field(3, description)
    )


def legacy_locks(target: str, repository: str, branch: bytes) -> list[str]:
    """The descriptions of the locks the original lock service holds on `branch`."""
    status, body, details = call(
        target, LEGACY_QUERY, encode_bytes_field(1, branch), repository_metadata(repository)
    )
    assert status.name == "OK", details
    locks = parse_fields(body).get(1, [])
    return sorted(
        field_string(field_message(parse_fields(lock), 1) or {}, 3)
        for lock in locks
        if isinstance(lock, bytes)
    )


@pytest.mark.smoke
def test_a_renewal_asks_the_repository_that_owns_each_file(causal_server, new_lore_repo):
    """`lore lock renew` renews the lock of a file behind a link in the linked repository, and names
    the file as not renewed where that repository lacks the branch, as one older than the link, and
    renews the others. `lore lock query` of the file's path shows the expiry the renewal gave."""
    linked: Lore = new_lore_repo(remote_url=causal_server.remote_url)
    linked.repository_metadata_set(["unmergeable", "psd"])
    linked.write_commit_push("Art", {"x.psd": "x\n"})
    repo: Lore = new_lore_repo(remote_url=causal_server.remote_url)
    repo.repository_metadata_set(["unmergeable", "psd"])
    repo.write_commit_push("Art", {"a.psd": "a\n"})
    repo.branch_create("old")
    repo.push()
    repo.lock_acquire("a.psd")
    repo.branch_switch("main")
    repo.link_add("lib", linked.get_id(), "/")
    repo.commit("Link the library")
    repo.push()

    output = repo.lock_renew(["a.psd", "lib/x.psd"], branch="old", json=True, check=False)
    assert list(renewed(output)) == ["a.psd"]
    assert not_renewed(output) == {"lib/x.psd": "LockNotFound"}

    repo.lock_acquire("lib/x.psd")
    until = renewed(repo.lock_renew("lib/x.psd", json=True))
    assert list(until) == ["lib/x.psd"]
    listed = parse_jsonl(repo.lock_query(path="lib/x.psd", json=True), "lockFileQuery")
    assert {event["path"]: event["expiresAt"] for event in listed} == until


@pytest.mark.smoke
def test_a_renewal_needs_causal_locks(new_lore_repo):
    """Against a server that serves no causal locks, `lore lock renew` fails."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("A file", {"a.txt": "a\n"})
    repo.lock_acquire("a.txt")
    assert failed_with(lambda: repo.lock_renew("a.txt")) == INVALID_ARGUMENTS


@pytest.mark.smoke
def test_an_original_client_and_a_causal_client_each_keep_their_own_locks(
    causal_server, causal_repo
):
    """On one server, a client of the original lock service takes and lists its locks by path as
    it always has, while the CLI takes causal locks, which the original service doesn't list."""
    repo = causal_repo()
    repository = repo.get_id()
    branch = bytes.fromhex(parse_jsonl(repo.branch_info(json=True), "branchInfo")[0]["id"])

    status, _, details = call(
        causal_server.target,
        LEGACY_LOCK,
        encode_bytes_field(1, legacy_resource(branch, "legacy.bin")),
        repository_metadata(repository),
    )
    assert status.name == "OK", details
    assert acquired(repo.lock_acquire("art/a.psd", json=True)) == ["art/a.psd"]

    assert legacy_locks(causal_server.target, repository, branch) == ["legacy.bin"]
    assert held(repo, ["art/a.psd"]) == ["art/a.psd"]
    listed = [event["path"] for event in parse_jsonl(repo.lock_query(json=True), "lockFileQuery")]
    assert listed == ["art/a.psd"]
