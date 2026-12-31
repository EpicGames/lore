# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Smoke tests: the stock server's `command` hook runs a program at the hook
points a settings file names, with the operation's inputs as its arguments."""

import json
import sys
import time
import uuid
from dataclasses import dataclass
from pathlib import Path

import pytest
from error_types import NOT_AUTHORIZED, LoreException
from lore_server import allocate_free_port, generate_server_config, lore_local_server

from lore import Lore

REFUSED_BRANCH = "refused-by-hook"
REFUSAL_MESSAGE = "hook-program-refuses-this-push"

# Appends its arguments after the first, one run per line, to the file the
# first names, and refuses a push to REFUSED_BRANCH with REFUSAL_MESSAGE. An
# entry runs it with this interpreter as `program` and the script's path as the
# first string in `args`, since on Windows a script file can't be `program`.
PROGRAM = f"""import sys

log, *values = sys.argv[1:]
with open(log, "a", encoding="utf-8") as file:
    file.write(" ".join(values) + "\\n")
if values[2] == {REFUSED_BRANCH!r}:
    print({REFUSAL_MESSAGE!r})
    sys.exit(3)
"""


def _toml(value) -> str:
    """`value` as a TOML value: JSON's strings and arrays of strings are TOML
    basic strings and arrays, so a Windows path keeps its backslashes."""
    return json.dumps(value, ensure_ascii=False)


@dataclass
class HookServer:
    """A server with a `[hooks.command]` table that runs one program as the
    BranchPush pre entry and as the BranchCreate, Lock and StorageUsage post
    entries, each recording its runs to a log of its own."""

    remote_url: str
    pre_log: Path
    post_log: Path
    lock_log: Path
    usage_log: Path


def _runs(log: Path) -> list[list[str]]:
    """The runs a program log records, each as the arguments the program got."""
    if not log.exists():
        return []
    return [line.split(" ") for line in log.read_text(encoding="utf-8").splitlines()]


@pytest.fixture
def hook_server(request, tmp_path_factory, lore_server_executable_path, scratch_dir):
    """Returns a function that starts a server with the hook's table enabled or
    disabled, as its argument says, and returns its `HookServer`. With
    `causal_locks`, clients take their locks on its causal lock service. The
    server stops before its root is removed: finalizers run in reverse order of
    registration."""

    def _hook_server(enabled: bool, causal_locks: bool = False) -> HookServer:
        directory = scratch_dir("hook-command", create=True)
        program = directory / "record_and_refuse.py"
        program.write_text(PROGRAM, encoding="utf-8")
        pre_log = directory / "pre.log"
        post_log = directory / "post.log"
        inputs = ["{hook_point}", "{repository}", "{metadata:branch_name}"]
        pre_args = [str(program), str(pre_log), *inputs, "{revision}"]
        post_args = [str(program), str(post_log), *inputs]
        lock_log = directory / "lock.log"
        lock_args = [
            str(program),
            str(lock_log),
            "{hook_point}",
            "{repository}",
            "{metadata:lock_count}",
            "{metadata:caller}",
        ]
        usage_log = directory / "usage.log"
        usage_args = [
            str(program),
            str(usage_log),
            "{hook_point}",
            "{repository}",
            "{metadata:storage_protocol}",
            "{metadata:put_count}",
        ]

        shared_port = allocate_free_port()
        ports = {
            "quic": shared_port,
            "grpc": shared_port,
            "http": allocate_free_port(),
            "internal": allocate_free_port(),
        }
        server_root, server_env = generate_server_config(
            request, tmp_path_factory, ports
        )
        server_env["LORE__ENVIRONMENT__CONFIG__CAUSAL_LOCKS"] = str(
            causal_locks
        ).lower()
        with open(
            server_root / "lore-server" / "config" / "local.toml", "a", encoding="utf-8"
        ) as f:
            f.write(
                f"""
[server]
# A report each second, so a usage window a long-lived client keeps open reports too.
storage_usage_report_interval_seconds = 1

[hooks.command]
enabled = {"true" if enabled else "false"}

[[hooks.command.run]]
hook_points = ["BranchPush"]
handler = "pre"
program = {_toml(sys.executable)}
args = {_toml(pre_args)}

[[hooks.command.run]]
hook_points = ["BranchCreate"]
handler = "post"
program = {_toml(sys.executable)}
args = {_toml(post_args)}

[[hooks.command.run]]
hook_points = ["Lock"]
handler = "post"
program = {_toml(sys.executable)}
args = {_toml(lock_args)}

[[hooks.command.run]]
hook_points = ["StorageUsage"]
handler = "post"
program = {_toml(sys.executable)}
args = {_toml(usage_args)}
"""
            )
        server = lore_local_server(server_root, server_env, lore_server_executable_path)
        next(server)
        request.addfinalizer(lambda: next(server, None))
        return HookServer(
            f"lore://127.0.0.1:{shared_port}/", pre_log, post_log, lock_log, usage_log
        )

    return _hook_server


def _commit_and_push(repo: Lore, name: str) -> str:
    """Commits a file and pushes it, and returns the pushed revision's hash."""
    repo.write_files({name: name})
    repo.stage(name)
    repo.commit(message=f"Add {name}")
    revision = repo.revision_info().signature
    repo.push()
    return revision


