# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import shutil
import sys
from pathlib import Path

import pytest

from lore import Lore

NO_DATA_DIRECTORY_VARIABLE = "Windows takes the log directory from a known folder, which no environment variable moves"
RUNS_IN_PROCESS = "asserts on the log file of the process that runs the command"


def repo_with_own_data_directory(new_lore_repo, data_home: Path) -> Lore:
    """A repository whose commands take the user's data directory, below which the log
    directory is, from `data_home`, and read `LORE_LOG_FILE` as unset whatever the run's
    environment sets: a blank value reads as unset."""
    return new_lore_repo(
        environment_vars={
            "HOME": str(data_home),
            "XDG_DATA_HOME": str(data_home),
            "LORE_LOG_FILE": "",
        }
    )


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason=NO_DATA_DIRECTORY_VARIABLE)
@pytest.mark.runs_in_process(RUNS_IN_PROCESS)
@pytest.mark.parametrize("turned_off_by", ["variable", "option"])
def test_log_file_off_writes_no_log_file_and_keeps_debug_output(
    new_lore_repo, scratch_dir, turned_off_by
):
    data_home = scratch_dir("data_home", create=True)
    repo = repo_with_own_data_directory(new_lore_repo, data_home)

    # Without the variable or the option, a command writes its log file there.
    repo.status(offline=True)
    log_files = list(data_home.rglob("lore.log"))
    assert len(log_files) == 1, "a command writes its log file"
    logs = log_files[0].parent
    shutil.rmtree(logs)

    # With either, a command writes none, and --debug still prints debug lines, such as the
    # line every command logs at debug level as it starts.
    if turned_off_by == "variable":
        repo.environment_vars["LORE_LOG_FILE"] = "0"
        output = repo.status(offline=True, debug=True)
    else:
        output = repo.status(offline=True, debug=True, no_log_file=True)
    assert not logs.exists(), (
        f"turned off by the {turned_off_by}, no log file is written"
    )
    assert "[Debug]" in output, "--debug prints debug lines with the log file off"


@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason=NO_DATA_DIRECTORY_VARIABLE)
@pytest.mark.runs_in_process(RUNS_IN_PROCESS)
def test_debug_output_where_the_log_file_cannot_be_created(new_lore_repo, scratch_dir):
    data_home = scratch_dir("data_home", create=True)
    repo = repo_with_own_data_directory(new_lore_repo, data_home)

    # The user's data directory moves to a regular file, below which no user can create the log
    # directory.
    blocker = data_home / "file"
    blocker.write_text("")
    repo.environment_vars["HOME"] = str(blocker)
    repo.environment_vars["XDG_DATA_HOME"] = str(blocker)
    output = repo.status(offline=True, debug=True)
    assert "[Debug]" in output, "--debug prints debug lines without a log file"
