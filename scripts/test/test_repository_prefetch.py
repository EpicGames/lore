# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""`lore repository prefetch`: a revision's tree and file content fetched into a
local store ahead of demand, by repository URL into a shared store or inside an
instance, with or without the service."""

import os
import subprocess
from pathlib import Path

import pytest
from error_types import (
    INVALID_ARGUMENTS,
    NOT_FOUND,
    REVISION_NOT_FOUND,
    WOULD_BLOCK,
)
from service_util import LORE_SERVICE_ENVIRONMENT, held_lock

from lore import Lore, per_url_store_path

FILE_SIZE = 64 * 1024

# How long one prefetch may take. A prefetch that hangs reaches this bound.
COMMAND_BOUND_SECONDS = 180

# How long a test waits for an earlier prefetch to let its shared store go.
FREE_BOUND_SECONDS = 30


def stores_size(stores_path: str) -> int:
    """Bytes held under the shared store at `stores_path`."""
    total = 0
    for root, _dirs, files in os.walk(stores_path):
        for name in files:
            try:
                total += os.path.getsize(os.path.join(root, name))
            except FileNotFoundError:
                pass
    return total


def prefetch(
    repo: Lore, *args: str, cwd: str | None = None, global_args: tuple[str, ...] = ()
):
    """Runs `lore repository prefetch` with `args`, after `global_args`, in
    `cwd` or outside every instance, and returns the finished process."""
    return subprocess.run(
        [repo.lore_executable_path, *global_args, "repository", "prefetch", *args],
        capture_output=True,
        text=True,
        check=False,
        env=repo.sandboxed_env(),
        cwd=cwd or os.path.dirname(repo.path),
        timeout=COMMAND_BOUND_SECONDS,
    )


def pushed_repo(new_lore_repo, environment: dict[str, str]):
    """A repository whose remote holds eight `warm/` files and eight `cold/`
    files of random content, with the instance that pushed them."""
    repo: Lore = new_lore_repo(environment_vars=environment.copy())
    warm = {f"warm/f{i}.bin": os.urandom(FILE_SIZE) for i in range(8)}
    cold = {f"cold/f{i}.bin": os.urandom(FILE_SIZE) for i in range(8)}
    repo.write_commit_push("test message", {**warm, **cold})
    return repo, warm, cold


@pytest.fixture
def service_for(lore_service_runner):
    """Starts the service a test's commands relay to where `environment` asks
    for one, so that it stops with the test."""

    def start(environment: dict[str, str]):
        if environment:
            lore_service_runner.start()

    return start


SERVICE_MODES = [
    pytest.param({}, id="in_process"),
    pytest.param(LORE_SERVICE_ENVIRONMENT, id="through_the_service"),
]


@pytest.mark.smoke
@pytest.mark.parametrize("environment", SERVICE_MODES)
def test_prefetch_by_url_fetches_the_files_a_recording_names(
    new_lore_repo, scratch_dir, environment, service_for
):
    """A prefetch by URL creates the shared store for the remote and fetches
    into it the content of the files its recording names, and of no other
    file. A path the revision does not hold is skipped and fails nothing."""
    service_for(environment)
    repo, warm, cold = pushed_repo(new_lore_repo, environment)
    base = str(scratch_dir("prefetch_store"))
    recording = scratch_dir("prefetch_recording", create=True) / "recording.txt"
    recording.write_text(
        "warm/\n" + "".join(f"{name}\n" for name in warm) + "missing/file.bin\n"
    )

    done = prefetch(
        repo, str(recording), "--url", repo.remote_path, "--shared-store-path", base
    )

    output = done.stdout + done.stderr
    assert done.returncode == 0, output
    assert "8 files" in output, output
    assert "1 skipped" in output, output
    assert "0 failed" in output, output
    stored = stores_size(per_url_store_path(base, repo.remote))
    assert stored >= len(warm) * FILE_SIZE, stored
    assert stored < (len(warm) + len(cold)) * FILE_SIZE, stored


@pytest.mark.smoke
@pytest.mark.parametrize("environment", SERVICE_MODES)
def test_prefetch_of_everything_by_url_fetches_every_file(
    new_lore_repo, scratch_dir, environment, service_for
):
    """A prefetch of everything fetches the content of every file of the
    revision, and a second one finds it all in the store."""
    service_for(environment)
    repo, warm, cold = pushed_repo(new_lore_repo, environment)
    base = str(scratch_dir("prefetch_store"))
    arguments = ["--all", "--url", repo.remote_path, "--shared-store-path", base]

    done = prefetch(repo, *arguments)

    output = done.stdout + done.stderr
    assert done.returncode == 0, output
    assert "16 files" in output, output
    stored = stores_size(per_url_store_path(base, repo.remote))
    assert stored >= (len(warm) + len(cold)) * FILE_SIZE, stored

    again = prefetch(repo, *arguments)

    assert again.returncode == 0, again.stdout + again.stderr
    grown = stores_size(per_url_store_path(base, repo.remote)) - stored
    assert grown < FILE_SIZE, grown


@pytest.mark.smoke
def test_prefetch_in_an_instance_fetches_into_its_store(new_lore_repo):
    """A prefetch inside an instance takes its remote, store and revision from
    the instance."""
    repo, _warm, _cold = pushed_repo(new_lore_repo, {})

    done = prefetch(repo, "--all", cwd=repo.path)

    output = done.stdout + done.stderr
    assert done.returncode == 0, output
    assert "16 files" in output, output
    assert "0 failed" in output, output


@pytest.mark.smoke
def test_prefetch_fails_for_a_recording_it_cannot_read(new_lore_repo, scratch_dir):
    """A prefetch whose recording cannot be read fails and fetches nothing,
    where a clone given the same file only warns."""
    repo, _warm, _cold = pushed_repo(new_lore_repo, {})
    base = str(scratch_dir("prefetch_store"))
    missing = scratch_dir("prefetch_recording", create=True) / "absent.txt"

    done = prefetch(
        repo, str(missing), "--url", repo.remote_path, "--shared-store-path", base
    )

    assert done.returncode == INVALID_ARGUMENTS, done.stdout + done.stderr


@pytest.mark.smoke
def test_prefetch_takes_a_recording_or_everything(new_lore_repo):
    """A prefetch given neither a recording nor `--all`, or both, is refused as
    a usage error."""
    repo, _warm, _cold = pushed_repo(new_lore_repo, {})

    neither = prefetch(repo, "--url", repo.remote_path)
    both = prefetch(repo, "recording.txt", "--all", "--url", repo.remote_path)

    assert neither.returncode == 2, neither.stdout + neither.stderr
    assert both.returncode == 2, both.stdout + both.stderr


def repo_with_a_link(new_lore_repo, environment: dict[str, str]):
    """A repository whose remote holds two files of its own and a link at
    `vendor/lib` to a repository holding three; returns it with the paths of
    its own files and of the linked ones."""
    repo: Lore = new_lore_repo(environment_vars=environment.copy())
    linked: Lore = new_lore_repo(environment_vars=environment.copy())
    own = {f"own/f{i}.bin": os.urandom(FILE_SIZE) for i in range(2)}
    held = {f"f{i}.bin": os.urandom(FILE_SIZE) for i in range(3)}
    repo.write_commit_push("parent", own)
    linked.write_commit_push("linked", held)
    repo.link_add("vendor/lib", linked.get_id(), "/")
    repo.commit(message="add the link")
    repo.push()
    return repo, list(own), [f"vendor/lib/{name}" for name in held]


@pytest.mark.smoke
@pytest.mark.parametrize("environment", SERVICE_MODES)
def test_prefetch_of_everything_fetches_what_a_link_mounts(
    new_lore_repo, scratch_dir, environment, service_for
):
    """A prefetch of everything enters the links of the revision and fetches
    the files of the repositories they mount."""
    service_for(environment)
    repo, own, linked = repo_with_a_link(new_lore_repo, environment)
    base = str(scratch_dir("prefetch_store"))

    done = prefetch(
        repo, "--all", "--url", repo.remote_path, "--shared-store-path", base
    )

    output = done.stdout + done.stderr
    assert done.returncode == 0, output
    assert f"{len(own) + len(linked)} files" in output, output
    assert "0 failed" in output, output
    stored = stores_size(per_url_store_path(base, repo.remote))
    assert stored >= (len(own) + len(linked)) * FILE_SIZE, stored


@pytest.mark.smoke
@pytest.mark.parametrize("environment", SERVICE_MODES)
def test_prefetch_fetches_a_recorded_file_a_link_mounts(
    new_lore_repo, scratch_dir, environment, service_for
):
    """A recorded path below a link resolves in the repository the link mounts,
    and the file's content is fetched from it."""
    service_for(environment)
    repo, own, linked = repo_with_a_link(new_lore_repo, environment)
    base = str(scratch_dir("prefetch_store"))
    recording = scratch_dir("prefetch_recording", create=True) / "recording.txt"
    recording.write_text(f"vendor/lib/\n{linked[0]}\n{linked[1]}\n{own[0]}\n")

    done = prefetch(
        repo, str(recording), "--url", repo.remote_path, "--shared-store-path", base
    )

    output = done.stdout + done.stderr
    assert done.returncode == 0, output
    assert "3 files" in output, output
    assert "1 directories" in output, output
    assert "0 skipped" in output, output
    assert "0 failed" in output, output
    stored = stores_size(per_url_store_path(base, repo.remote))
    assert stored >= 3 * FILE_SIZE, stored
    assert stored < (len(own) + len(linked)) * FILE_SIZE, stored


