# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
from pathlib import Path

import pytest
from service_util import LORE_SERVICE_ENVIRONMENT, SERVICE_UNAVAILABLE

from lore import Lore


@pytest.mark.smoke
class TestRepositoryRenameCApi:
    """`lore_repository_rename` renames the repository on the remote."""

    def test_rename_through_the_c_api_reaches_the_remote(
        self, new_lore_repo, lore_library_path
    ):
        """Each URL form reaches the repository: a URL and a name by the name it
        holds at the time, the ID, and the instance's own repository. Each rename
        by name finds the repository by the name the step before gave it."""
        repo: Lore = new_lore_repo()
        renamed = [f"{repo.name}-{step}" for step in range(5)]
        remote = repo.remote.rstrip("/")

        for repository_url, name in [
            (repo.remote_path, renamed[0]),
            (f"{remote}/{renamed[0]}" if remote else renamed[0], renamed[1]),
            (renamed[1], renamed[2]),
            (repo.get_id(), renamed[3]),
            (renamed[3], renamed[4]),
            ("", renamed[4]),
        ]:
            assert (
                repo.repository_rename_capi(lore_library_path, name, repository_url)
                == 0
            ), repository_url

    def test_rename_through_the_c_api_on_the_service(
        self, new_lore_repo, background_lore_service, lore_library_path
    ):
        """Relayed to a running service, the call reaches the remote too."""
        repo: Lore = new_lore_repo(environment_vars=LORE_SERVICE_ENVIRONMENT.copy())

        assert (
            repo.repository_rename_capi(lore_library_path, f"{repo.name}-renamed") == 0
        )

    def test_rename_through_the_c_api_is_relayed_to_the_service(
        self,
        new_lore_repo,
        stops_background_services,
        global_dir_name,
        lore_library_path,
    ):
        """With the service required and none to start, the call fails as
        unavailable rather than running in the caller's process."""
        repo: Lore = new_lore_repo()
        repo.environment_vars.update(
            LORE_SERVICE_ENVIRONMENT,
            LORE_SERVICE_EXECUTABLE=str(Path(global_dir_name) / "no-such-lore-binary"),
        )

        assert (
            repo.repository_rename_capi(lore_library_path, "renamed")
            == SERVICE_UNAVAILABLE
        )
