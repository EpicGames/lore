# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""`--no-block`: a command whose instance another process is using fails at
once with its own exit status, and runs once the instance is free."""

import subprocess
from pathlib import Path

import pytest
from error_types import WOULD_BLOCK
from service_util import LORE_SERVICE_ENVIRONMENT, held_lock

from lore import Lore

# How long a command run with `--no-block` may take: it fails as soon as it
# finds the instance in use, so only a command that waits reaches this bound.
COMMAND_BOUND_SECONDS = 60

# How long the test waits for an earlier command, such as the one that created
# the repository, to let the immutable store go.
FREE_BOUND_SECONDS = 30


def no_block_status(repo: Lore) -> subprocess.CompletedProcess:
    """Runs `lore --no-block status` in `repo`, killing it if it outlasts
    `COMMAND_BOUND_SECONDS`."""
    return subprocess.run(
        [repo.lore_executable_path, "--no-block", "status"],
        capture_output=True,
        text=True,
        check=False,
        env=repo.sandboxed_env(),
        cwd=repo.path,
        timeout=COMMAND_BOUND_SECONDS,
    )


def assert_fails_while_the_immutable_store_is_held(repo: Lore):
    """Checks that `lore --no-block status` in `repo` exits with `WOULD_BLOCK`
    while another process holds the lock file of the immutable store in the
    repository's own Lore directory, and exits with 0 once that process lets
    go."""
    lock = Path(repo.dot_path()) / "immutable" / "lock"
    with held_lock(lock, FREE_BOUND_SECONDS):
        refused = no_block_status(repo)
        assert refused.returncode == WOULD_BLOCK, refused.stdout + refused.stderr

    freed = no_block_status(repo)
    assert freed.returncode == 0, freed.stdout + freed.stderr


@pytest.mark.smoke
@pytest.mark.own_vfs("locks the store in the repository's own Lore directory")
@pytest.mark.runs_in_process("the command must open the instance in its own process")
def test_a_no_block_command_fails_while_another_process_holds_the_immutable_store(
    new_lore_repo,
):
    """Checks that `lore --no-block status`, run in the client's own process,
    exits with `WOULD_BLOCK` while another process holds the immutable store's
    lock file, and exits with 0 once that process lets go."""
    assert_fails_while_the_immutable_store_is_held(new_lore_repo())


@pytest.mark.smoke
@pytest.mark.own_vfs("locks the store in the repository's own Lore directory")
def test_a_no_block_command_relayed_to_the_service_fails_while_another_process_holds_the_immutable_store(
    new_lore_repo, background_lore_service
):
    """Checks that `lore --no-block status`, relayed to the Lore service, which
    opens the instance, exits with `WOULD_BLOCK` while another process holds
    the immutable store's lock file, and exits with 0 once that process lets
    go."""
    repo: Lore = new_lore_repo(environment_vars=LORE_SERVICE_ENVIRONMENT.copy())
    assert_fails_while_the_immutable_store_is_held(repo)