@pytest.mark.smoke
def test_pre_entry_runs_at_branch_push_with_the_push_inputs(new_lore_repo, hook_server):
    server = hook_server(enabled=True)
    repo_id = uuid.uuid4().hex
    repo: Lore = new_lore_repo(repo_id=repo_id, remote_url=server.remote_url)

    revision = _commit_and_push(repo, "a.txt")

    assert _runs(server.pre_log) == [["BranchPush", repo_id, "main", revision]]


@pytest.mark.smoke
def test_push_the_pre_entry_refuses_fails_with_the_program_output(
    new_lore_repo, hook_server
):
    server = hook_server(enabled=True)
    repo: Lore = new_lore_repo(remote_url=server.remote_url)
    _commit_and_push(repo, "a.txt")
    repo.branch_create(REFUSED_BRANCH)

    with pytest.raises(LoreException) as refused:
        _commit_and_push(repo, "b.txt")

    assert refused.value.returncode == NOT_AUTHORIZED, refused.value
    assert REFUSAL_MESSAGE in str(refused.value), refused.value


@pytest.mark.smoke
def test_post_entry_runs_after_branch_create(new_lore_repo, hook_server):
    """The first push of a branch creates it on the server."""
    server = hook_server(enabled=True)
    repo_id = uuid.uuid4().hex
    repo: Lore = new_lore_repo(repo_id=repo_id, remote_url=server.remote_url)
    _commit_and_push(repo, "a.txt")
    repo.branch_create("created-branch")

    repo.push()

    expected = ["BranchCreate", repo_id, "created-branch"]
    deadline = time.monotonic() + 10
    while expected not in _runs(server.post_log):
        assert time.monotonic() < deadline, _runs(server.post_log)
        time.sleep(0.05)


def _wait_for(log: Path, matches) -> list[list[str]]:
    """Waits up to 10 seconds for a run in `log` that `matches`, and returns
    the runs."""
    deadline = time.monotonic() + 10
    while not any(matches(run) for run in _runs(log)):
        assert time.monotonic() < deadline, _runs(log)
        time.sleep(0.05)
    return _runs(log)


@pytest.mark.smoke
def test_post_entry_runs_after_a_lock_with_the_count(new_lore_repo, hook_server):
    server = hook_server(enabled=True)
    repo_id = uuid.uuid4().hex
    repo: Lore = new_lore_repo(repo_id=repo_id, remote_url=server.remote_url)
    _commit_and_push(repo, "a.txt")
    _commit_and_push(repo, "b.txt")

    repo.lock_acquire("a.txt")
    # Taking a lock already held grants nothing, so it runs nothing.
    repo.lock_acquire("a.txt")
    repo.lock_acquire("b.txt")

    def granted(runs: list[list[str]]) -> list[list[str]]:
        return [run for run in runs if run[:3] == ["Lock", repo_id, "1"]]

    # Two acquisitions each granted a lock, so a duplicate run of either would make a third.
    deadline = time.monotonic() + 10
    while len(granted(_runs(server.lock_log))) < 2:
        assert time.monotonic() < deadline, _runs(server.lock_log)
        time.sleep(0.05)
    assert len(granted(_runs(server.lock_log))) == 2, _runs(server.lock_log)


@pytest.mark.smoke
def test_post_entry_runs_after_a_causal_lock_transaction_with_the_count(
    new_lore_repo, hook_server
):
    server = hook_server(enabled=True, causal_locks=True)
    repo_id = uuid.uuid4().hex
    repo: Lore = new_lore_repo(repo_id=repo_id, remote_url=server.remote_url)
    repo.repository_metadata_set(["unmergeable", "psd"])
    repo.write_commit_push("Art", {name: name for name in ("a.psd", "b.psd", "c.psd")})

    repo.lock_acquire(["a.psd", "b.psd"])
    # The second transaction holds a lock already, so only c.psd's counts.
    repo.lock_acquire(["a.psd", "c.psd"])

    def granted(count: str) -> list[str]:
        return ["Lock", repo_id, count, "<unknown>"]

    _wait_for(server.lock_log, lambda run: run == granted("1"))
    runs = _wait_for(server.lock_log, lambda run: run == granted("2"))
    assert sorted(runs) == [granted("1"), granted("2")]


@pytest.mark.smoke
def test_post_entry_receives_the_storage_usage_of_a_push(new_lore_repo, hook_server):
    """The push's connection ends with the client, which ends its usage
    windows, so they report without waiting for the report interval."""
    server = hook_server(enabled=True)
    repo_id = uuid.uuid4().hex
    repo: Lore = new_lore_repo(repo_id=repo_id, remote_url=server.remote_url)

    _commit_and_push(repo, "a.txt")

    def put_something(run: list[str]) -> bool:
        return (
            run[:2] == ["StorageUsage", repo_id]
            and run[2] in ("lore-storage/0.4", "lore.storage.v1")
            and int(run[3]) > 0
        )

    _wait_for(server.usage_log, put_something)


@pytest.mark.smoke
def test_disabled_table_runs_nothing(new_lore_repo, hook_server):
    server = hook_server(enabled=False)
    repo: Lore = new_lore_repo(remote_url=server.remote_url)
    _commit_and_push(repo, "a.txt")
    repo.branch_create(REFUSED_BRANCH)

    _commit_and_push(repo, "b.txt")

    assert _runs(server.pre_log) == []
