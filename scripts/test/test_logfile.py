# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT

import re
from pathlib import Path

import pytest


@pytest.mark.smoke
def test_logfile_info_lists_log_files(new_lore_repo):
    """The logfile info command lists files in the log directory."""
    repo = new_lore_repo()

    output = repo.logfile_info()
    output = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", output)

    location_line = output.splitlines()[0]
    assert location_line.startswith("Location:")

    log_dir = Path(location_line.partition("Location:")[2].strip())
    log_dir.mkdir(parents=True, exist_ok=True)

    sample_file = log_dir / "smoke-test.log"
    sample_file.write_bytes(b"smoke test log")

    output = repo.logfile_info()
    output = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", output)

    assert output.splitlines()[0].startswith("Location:")
    assert "NAME" in output
    assert "SIZE" in output
    assert "LAST MODIFIED" in output
    assert "smoke-test.log" in output
    assert re.search(r"smoke-test\.log\s+14(?:\s|$)", output)