@pytest.mark.smoke
def test_prefetch_of_everything_in_an_instance_fetches_what_its_layers_mount(
    new_lore_repo,
):
    """A prefetch of everything inside an instance enters the instance's
    layers as it enters links, and counts their files with the revision's."""
    repo: Lore = new_lore_repo()
    layered: Lore = new_lore_repo()
    own = {f"own/f{i}.bin": os.urandom(FILE_SIZE) for i in range(2)}
    held = {f"f{i}.bin": os.urandom(FILE_SIZE) for i in range(3)}
    repo.write_commit_push("parent", own)
    layered.write_commit_push("layered", held)
    repo.layer_add("layers/extra", layered, "/")

    done = prefetch(repo, "--all", cwd=repo.path)

    output = done.stdout + done.stderr
    assert done.returncode == 0, output
    assert f"{len(own) + len(held)} files" in output, output
    assert "0 failed" in output, output


@pytest.mark.smoke
@pytest.mark.parametrize(
    ("named", "status"),
    [
        pytest.param(["--revision", "f" * 64], NOT_FOUND, id="revision"),
        pytest.param(["--branch", "no-such-branch"], REVISION_NOT_FOUND, id="branch"),
    ],
)
def test_prefetch_by_url_of_a_revision_the_remote_lacks_creates_no_store(
    new_lore_repo, scratch_dir, named, status
):
    """A prefetch by URL that names a revision or branch the remote does not
    hold fails with the status of what it could not find, before it creates
    the shared store for the remote."""
    repo, _warm, _cold = pushed_repo(new_lore_repo, {})
    base = str(scratch_dir("prefetch_store"))

    done = prefetch(
        repo, "--all", "--url", repo.remote_path, "--shared-store-path", base, *named
    )

    assert done.returncode == status, done.stdout + done.stderr
    assert not os.path.exists(per_url_store_path(base, repo.remote)), os.listdir(base)


@pytest.mark.smoke
@pytest.mark.runs_in_process("the command must open the store in its own process")
def test_a_no_block_prefetch_by_url_fails_while_another_process_holds_the_store(
    new_lore_repo, scratch_dir
):
    """A prefetch by URL run with `--no-block` exits with `WOULD_BLOCK` while
    another process holds the shared store it fetches into, and fetches once
    that process lets go."""
    repo, _warm, _cold = pushed_repo(new_lore_repo, {})
    base = str(scratch_dir("prefetch_store"))
    by_url = ("--all", "--url", repo.remote_path, "--shared-store-path", base)
    created = prefetch(repo, *by_url)
    assert created.returncode == 0, created.stdout + created.stderr
    lock = Path(per_url_store_path(base, repo.remote)) / "immutable" / "lock"

    with held_lock(lock, FREE_BOUND_SECONDS):
        refused = prefetch(repo, *by_url, global_args=("--no-block",))
        assert refused.returncode == WOULD_BLOCK, refused.stdout + refused.stderr

    freed = prefetch(repo, *by_url, global_args=("--no-block",))
    assert freed.returncode == 0, freed.stdout + freed.stderr
