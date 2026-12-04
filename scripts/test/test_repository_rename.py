# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
from pathlib import Path

import pytest
from error_types import (
    ALREADY_EXISTS,
    NO_REMOTE,
    NOT_FOUND,
    REPOSITORY_NOT_FOUND,
    LoreException,
    NotFound,
)
from lore_parsers import parse_complete_json, parse_jsonl
from service_util import LORE_SERVICE_ENVIRONMENT, SERVICE_UNAVAILABLE

from lore import Lore

NOT_FOUND_CODES = (NOT_FOUND, REPOSITORY_NOT_FOUND)


def remote_url_of(repo: Lore, name: str) -> str:
    """The URL of the repository `name` on `repo`'s remote."""
    remote = repo.remote.rstrip("/")
    return f"{remote}/{name}" if remote else name


def remote_repository(repo: Lore, url: str) -> dict:
    """The remote's `repositoryData` for the repository at `url`."""
    (data,) = parse_jsonl(repo.repository_info(url, json=True), "repositoryData")
    return data


def clone_from(new_lore_repo, url: str) -> Lore:
    """A new instance cloned from the repository at `url`."""
    return new_lore_repo(remote_path=url, create_repo=False).clone()


@pytest.mark.smoke
class TestRepositoryRename:
    """`lore repository rename` renames the repository on the remote, keeping its ID."""

    def test_rename_the_instances_repository(self, new_lore_repo):
        """Without a URL the instance's repository is renamed. A clone by the new
        name holds its revisions, and the old name finds no repository."""
        repo: Lore = new_lore_repo()
        repo.write_commit_push("Before the rename", {"a.txt": "a\n"})
        old_url = repo.remote_path
        new_name = f"{repo.name}-renamed"
        new_url = remote_url_of(repo, new_name)
        id_before = remote_repository(repo, old_url)["id"]

        repo.repository_rename(new_name)

        renamed = remote_repository(repo, new_url)
        assert renamed["name"] == new_name
        assert renamed["id"] == id_before
        clone = clone_from(new_lore_repo, new_url)
        assert (Path(clone.path) / "a.txt").read_text() == "a\n"
        with pytest.raises(NotFound):
            repo.repository_info(old_url)
        with pytest.raises(LoreException) as refused:
            clone_from(new_lore_repo, old_url)
        assert refused.value.returncode in NOT_FOUND_CODES, refused.value

    def test_rename_by_name_by_url_and_by_id(self, new_lore_repo):
        """A bare name, a full URL and an ID each address the repository, from an
        instance of another repository on the same remote."""
        target: Lore = new_lore_repo()
        caller: Lore = new_lore_repo()
        repository_id = target.get_id()
        id_before = remote_repository(caller, target.remote_path)["id"]
        names = [f"{target.name}-{step}" for step in range(3)]

        caller.repository_rename(names[0], target.name)
        caller.repository_rename(names[1], remote_url_of(target, names[0]))
        caller.repository_rename(names[2], repository_id)

        renamed = remote_repository(caller, remote_url_of(target, names[2]))
        assert renamed["name"] == names[2]
        assert renamed["id"] == id_before
        for old in [target.name, names[0], names[1]]:
            with pytest.raises(NotFound):
                caller.repository_info(remote_url_of(target, old))

    def test_existing_instance_syncs_and_pushes_after_the_rename(self, new_lore_repo):
        """Instances address the repository by ID, so both instances cloned before
        the rename keep exchanging revisions without a new clone."""
        repo: Lore = new_lore_repo()
        repo.write_commit_push("Before the rename", {"a.txt": "a\n"})
        other = repo.clone()

        repo.repository_rename(f"{repo.name}-renamed")

        repo.write_commit_push("After the rename", {"b.txt": "b\n"})
        other.revision_sync()
        assert (Path(other.path) / "b.txt").read_text() == "b\n"
        other.write_commit_push("From the other instance", {"c.txt": "c\n"})
        repo.revision_sync()
        assert (Path(repo.path) / "c.txt").read_text() == "c\n"

    def test_link_to_the_renamed_repository_resolves(self, new_lore_repo):
        """A link added by the repository's old name holds its ID, so a clone of
        the parent after the rename materializes the linked files."""
        linked: Lore = new_lore_repo()
        linked.write_commit_push("Linked content", {"linked.txt": "linked\n"})
        parent: Lore = new_lore_repo()
        parent.write_commit_push("Baseline", {"README.txt": "baseline\n"})
        parent.link_add("vendor/lib", linked.name, "/")
        parent.commit("Add link")
        parent.push()

        linked.repository_rename(f"{linked.name}-renamed")

        clone = parent.clone()
        assert (Path(clone.path) / "vendor/lib/linked.txt").read_text() == "linked\n"

    def test_repeated_rename_succeeds(self, new_lore_repo):
        """A rename to the name the repository already holds succeeds, which is
        how an incomplete rename is completed."""
        repo: Lore = new_lore_repo()
        new_name = f"{repo.name}-renamed"

        repo.repository_rename(new_name)
        repo.repository_rename(new_name)

        assert (
            remote_repository(repo, remote_url_of(repo, new_name))["name"] == new_name
        )

    def test_rename_to_a_name_another_repository_holds_is_refused(self, new_lore_repo):
        """A name held by another repository is refused, and both repositories
        keep their names."""
        repo: Lore = new_lore_repo()
        other: Lore = new_lore_repo()

        with pytest.raises(LoreException) as refused:
            repo.repository_rename(other.name)

        assert refused.value.returncode == ALREADY_EXISTS, refused.value
        assert remote_repository(repo, repo.remote_path)["name"] == repo.name
        assert remote_repository(repo, other.remote_path)["name"] == other.name

    def test_dry_run_leaves_the_name(self, new_lore_repo):
        """A dry run renames nothing, and still resolves a name on the remote:
        a name no repository holds is not found."""
        repo: Lore = new_lore_repo()

        repo.repository_rename(f"{repo.name}-renamed", dry_run=True)

        assert remote_repository(repo, repo.remote_path)["name"] == repo.name
        with pytest.raises(LoreException) as refused:
            repo.repository_rename(
                f"{repo.name}-renamed", f"{repo.name}-missing", dry_run=True
            )
        assert refused.value.returncode in NOT_FOUND_CODES, refused.value

    def test_offline_rename_is_refused_and_leaves_the_name(self, new_lore_repo):
        """With `--offline` a rename is refused as having no remote, whether it
        addresses the instance's repository or names it, and the name is kept."""
        repo: Lore = new_lore_repo()

        for url in [None, repo.name]:
            with pytest.raises(LoreException) as refused:
                repo.repository_rename(f"{repo.name}-renamed", url, offline=True)
            assert refused.value.returncode == NO_REMOTE, (url, refused.value)

        assert remote_repository(repo, repo.remote_path)["name"] == repo.name

    def test_json_output_reports_completion(self, new_lore_repo):
        """`--json` reports the rename's completion with a success status."""
        repo: Lore = new_lore_repo()
        new_name = f"{repo.name}-renamed"

        complete = parse_complete_json(repo.repository_rename(new_name, json=True))

        assert complete is not None and complete["status"] == 0
        assert (
            remote_repository(repo, remote_url_of(repo, new_name))["name"] == new_name
        )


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
