# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import enum
import logging
import os
import random
import shutil
import uuid

import pytest
from assertion_helpers import AlwaysEqual
from error_types import (
    BadSharedStoreRemoteUrl,
    BranchAdvanced,
    ExistingSharedStore,
    LocalMutableStoreWithSharedStore,
    LoreException,
    MissingSharedStore,
    WrongSharedStoreRemote,
)
from lore_parsers import (
    SharedStoreList,
    SharedStoreListEntry,
    SpecificSharedStoreInfo,
    assert_store_lists_instance,
    assert_warnings_precede_event,
    listed_instance_entry,
    listed_instance_line,
    listed_values_of,
    parse_complete_json,
    parse_jsonl,
    parse_jsonl_events,
    warning_messages,
)
from test_repository_info import get_instance_id
from test_utils import (
    register_a_file_as_a_shared_store,
    shared_stores_listed_in_text_and_json,
    to_posix,
)

from lore import Lore, external_root, per_url_store_path, strip_protocol

logger = logging.getLogger(__name__)

CONFIG_TOML = "shared_store.toml"

#: The `status` and `errorCode` a complete event carries for `Internal`,
#: `LORE_ERROR_CODE_INTERNAL` in `lore-capi/lore.h`.
INTERNAL_ERROR_CODE = -1


class CreationType(enum.Enum):
    CREATE = 1
    CLONE = 2


@pytest.fixture(params=[CreationType.CREATE, CreationType.CLONE])
def create_repo(
    request,
    new_lore_repo,
):
    """
    Makes a test able to be generic over creating an empty repo and cloning an empty repo
    """

    def create_repo_impl(
        use_shared_store: bool | None = None,
        shared_store_path: str | None = None,
        **kwargs,
    ):
        if request.param == CreationType.CREATE:
            repo = new_lore_repo(create_repo=False)
            repo.repository_create(
                use_shared_store=use_shared_store,
                shared_store_path=shared_store_path,
                **kwargs,
            )
            return repo
        else:
            return new_lore_repo().clone(
                use_shared_store=use_shared_store,
                shared_store_path=shared_store_path,
                **kwargs,
            )

    return create_repo_impl


def same_path(path1, path2):
    return os.path.abspath(path1) == os.path.abspath(path2)


def get_shared_store_info(repo: Lore) -> SpecificSharedStoreInfo:
    logger.info(f"Getting shared store info for {repo.shared_store_info()}")
    return repo.shared_store_info().stores[strip_protocol(repo.remote)]


def _get_shared_store_list(repo: Lore, path: str) -> SharedStoreListEntry:
    registry = repo.shared_store_list()
    logger.info(f"Getting shared store registry for {path} from {registry}")
    return registry.entries[path]


def enable_cache_payloads(repo: Lore) -> None:
    """Set `cache_payloads` in the repo's `[store]` table, so the file contents its commands
    write or fetch are kept in its store."""
    config_path = os.path.join(repo.dot_path(), "config.toml")
    with open(config_path, encoding="utf-8") as f:
        config = f.read()
    assert "[store]\n" in config, f"No [store] table in {config_path}"
    with open(config_path, "w", encoding="utf-8") as f:
        f.write(config.replace("[store]\n", "[store]\ncache_payloads = true\n", 1))


def verify_shared_store_repo(
    repo: Lore, shared_store_path: str, previous_data_size: int = 0
) -> int:
    dot_path = repo.dot_path()
    local_immutable_path = os.path.join(dot_path, "immutable")
    local_mutable_path = os.path.join(dot_path, "mutable")
    shared_index_path = os.path.join(shared_store_path, "immutable", "index")
    shared_mutable_path = os.path.join(shared_store_path, "mutable")

    assert os.path.isdir(dot_path), f"Lore repo was not initialized at {dot_path}"

    assert not os.path.exists(local_immutable_path), (
        f"A local immutable store should not have been created at {local_immutable_path}"
    )
    assert not os.path.exists(local_mutable_path), (
        f"A local mutable store should not have been created at {local_mutable_path}"
    )

    total_data_size = 0
    for root, dirs, files in os.walk(shared_index_path):
        total_data_size += sum(
            os.path.getsize(os.path.join(root, name)) for name in files
        )
    assert total_data_size > previous_data_size, (
        f"The shared store index at {shared_index_path} should have had contents with more than {previous_data_size} "
        f"bytes but instead it had {total_data_size} bytes"
    )

    assert os.path.isdir(shared_mutable_path), (
        f"A shared mutable store should have been created at {shared_mutable_path}"
    )

    return total_data_size


@pytest.mark.smoke
def test_create(new_lore_repo, scratch_dir):
    repo: Lore = new_lore_repo(create_repo=False)

    # Create a shared store which will implicitly get set as the default
    store1_containing_path = scratch_dir("store1")
    repo.shared_store_create(repo.remote, str(store1_containing_path))
    store1_path = per_url_store_path(str(store1_containing_path), repo.remote)

    assert os.path.exists(store1_path), f"{store1_path} was created but does not exist"

    assert get_shared_store_info(repo) == SpecificSharedStoreInfo(
        path=store1_path, exists=True
    )

    # Create a second shared store without making it the default
    store2_containing_path = scratch_dir("store2")
    repo.shared_store_create(
        repo.remote, str(store2_containing_path), make_default=False
    )
    store2_path = per_url_store_path(str(store2_containing_path), repo.remote)

    assert os.path.exists(store2_path), f"{store2_path} was created but does not exist"

    assert get_shared_store_info(repo) == SpecificSharedStoreInfo(
        path=store1_path, exists=True
    )

    # Create a shared store at the default location and let it be the default store.
    # The exact path varies based on the OS and the user, so just verify that it is different than the previous ones.
    repo.shared_store_create(repo.remote)

    default = get_shared_store_info(repo)
    assert not same_path(default.path, store1_path) and not same_path(
        default.path, store2_path
    ), f"Default Lore store path is {default.path} but should be a new shared store"

    assert os.path.exists(default.path), (
        f"{default.path} was created but does not exist"
    )

    # Create a second default location shared store with a different remote URL. Ensure that both defaults show up and are different.
    other_remote_name = "other_remote_name"

    repo.shared_store_create(other_remote_name, offline=True)

    shared_store_info = repo.shared_store_info()

    assert (
        shared_store_info.stores[other_remote_name].path
        != shared_store_info.stores[strip_protocol(repo.remote)].path
    )


@pytest.mark.smoke
def test_create_bad_remote(new_lore_repo):
    repo: Lore = new_lore_repo(create_repo=False)

    random_remote_name = repo.generate_random_name()

    with pytest.raises(BadSharedStoreRemoteUrl):
        repo.shared_store_create(random_remote_name)


@pytest.mark.smoke
def test_double_create(new_lore_repo, scratch_dir):
    repo: Lore = new_lore_repo(create_repo=False)

    # Create a shared store at the default path twice, ensuring the second one fails
    repo.shared_store_create(repo.remote)

    with pytest.raises(ExistingSharedStore):
        repo.shared_store_create(repo.remote)

    # Create a shared store at a custom path twice, ensuring the second one fails
    store_path = scratch_dir("double_created_store")
    repo.shared_store_create(repo.remote, str(store_path))

    with pytest.raises(ExistingSharedStore):
        repo.shared_store_create(repo.remote, str(store_path))


@pytest.mark.own_vfs(
    "checks the store in the .lore of a repository without a shared store, which a virtual clone always uses"
)
@pytest.mark.smoke
def test_create_repo(new_lore_repo):
    # Create the default shared store
    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    shared_store_path = get_shared_store_info(repo).path

    # Create a repo without the shared store and verify that a local immutable store is created
    repo: Lore = new_lore_repo()
    local_immutable_path = os.path.join(repo.dot_path(), "immutable")
    assert os.path.exists(local_immutable_path), (
        f"A local immutable store should have been created at {local_immutable_path}"
    )

    # Create a repo using the shared store and verify it used the correct immutable store
    repo: Lore = new_lore_repo(create_repo=False)
    repo.repository_create(use_shared_store=True)
    immutable_store_bytes = verify_shared_store_repo(repo, shared_store_path)

    # Add and commit a file and expect the shared store to have grown
    file_path = "file.txt"
    with repo.open_file(file_path, "w+") as file:
        file.writelines("Testing contents")
    repo.stage(file_path)
    repo.commit("Commit")
    verify_shared_store_repo(
        repo, shared_store_path, previous_data_size=immutable_store_bytes
    )


@pytest.mark.smoke
def test_create_repo_custom_default(new_lore_repo, scratch_dir):
    # Create a different default shared store
    repo: Lore = new_lore_repo(create_repo=False)
    default_store_base = str(scratch_dir("default_store"))
    repo.shared_store_create(repo.remote, default_store_base)
    default_store_path = per_url_store_path(default_store_base, repo.remote)

    # Create a repo using the default shared store and verify it used the correct immutable store
    repo: Lore = new_lore_repo(create_repo=False)
    repo.repository_create(use_shared_store=True)
    default_immutable_store_bytes = verify_shared_store_repo(repo, default_store_path)

    # Add and commit a file and expect the appropriate shared store to have grown
    file_path = "file.txt"
    with repo.open_file(file_path, "w+") as file:
        file.writelines("Testing contents")
    repo.stage(file_path)
    repo.commit("Commit")
    verify_shared_store_repo(
        repo, default_store_path, previous_data_size=default_immutable_store_bytes
    )


@pytest.mark.smoke
def test_create_repo_custom_non_default(new_lore_repo, scratch_dir, create_repo):
    # Create a non-default shared store
    repo: Lore = new_lore_repo(create_repo=False)
    non_default_store_base = str(scratch_dir("non_default_store"))
    repo.shared_store_create(repo.remote, non_default_store_base, make_default=False)

    # Create a repo using the non-default shared store and verify it used the correct immutable store
    repo = create_repo(use_shared_store=True, shared_store_path=non_default_store_base)

    non_default_store_path = per_url_store_path(non_default_store_base, repo.remote)
    non_default_immutable_store_bytes = verify_shared_store_repo(
        repo, non_default_store_path
    )

    # Add and commit a file and expect the appropriate shared store to have grown
    file_path = "file.txt"
    with repo.open_file(file_path, "w+") as file:
        file.writelines("Testing contents")
    repo.stage(file_path)
    repo.commit("Commit")
    verify_shared_store_repo(
        repo,
        non_default_store_path,
        previous_data_size=non_default_immutable_store_bytes,
    )


@pytest.mark.smoke
def test_create_repo_relative_path(new_lore_repo, scratch_dir, create_repo):
    # Create a non-default shared store
    repo: Lore = new_lore_repo(create_repo=False)
    non_default_store_path = str(scratch_dir("non_default_store"))
    repo.shared_store_create(repo.remote, non_default_store_path, make_default=False)

    # Work from a folder of the test's own, one level deeper than the repositories, so a relative
    # path to the store exists on every platform and names the store from that folder alone
    work = scratch_dir("relative_path_work", create=True) / "nested"
    work.mkdir()
    non_default_store_relative_path = os.path.relpath(non_default_store_path, work)

    # Create a repo using the non-default shared store by its relative path, run from that folder,
    # and verify it used the correct immutable store
    repo = create_repo(
        use_shared_store=True,
        shared_store_path=non_default_store_relative_path,
        cwd=str(work),
    )

    non_default_store_path = per_url_store_path(non_default_store_path, repo.remote)
    non_default_immutable_store_bytes = verify_shared_store_repo(
        repo, non_default_store_path
    )

    # Add and commit a file and expect the appropriate shared store to have grown
    file_path = "file.txt"
    with repo.open_file(file_path, "w+") as file:
        file.writelines("Testing contents")
    repo.stage(file_path)
    repo.commit("Commit")
    verify_shared_store_repo(
        repo,
        non_default_store_path,
        previous_data_size=non_default_immutable_store_bytes,
    )


@pytest.mark.smoke
def test_create_two_repos(new_lore_repo, create_repo):
    # Set up a shared store to be shared between two repos
    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    shared_store_path = get_shared_store_info(repo).path

    # Create two repos which will both use the default shared store
    repo1: Lore = create_repo(use_shared_store=True)
    size_after_repo1_create = verify_shared_store_repo(
        repo1, shared_store_path, previous_data_size=0
    )

    repo2: Lore = create_repo(use_shared_store=True)
    size_after_repo2_create = verify_shared_store_repo(
        repo2, shared_store_path, previous_data_size=size_after_repo1_create
    )

    # Without cache_payloads, the store keeps the entries of the file contents a commit writes but drops their payloads.
    enable_cache_payloads(repo1)
    enable_cache_payloads(repo2)

    # Create the contents of two files whose size in the immutable store will be much larger than the metadata associated with storing them.
    # The contents must not compress: a commit's metadata takes a few kilobytes of the store, and that varies by hundreds of bytes
    # with the store groups its hashes fall in, so compressible contents would be lost in that variation.
    file_name = "test_file.bin"
    large_file_contents = random.Random(0).randbytes(128 * 1024)
    other_large_file_contents = random.Random(1).randbytes(128 * 1024)

    # Add the same commit to both repo1 and repo2. The second identical commit should add less data to the immutable store because the fragments containing file contents are reused.
    repo1.write_commit_push("test commit", {file_name: large_file_contents})
    size_after_repo1_commit = verify_shared_store_repo(
        repo1, shared_store_path, previous_data_size=size_after_repo2_create
    )

    repo2.write_commit_push("test commit", {file_name: large_file_contents})
    size_after_repo2_identical_commit = verify_shared_store_repo(
        repo1, shared_store_path, previous_data_size=size_after_repo1_commit
    )

    assert (
        size_after_repo2_identical_commit - size_after_repo1_commit
        < size_after_repo1_commit - size_after_repo2_create
    )

    # Add a different commit to repo2. It should add more to the shared store size than the identical commit because its file contents require mostly new fragments to be added.
    repo2.write_commit_push("test commit 2", {file_name: other_large_file_contents})
    size_after_repo2_different_commit = verify_shared_store_repo(
        repo1,
        shared_store_path,
        previous_data_size=size_after_repo2_identical_commit,
    )

    assert (
        size_after_repo2_different_commit - size_after_repo2_identical_commit
        > size_after_repo2_identical_commit - size_after_repo1_commit
    )

    # Verify that both repos can recover their contents from the shared store.
    repo1.remove_file(file_name)
    repo1.reset(".")
    with repo1.open_file(file_name, "rb") as f:
        assert f.read() == large_file_contents

    repo2.remove_file(file_name)
    repo2.reset(".")
    with repo2.open_file(file_name, "rb") as f:
        assert f.read() == other_large_file_contents


@pytest.mark.smoke
def test_shared_store_remote_mismatch_rejected(new_lore_repo, scratch_dir):
    """If a store's recorded remote URL does not match the repo's (e.g. a
    hand-edited or corrupted shared_store.toml), loading it is rejected rather than
    serving another endpoint's data."""
    base = str(scratch_dir("mismatch"))
    repo: Lore = new_lore_repo(create_repo=False)
    repo.repository_create(use_shared_store=True, shared_store_path=base)

    config_path = os.path.join(per_url_store_path(base, repo.remote), CONFIG_TOML)
    with open(config_path, "r+") as f:
        contents = f.read().replace(strip_protocol(repo.remote), "some.other.host")
        f.seek(0)
        f.write(contents)
        f.truncate()

    with pytest.raises(WrongSharedStoreRemote):
        repo.status()


@pytest.mark.own_vfs("asserts what an ordinary instance's Lore directory holds")
@pytest.mark.smoke
def test_create_over_a_shared_store_of_another_remote_is_refused(
    new_lore_repo, scratch_dir
):
    """A create over a shared store whose config names another remote fails with
    `WrongSharedStoreRemote`, after it has written the instance's `id`, `instance` and
    `records` in the Lore directory at its path."""
    base = str(scratch_dir("other_remote"))
    first: Lore = new_lore_repo(create_repo=False)
    first.repository_create(use_shared_store=True, shared_store_path=base)
    config_path = os.path.join(per_url_store_path(base, first.remote), CONFIG_TOML)
    with open(config_path, "r+") as f:
        contents = f.read().replace(strip_protocol(first.remote), "some.other.host")
        f.seek(0)
        f.write(contents)
        f.truncate()
    second: Lore = new_lore_repo(create_repo=False)

    with pytest.raises(WrongSharedStoreRemote):
        second.repository_create(use_shared_store=True, shared_store_path=base)

    assert sorted(os.listdir(second.dot_path())) == ["id", "instance", "records"]


@pytest.mark.smoke
def test_create_repo_remote_different_but_correct(new_lore_repo, create_repo):
    # Create the shared store with a protocol-less url
    repo: Lore = new_lore_repo(create_repo=False)
    no_protocol_remote = strip_protocol(repo.remote)
    assert no_protocol_remote != repo.remote
    repo.shared_store_create(no_protocol_remote, offline=True)
    shared_store_path = get_shared_store_info(repo).path

    # Create a repo using the shared store and verify it succeeded despite having a slightly different URL
    repo: Lore = new_lore_repo(create_repo=False)
    repo.repository_create(use_shared_store=True)
    immutable_store_bytes = verify_shared_store_repo(repo, shared_store_path)


@pytest.mark.smoke
def test_registry(new_lore_repo, scratch_dir):
    repo: Lore = new_lore_repo(create_repo=False)

    # Create a shared store by creating a repository with --use-shared-store=true and ensure it's in the registry.
    expected_list = SharedStoreList()
    assert expected_list == repo.shared_store_list()

    repo.repository_create(use_shared_store=True)

    shared_store_path = to_posix(get_shared_store_info(repo).path).rstrip(
        "/shared_store"
    )
    expected_list.entries[shared_store_path] = SharedStoreListEntry(
        path=shared_store_path, remote_url=repo.remote.rstrip("/")
    )
    assert expected_list == repo.shared_store_list()

    # Create a shared store manually and ensure it's in the registry.
    additional_shared_store_path = scratch_dir(
        "additional_shared_store_path", create=True
    )
    repo.shared_store_create(repo.remote, str(additional_shared_store_path))

    # Get the shared store location including the formatted remote URL
    additional_shared_store_path = to_posix(
        os.path.join(
            additional_shared_store_path,
            repo.remote.strip("lore://").rstrip("/").replace(":", "_"),
        )
    )
    expected_list.entries[additional_shared_store_path] = SharedStoreListEntry(
        path=additional_shared_store_path,
        remote_url=repo.remote.rstrip("/"),
    )
    assert expected_list == repo.shared_store_list()

    repo.repository_info()

    # Also get the list of instances before and after adding a second repository
    expected_list.entries[shared_store_path].instances = [
        (AlwaysEqual(), to_posix(repo.path))
    ]
    expected_list.entries[additional_shared_store_path].instances = []
    assert expected_list == repo.shared_store_list(include_instances=True)


@pytest.mark.smoke
def test_shared_store_list_reports_the_vfs_of_an_instance(new_lore_repo):
    """The line of an ordinary instance over a shared store ends at its path, and
    its store's lists read `none` and `notMounted` for it. Where `LORE_TEST_VFS`
    makes the repository virtual, it lists with the run's VFS, mounted, in text
    and in JSON. `default` names the VFS the platform serves, which is none
    where it serves none."""
    repo: Lore = new_lore_repo(create_repo=False)
    repo.repository_create(use_shared_store=True)

    text, listed = shared_stores_listed_in_text_and_json(repo)
    assert_store_lists_instance(text, listed, repo.path, *listed_values_of(repo.vfs))


@pytest.mark.smoke
def test_deleted_shared_store(new_lore_repo, scratch_dir):
    """Deleting a repo's shared store out from under it surfaces as a missing
    store on the next command that loads the repo — the load path does not
    recreate it, only clone/create do."""
    store_base = str(scratch_dir("deleted_shared_store"))
    repo: Lore = new_lore_repo(create_repo=False)
    repo.repository_create(use_shared_store=True, shared_store_path=store_base)

    store_path = per_url_store_path(store_base, repo.remote)
    assert os.path.isdir(store_path)
    shutil.rmtree(store_path)

    with pytest.raises(MissingSharedStore):
        repo.status()


@pytest.mark.smoke
def test_set_and_get_automatic_shared_store(new_lore_repo):
    repo: Lore = new_lore_repo(create_repo=False)

    # Verify default is_automatic is false
    info = repo.shared_store_info()
    assert info.is_automatic is False, "is_automatic should default to false"

    # Enable automatic shared store usage
    repo.shared_store_set_use_automatically(True)

    # Verify is_automatic is now true
    info = repo.shared_store_info()
    assert info.is_automatic is True, "is_automatic should be true after enabling"

    # Disable automatic shared store usage
    repo.shared_store_set_use_automatically(False)

    # Verify is_automatic is now false
    info = repo.shared_store_info()
    assert info.is_automatic is False, "is_automatic should be false after disabling"


@pytest.mark.own_vfs(
    "checks the default store automatic use picks, where the run gives a virtual clone a store of its own"
)
@pytest.mark.smoke
def test_automatic_shared_store(new_lore_repo, create_repo):
    """With automatic usage enabled and no shared store yet, creating or cloning
    a repo creates the default-location shared store on demand instead of
    failing."""
    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_set_use_automatically(True)

    repo = create_repo()

    info = get_shared_store_info(repo)
    assert info.exists, "Automatic shared store should have been created on demand"
    verify_shared_store_repo(repo, info.path)


@pytest.mark.smoke
def test_create_repo_creates_missing_default_shared_store(new_lore_repo, create_repo):
    """Creating or cloning a repo with --use-shared-store and no explicit path
    creates the default-location shared store when none exists yet — the first
    repo for a given endpoint."""
    repo = create_repo(use_shared_store=True)

    info = get_shared_store_info(repo)
    assert info.exists, "Default shared store should have been auto-created"
    verify_shared_store_repo(repo, info.path)

    file_path = "file.txt"
    with repo.open_file(file_path, "w+") as file:
        file.writelines("Testing contents")
    repo.stage(file_path)
    repo.commit("Commit")

    status = parse_jsonl(repo.status(json=True), "repositoryStatusRevision")
    assert len(status) == 1 and status[0]["revisionNumber"] > 0
    verify_shared_store_repo(repo, info.path)


@pytest.mark.smoke
def test_untracked_clone_makes_no_shared_store(new_lore_repo, scratch_dir):
    """A clone with `--no-tracking` keeps its stores in memory, so it makes no shared store, even
    one it names that does not exist."""
    base = str(scratch_dir("untracked_clone_store"))
    repo: Lore = new_lore_repo()

    repo.clone(no_tracking=True, use_shared_store=True, shared_store_path=base)

    assert not os.path.exists(base), "the untracked clone made a shared store"


@pytest.mark.smoke
def test_create_repo_creates_store_for_new_endpoint(new_lore_repo, create_repo):
    """A shared store already registered for one endpoint must not stop a repo
    for a different endpoint from creating its own store. Reproduces the original
    multi-endpoint failure where the second endpoint reported a missing store."""
    other: Lore = new_lore_repo(create_repo=False)
    other_endpoint = "other.endpoint.example"
    other.shared_store_create(other_endpoint, offline=True)

    repo = create_repo(use_shared_store=True)

    info = repo.shared_store_info()
    real_endpoint = strip_protocol(repo.remote)
    assert info.stores[real_endpoint].exists, (
        "The new endpoint's shared store should have been auto-created"
    )
    assert info.stores[real_endpoint].path != info.stores[other_endpoint].path, (
        "Each endpoint must get its own shared store"
    )
    verify_shared_store_repo(repo, info.stores[real_endpoint].path)


@pytest.mark.smoke
def test_explicit_base_hosts_multiple_endpoints(
    new_lore_repo, scratch_dir, create_repo
):
    """An explicit --shared-store-path is a base directory holding a per-URL
    store, so a second endpoint pointed at the same base gets its own store
    rather than colliding with the first."""
    base = str(scratch_dir("multi_base"))

    other_endpoint = "other.endpoint.example"
    other: Lore = new_lore_repo(create_repo=False)
    other.shared_store_create(other_endpoint, path=base, offline=True)

    repo = create_repo(use_shared_store=True, shared_store_path=base)

    real_store = per_url_store_path(base, repo.remote)
    other_store = per_url_store_path(base, other_endpoint)
    assert real_store != other_store
    assert os.path.isdir(real_store), (
        f"This endpoint's store should have been auto-created at {real_store}"
    )
    assert os.path.isdir(other_store), "The other endpoint's store should still exist"
    verify_shared_store_repo(repo, real_store)


@pytest.mark.smoke
@pytest.mark.parametrize("legacy_config_file", [True, False])
def test_legacy_store_migrated_to_per_url_dir(
    new_lore_repo, scratch_dir, create_repo, legacy_config_file
):
    """A pre-per-URL store at <base>/shared_store whose recorded remote matches is
    moved into <base>/<remote>/shared_store on the next clone/create and loaded
    from there, rather than a new empty store being created alongside it."""
    base = str(scratch_dir("legacy_base"))

    seed: Lore = new_lore_repo(create_repo=False)
    seed.shared_store_create(seed.remote, path=base, make_default=False)

    per_url_store = per_url_store_path(base, seed.remote)
    legacy_store = os.path.join(base, "shared_store")
    shutil.move(per_url_store, legacy_store)
    assert not os.path.exists(per_url_store)
    assert os.path.isdir(legacy_store)
    if legacy_config_file:
        shutil.move(
            os.path.join(legacy_store, "shared_store.toml"),
            os.path.join(legacy_store, CONFIG_TOML),
        )

    repo = create_repo(use_shared_store=True, shared_store_path=base)

    assert os.path.isdir(per_url_store), "Legacy store should have been migrated"
    assert not os.path.exists(legacy_store), "Legacy store should have been moved"
    verify_shared_store_repo(repo, per_url_store)


@pytest.mark.smoke
def test_legacy_store_not_migrated_for_different_remote(
    new_lore_repo, scratch_dir, create_repo
):
    """A legacy <base>/shared_store recording a different remote is left in place;
    a fresh per-URL store is created for the repo's own remote alongside it."""
    base = str(scratch_dir("legacy_other_base"))

    other_remote = "other.remote.example"
    seed: Lore = new_lore_repo(create_repo=False)
    seed.shared_store_create(other_remote, path=base, make_default=False, offline=True)

    other_per_url_store = per_url_store_path(base, other_remote)
    legacy_store = os.path.join(base, "shared_store")
    shutil.move(other_per_url_store, legacy_store)
    assert os.path.isdir(legacy_store)

    repo = create_repo(use_shared_store=True, shared_store_path=base)

    real_store = per_url_store_path(base, repo.remote)
    assert real_store != legacy_store

    assert os.path.isdir(legacy_store), (
        "Mismatched legacy store should be left in place"
    )
    with open(os.path.join(legacy_store, CONFIG_TOML)) as f:
        assert other_remote in f.read(), (
            "Legacy store should be untouched and keep its own remote"
        )

    assert os.path.isdir(real_store), (
        "A new store should be created for the repo's own remote"
    )
    verify_shared_store_repo(repo, real_store)


@pytest.mark.smoke
def test_shared_store_clone_no_local_mutable(new_lore_repo):
    """Clone with --use-shared-store should not create a local .lore/mutable/ directory.
    The mutable store should live in the shared store's mutable/ directory."""
    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    shared_store_path = get_shared_store_info(repo).path

    # Clone using the shared store
    cloned: Lore = new_lore_repo(create_repo=False)
    cloned.repository_create(use_shared_store=True)

    local_mutable_path = os.path.join(cloned.dot_path(), "mutable")
    local_immutable_path = os.path.join(cloned.dot_path(), "immutable")
    global_mutable_path = os.path.join(shared_store_path, "mutable")

    assert not os.path.exists(local_mutable_path), (
        f"Local mutable/ should not exist at {local_mutable_path}"
    )
    assert not os.path.exists(local_immutable_path), (
        f"Local immutable/ should not exist at {local_immutable_path}"
    )
    assert os.path.isdir(global_mutable_path), (
        f"Global mutable/ should exist at {global_mutable_path}"
    )

    # Commit a file and verify mutable store data lands in shared store
    file_path = "test.txt"
    with cloned.open_file(file_path, "w+") as f:
        f.write("hello")
    cloned.stage(file_path)
    cloned.commit("test commit")

    # Use JSON status to verify the repo still works after commit
    status_output = cloned.status(json=True)
    status_events = parse_jsonl(status_output, "repositoryStatusRevision")
    assert len(status_events) == 1
    assert status_events[0]["revisionNumber"] > 0

    # Local mutable directory must still not exist after commit
    assert not os.path.exists(local_mutable_path), (
        "Local mutable/ should still not exist after commit"
    )


@pytest.mark.smoke
def test_shared_store_shared_mutable_cross_repo(new_lore_repo):
    """Two different repositories sharing a shared store should both use the
    shared mutable/ directory for their branch data. Verify via JSON status
    that both repos function correctly with the shared mutable store."""
    # Create shared store
    repo_a: Lore = new_lore_repo(create_repo=False)
    repo_a.shared_store_create(repo_a.remote)
    shared_store_path = get_shared_store_info(repo_a).path
    global_mutable_path = os.path.join(shared_store_path, "mutable")

    # Create two different repos, both using the shared store
    repo_a.repository_create(use_shared_store=True)
    repo_b: Lore = new_lore_repo(create_repo=False)
    repo_b.repository_create(use_shared_store=True)

    # Commit a file in each repo
    with repo_a.open_file("a.txt", "w+") as f:
        f.write("from A")
    repo_a.stage("a.txt")
    repo_a.commit("commit from A")

    with repo_b.open_file("b.txt", "w+") as f:
        f.write("from B")
    repo_b.stage("b.txt")
    repo_b.commit("commit from B")

    # Both repos should report valid status via JSON
    status_a = parse_jsonl(repo_a.status(json=True), "repositoryStatusRevision")
    assert len(status_a) == 1 and status_a[0]["revisionNumber"] > 0, (
        "Repo A should have a valid revision after commit"
    )

    status_b = parse_jsonl(repo_b.status(json=True), "repositoryStatusRevision")
    assert len(status_b) == 1 and status_b[0]["revisionNumber"] > 0, (
        "Repo B should have a valid revision after commit"
    )

    # Neither repo should have a local mutable store
    assert not os.path.exists(os.path.join(repo_a.dot_path(), "mutable"))
    assert not os.path.exists(os.path.join(repo_b.dot_path(), "mutable"))

    # The shared global mutable store should have data from both repos
    mutable_index_path = os.path.join(global_mutable_path, "index")
    assert os.path.isdir(mutable_index_path), (
        f"Global mutable store should have index at {mutable_index_path}"
    )


@pytest.mark.smoke
def test_shared_store_local_mutable_store_rejected(new_lore_repo, scratch_dir):
    """If a repository has a local mutable/ directory but is configured to use
    a shared store, loading it should fail with an error instructing the user to
    reclone."""
    store_containing_path = str(scratch_dir("gs_reject"))
    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote, store_containing_path)

    # Create a repo using the shared store
    repo: Lore = new_lore_repo(create_repo=False)
    repo.repository_create(
        use_shared_store=True, shared_store_path=store_containing_path
    )

    # Artificially create a local mutable/ directory to simulate
    # a pre-upgrade state
    local_mutable = os.path.join(repo.dot_path(), "mutable")
    os.makedirs(local_mutable)

    # Any command that loads the repository should fail
    with pytest.raises(LocalMutableStoreWithSharedStore):
        repo.status()


@pytest.mark.smoke
def test_shared_store_auto_upgrade_mutable_dir(new_lore_repo, scratch_dir):
    """If an existing shared store has no mutable/ directory (pre-upgrade),
    creating a new repository that uses it should auto-create the mutable/
    directory."""
    store_containing_path = str(scratch_dir("gs_upgrade"))
    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote, store_containing_path)
    shared_store_path = per_url_store_path(store_containing_path, repo.remote)

    # Remove the mutable/ directory to simulate a pre-upgrade shared store
    mutable_path = os.path.join(shared_store_path, "mutable")
    shutil.rmtree(mutable_path)
    assert not os.path.exists(mutable_path)

    # Creating a repo that uses the shared store should auto-create mutable/
    repo: Lore = new_lore_repo(create_repo=False)
    repo.repository_create(
        use_shared_store=True, shared_store_path=store_containing_path
    )

    assert os.path.isdir(mutable_path), (
        f"mutable/ directory should be auto-created at {mutable_path}"
    )

    # Verify the repo works correctly with the auto-created mutable store
    status_output = repo.status(json=True)
    status_events = parse_jsonl(status_output, "repositoryStatusRevision")
    assert len(status_events) == 1, "Repository should load successfully"


# --- Phase 5: Commit safety and sync strengthening ---


def create_shared_instances(new_lore_repo):
    """Helper: create two instances of the same repo sharing a shared store.

    Returns (repo_a, repo_b) where both share the same global mutable store.
    repo_a has one commit pushed so repo_b can clone from it.
    """
    repo_a: Lore = new_lore_repo(create_repo=False)
    repo_a.shared_store_create(repo_a.remote)

    repo_a.repository_create(use_shared_store=True)

    # Instance A needs at least one commit pushed so instance B can clone
    with repo_a.open_file("init.txt", "w+") as f:
        f.write("initial")
    repo_a.stage("init.txt")
    repo_a.commit("initial commit")
    repo_a.push()

    # Clone instance B from the same remote using the shared shared store
    repo_b: Lore = repo_a.clone(use_shared_store=True)

    return repo_a, repo_b


@pytest.mark.smoke
def test_commit_precondition_branch_advanced(new_lore_repo):
    """When instance A commits, instance B's subsequent commit must fail with
    BranchAdvanced because the branch latest pointer has moved."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)

    # Both instances stage changes
    with repo_a.open_file("a.txt", "w+") as f:
        f.write("from A")
    repo_a.stage("a.txt")

    with repo_b.open_file("b.txt", "w+") as f:
        f.write("from B")
    repo_b.stage("b.txt")

    # Instance A commits first — advances branch latest in shared store
    repo_a.commit("commit from A")

    # Instance B's commit must fail — branch latest moved
    with pytest.raises(BranchAdvanced):
        repo_b.commit("commit from B")


@pytest.mark.smoke
def test_commit_precondition_single_instance(new_lore_repo):
    """A single instance using a shared store should commit normally — the
    precondition check passes trivially when no other instance advances the
    branch."""
    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    repo.repository_create(use_shared_store=True)

    with repo.open_file("file.txt", "w+") as f:
        f.write("content")
    repo.stage("file.txt")
    repo.commit("first commit")

    # Verify commit succeeded via JSON status
    status = parse_jsonl(repo.status(json=True), "repositoryStatusRevision")
    assert len(status) == 1
    assert status[0]["revisionNumber"] > 0

    # Second commit should also work
    with repo.open_file("file2.txt", "w+") as f:
        f.write("more content")
    repo.stage("file2.txt")
    repo.commit("second commit")

    status = parse_jsonl(repo.status(json=True), "repositoryStatusRevision")
    assert status[0]["revisionNumber"] > 1


@pytest.mark.smoke
def test_sync_locally_advanced(new_lore_repo):
    """When instance A commits via the shared mutable store, instance B can
    sync to pick up the new revision without push/sync through the server.
    This should be a fast-forward, not a merge."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)

    # Instance A commits — advances branch latest in shared store
    with repo_a.open_file("a.txt", "w+") as f:
        f.write("from A")
    repo_a.stage("a.txt")
    repo_a.commit("commit from A")

    # Get instance A's revision number for comparison
    status_a = parse_jsonl(repo_a.status(json=True), "repositoryStatusRevision")
    rev_a = status_a[0]["revisionNumber"]

    # Instance B syncs — should fast-forward to instance A's commit
    repo_b.sync()

    # Instance B should now be at the same revision as A
    status_b = parse_jsonl(repo_b.status(json=True), "repositoryStatusRevision")
    assert status_b[0]["revision"] == status_a[0]["revision"], (
        "Instance B should have fast-forwarded to instance A's revision"
    )


@pytest.mark.smoke
def test_full_recovery_flow(new_lore_repo):
    """Full recovery flow: instance A commits → instance B's commit fails →
    instance B unstages → syncs → re-stages → commits successfully."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)

    # Both instances stage changes
    with repo_a.open_file("a.txt", "w+") as f:
        f.write("from A")
    repo_a.stage("a.txt")

    with repo_b.open_file("b.txt", "w+") as f:
        f.write("from B")
    repo_b.stage("b.txt")

    # Instance A commits first
    repo_a.commit("commit from A")

    # Instance B's commit fails
    with pytest.raises(BranchAdvanced):
        repo_b.commit("commit from B")

    # Recovery: unstage → sync → re-stage → commit
    repo_b.unstage("b.txt")
    repo_b.sync()

    # After sync, instance B should be at instance A's revision
    status_b = parse_jsonl(repo_b.status(json=True), "repositoryStatusRevision")
    status_a = parse_jsonl(repo_a.status(json=True), "repositoryStatusRevision")
    assert status_b[0]["revision"] == status_a[0]["revision"]

    # Re-stage and commit should succeed now
    repo_b.stage("b.txt")
    repo_b.commit("commit from B after recovery")

    # Instance B should be ahead of instance A
    status_b = parse_jsonl(repo_b.status(json=True), "repositoryStatusRevision")
    assert status_b[0]["revisionNumber"] > status_a[0]["revisionNumber"]


@pytest.mark.smoke
def test_shared_instance_clone(new_lore_repo):
    """Cloning a second instance of the same repo with --use-shared-store
    should work even though the branch already exists in the shared mutable
    store."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)

    # Both instances should show valid status
    status_a = parse_jsonl(repo_a.status(json=True), "repositoryStatusRevision")
    status_b = parse_jsonl(repo_b.status(json=True), "repositoryStatusRevision")
    assert len(status_a) == 1
    assert len(status_b) == 1

    # Both should be on the same branch
    assert status_a[0]["branch"] == status_b[0]["branch"]

    # Instance B should see instance A's branches via shared mutable store
    branch_output = repo_b.run(["branch", "list"], json=True)
    branch_entries = parse_jsonl(branch_output, "branchListEntry")
    local_branch_names = [
        e["name"] for e in branch_entries if e.get("location") == "local"
    ]
    assert "main" in local_branch_names


@pytest.mark.smoke
def test_sync_locally_advanced_offline(new_lore_repo):
    """When instance A commits via the shared mutable store, instance B can
    sync to pick up the new revision even in offline mode — the revision data
    is already in the shared immutable store, so no server is needed."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)

    # Instance A commits offline — fragments go to the shared immutable store
    # without any remote involvement, so instance B can sync offline too.
    with repo_a.open_file("a.txt", "w+") as f:
        f.write("from A")
    repo_a.stage("a.txt", offline=True)
    repo_a.commit("commit from A", offline=True)

    status_a = parse_jsonl(repo_a.status(json=True), "repositoryStatusRevision")

    # Instance B syncs in offline mode — should fast-forward using local_latest.
    # All data is in the shared shared store, no server needed.
    repo_b.sync(offline=True)

    # Instance B should now be at the same revision as A
    status_b = parse_jsonl(repo_b.status(json=True), "repositoryStatusRevision")
    assert status_b[0]["revision"] == status_a[0]["revision"], (
        "Instance B should have fast-forwarded to instance A's revision in offline mode"
    )


@pytest.mark.smoke
def test_sync_locally_advanced_remains_divergent(new_lore_repo):
    """After a local fast-forward sync (picking up another instance's commit),
    the branch status should remain divergent from the remote — isLocalAhead=1.
    After push, it should reset to convergent — isLocalAhead=0."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)

    # Instance A commits (not pushed) — advances branch latest in shared store
    with repo_a.open_file("a.txt", "w+") as f:
        f.write("from A")
    repo_a.stage("a.txt")
    repo_a.commit("commit from A")

    # Instance B syncs — fast-forwards to A's unpushed commit
    repo_b.sync()

    # Instance B should see isLocalAhead=1 — local branch has revisions remote doesn't
    status_b = parse_jsonl(repo_b.status(json=True), "repositoryStatusRevision")
    assert status_b[0]["isLocalAhead"] == 1, (
        "After local sync, branch should be ahead of remote (isLocalAhead=1)"
    )

    # Push from instance B to sync with remote
    repo_b.push()

    # Now isLocalAhead should be 0
    status_b = parse_jsonl(repo_b.status(json=True), "repositoryStatusRevision")
    assert status_b[0]["isLocalAhead"] == 0, (
        "After push, branch should be in sync with remote (isLocalAhead=0)"
    )


# --- Phase 6: Branch checkout awareness ---


@pytest.mark.smoke
def test_branch_switch_warns_multiple_instance(new_lore_repo):
    """When instance B switches to a branch that instance A already has checked
    out, a branchMultipleInstance event should be emitted containing instance A's
    ID and path."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)

    # Both start on main. Create a feature branch in instance A.
    repo_a.run(["branch", "create", "feature-branch"])

    # Instance B switches to the same feature branch — should get a warning
    output = repo_b.run(["branch", "switch", "feature-branch"], json=True)
    events = parse_jsonl(output, "branchMultipleInstance")

    assert len(events) == 1, (
        f"Expected exactly one branchMultipleInstance event, got {len(events)}"
    )
    assert len(events[0]["instanceIds"]) == 1, (
        "Expected one other instance in the warning"
    )
    assert len(events[0]["instancePaths"]) == 1, (
        "Expected one instance path in the warning"
    )
    # The path should point to instance A's working directory
    assert to_posix(repo_a.path) in events[0]["instancePaths"][0], (
        f"Expected instance A's path ({repo_a.path}) in warning, "
        f"got {events[0]['instancePaths'][0]}"
    )


@pytest.mark.smoke
def test_branch_switch_no_self_warning(new_lore_repo):
    """Switching branches on a single instance should not produce a
    branchMultipleInstance event — the check excludes self."""
    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    repo.repository_create(use_shared_store=True)

    with repo.open_file("file.txt", "w+") as f:
        f.write("content")
    repo.stage("file.txt")
    repo.commit("initial commit")
    repo.push()

    repo.run(["branch", "create", "solo-branch"])

    # Switch back to main — only this instance exists, no warning expected
    output = repo.run(["branch", "switch", "main"], json=True)
    events = parse_jsonl(output, "branchMultipleInstance")

    assert len(events) == 0, (
        f"Expected no branchMultipleInstance event for single instance, got {len(events)}"
    )


@pytest.mark.own_vfs("deletes an instance's directory to leave it stale, which a virtual clone's mount holds")
@pytest.mark.smoke
def test_branch_switch_stale_instance_no_warning(new_lore_repo):
    """If the other instance's directory has been deleted (stale), the
    branchMultipleInstance event should not include it."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)

    # Instance A creates and switches to a feature branch
    repo_a.run(["branch", "create", "stale-test-branch"])

    # Delete instance A's directory to make it stale
    import shutil

    shutil.rmtree(repo_a.path)

    # Instance B switches to the same branch — stale instance should be skipped
    output = repo_b.run(["branch", "switch", "stale-test-branch"], json=True)
    events = parse_jsonl(output, "branchMultipleInstance")

    assert len(events) == 0, (
        f"Expected no branchMultipleInstance event for stale instance, got {len(events)}"
    )


# --- Phase 7: CLI commands ---


@pytest.mark.smoke
def test_instance_list_shows_current(new_lore_repo):
    """instance list on a single shared-store repo should show exactly one
    instance with the current path and branch, not marked as stale."""

    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    repo.repository_create(use_shared_store=True)

    with repo.open_file("file.txt", "w+") as f:
        f.write("content")
    repo.stage("file.txt")
    repo.commit("initial commit")

    output = repo.run(["repository", "instance", "list"], json=True)
    instances = parse_jsonl(output, "repositoryInstance")

    assert len(instances) == 1, f"Expected 1 instance, got {len(instances)}"
    assert to_posix(instances[0]["path"]) == to_posix(repo.path)
    assert instances[0]["stale"] == 0
    assert instances[0]["branchName"] == "main"
    assert instances[0]["revision"] != "0" * 64


@pytest.mark.own_vfs("deletes an instance's directory to leave it stale, which a virtual clone's mount holds")
@pytest.mark.smoke
def test_instance_list_and_prune(new_lore_repo):
    """Create two instances, verify list shows both. Delete one, verify it
    shows as stale. Prune, verify prune event emitted. List again, verify
    only one remains."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)

    # List should show both instances
    output = repo_a.run(["repository", "instance", "list"], json=True)
    instances = parse_jsonl(output, "repositoryInstance")
    assert len(instances) == 2, f"Expected 2 instances, got {len(instances)}"
    paths = [to_posix(i["path"]) for i in instances]
    assert to_posix(repo_a.path) in paths
    assert to_posix(repo_b.path) in paths

    # Delete instance B's directory
    shutil.rmtree(repo_b.path)

    # List should show B as stale
    output = repo_a.run(["repository", "instance", "list"], json=True)
    instances = parse_jsonl(output, "repositoryInstance")
    assert len(instances) == 2
    stale_instances = [i for i in instances if i["stale"] != 0]
    assert len(stale_instances) == 1
    assert to_posix(stale_instances[0]["path"]) == to_posix(repo_b.path)

    # Prune should emit one instance event for the pruned entry
    output = repo_a.run(["repository", "instance", "prune"], json=True)
    pruned = parse_jsonl(output, "repositoryInstance")
    assert len(pruned) == 1, f"Expected 1 pruned instance, got {len(pruned)}"
    assert to_posix(pruned[0]["path"]) == to_posix(repo_b.path)

    # List should now show only instance A
    output = repo_a.run(["repository", "instance", "list"], json=True)
    instances = parse_jsonl(output, "repositoryInstance")
    assert len(instances) == 1
    assert to_posix(instances[0]["path"]) == to_posix(repo_a.path)
    assert instances[0]["stale"] == 0


@pytest.mark.smoke
def test_instance_prune_nothing_to_prune(new_lore_repo):
    """Prune with no stale instances should produce no instance events."""

    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    repo.repository_create(use_shared_store=True)

    output = repo.run(["repository", "instance", "prune"], json=True)
    pruned = parse_jsonl(output, "repositoryInstance")
    assert len(pruned) == 0, f"Expected no pruned instances, got {len(pruned)}"


SWFS_CONFIG = '[vfs]\nvfs_type = "Swfs"\n'
FUSE_CONFIG = '[vfs]\nvfs_type = "Fuse"\n'
NON_SWFS_CONFIG = '[vfs]\nvfs_type = "None"\n'


def plant_external_instance(
    global_dir_name: str, repo: Lore, config: str, missing_root: str | None = None
):
    """Write an external `.lore` directory for the instance of `repo`, with
    `config` as its config, where the Lore service keeps the one of a virtual
    instance. With a config that names a VFS, `repo` stands in for a virtual
    instance that no service has mounted. A planted instance needs no VFS, so
    the test also runs on a platform without that VFS. With `missing_root`,
    `external-root` then names that missing directory, so the instance's
    external directory reads as unknown, as while a root's volume isn't
    mounted."""
    instance_id = get_instance_id(repo.repository_info())
    assert instance_id is not None
    external_dot_lore = os.path.join(
        external_root(global_dir_name), instance_id, ".lore"
    )
    os.makedirs(external_dot_lore)
    with open(os.path.join(external_dot_lore, "config.toml"), "w") as f:
        f.write(config)
    if missing_root is not None:
        assert not os.path.exists(missing_root)
        with open(os.path.join(global_dir_name, "data", "external-root"), "w") as f:
            f.write(
                f"path = '{missing_root}'\nid = \"{uuid.uuid4().hex}\"\ngeneration = 1\n"
            )


@pytest.mark.own_vfs("plants an SWFS instance's external directory and deletes its path, which a virtual clone's own external directory and mount hold")
@pytest.mark.smoke
@pytest.mark.parametrize("leave_mount_point", [False, True])
def test_instance_prune_keeps_unmounted_swfs_instance(
    new_lore_repo, global_dir_name, leave_mount_point
):
    """Without the service, an SWFS instance's path is absent or an empty mount
    point. Its external `.lore` shows the instance still exists, so prune keeps
    it and list reports it as live, with its anchors intact."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    plant_external_instance(global_dir_name, repo_b, SWFS_CONFIG)

    shutil.rmtree(repo_b.path)
    if leave_mount_point:
        os.makedirs(repo_b.path)

    output = repo_a.run(["repository", "instance", "prune"], json=True)
    pruned = parse_jsonl(output, "repositoryInstance")
    assert len(pruned) == 0, f"Expected no pruned instances, got {pruned}"

    output = repo_a.run(["repository", "instance", "list"], json=True)
    instances = parse_jsonl(output, "repositoryInstance")
    by_path = {to_posix(i["path"]): i for i in instances}
    assert to_posix(repo_b.path) in by_path
    swfs_instance = by_path[to_posix(repo_b.path)]
    assert swfs_instance["stale"] == 0
    assert swfs_instance["branchName"] == "main"
    assert swfs_instance["revision"] != "0" * 64


@pytest.mark.own_vfs("plants a virtual instance's external directory and empties its path, which a virtual clone's own external directory and mount hold")
@pytest.mark.smoke
def test_an_instance_whose_external_root_is_missing_is_kept_and_its_path_refused(
    new_lore_repo, global_dir_name, scratch_dir
):
    """While `external-root` names a missing directory, a virtual instance whose
    mount point is empty reads as unknown: prune keeps it, listing reports it
    active, switching to its branch warns about it, and a clone at its path is
    refused with exit code 3 and writes nothing there."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    repo_a.run(["branch", "create", "feature-branch"])
    plant_external_instance(
        global_dir_name,
        repo_b,
        SWFS_CONFIG,
        missing_root=str(scratch_dir("missing-root")),
    )
    shutil.rmtree(repo_b.path)
    os.makedirs(repo_b.path)

    output = repo_a.run(["repository", "instance", "prune"], json=True)
    assert parse_jsonl(output, "repositoryInstance") == []

    output = repo_a.run(["repository", "instance", "list"], json=True)
    by_path = {
        to_posix(i["path"]): i for i in parse_jsonl(output, "repositoryInstance")
    }
    assert by_path[to_posix(repo_b.path)]["stale"] == 0

    output = repo_a.run(["branch", "switch", "main"], json=True)
    [warning] = parse_jsonl(output, "branchMultipleInstance")
    assert any(to_posix(repo_b.path) in path for path in warning["instancePaths"])

    with pytest.raises(LoreException) as refused:
        repo_a.clone(path=repo_b.path, use_shared_store=True)
    assert refused.value.returncode == 3
    assert os.listdir(repo_b.path) == []


@pytest.mark.own_vfs("deletes an instance's directory to leave it stale, which a virtual clone's mount holds")
@pytest.mark.smoke
def test_instance_prune_removes_instance_with_non_swfs_external_dir(
    new_lore_repo, global_dir_name
):
    """An external `.lore` whose config is not SWFS is no evidence the instance
    still exists, so a missing path is pruned as usual."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    plant_external_instance(global_dir_name, repo_b, NON_SWFS_CONFIG)

    shutil.rmtree(repo_b.path)

    output = repo_a.run(["repository", "instance", "prune"], json=True)
    pruned = parse_jsonl(output, "repositoryInstance")
    assert len(pruned) == 1, f"Expected 1 pruned instance, got {pruned}"
    assert to_posix(pruned[0]["path"]) == to_posix(repo_b.path)


@pytest.mark.own_vfs("plants an instance's external directory, which a virtual instance's own external directory holds")
@pytest.mark.smoke
def test_instance_list_marks_an_instance_whose_vfs_cannot_be_read(
    new_lore_repo, global_dir_name
):
    """An instance whose external config can't be parsed is still listed, and not
    as stale: its line ends with `(vfs unreadable)`, its JSON entry reads
    `unreadable`, and a log event names the instance."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    plant_external_instance(global_dir_name, repo_b, "this is not toml = = =")

    text = repo_a.repository_instance_list()
    line = listed_instance_line(text, repo_b.path)
    assert line.endswith(" (vfs unreadable)"), text

    listed = repo_a.repository_instance_list(json=True)
    entry = listed_instance_entry(listed, repo_b.path)
    assert (entry["vfsType"], entry["stale"]) == ("unreadable", 0), entry
    instance_id = line.split()[0]
    logged = [event["message"] for event in parse_jsonl(listed, "log")]
    assert [message for message in logged if instance_id in message], logged


@pytest.mark.smoke
@pytest.mark.parametrize(
    "vfs, config", [("swfs", SWFS_CONFIG), ("fuse", FUSE_CONFIG)], ids=["swfs", "fuse"]
)
def test_shared_store_list_reports_a_virtual_instance_no_service_has_mounted(
    new_lore_repo, global_dir_name, background_lore_service, vfs, config
):
    """A listing of the shared stores with their instances lists a virtual
    instance that no service has mounted with the VFS its external directory
    names, SWFS or FUSE. A running service that did not mount it lists it as not
    mounted. Once the service has stopped, the listing runs in its own process,
    which lists it with an unknown mount state. An ordinary instance over the
    same store lists as not mounted both times.

    The external directory is planted once the service runs, so the service
    never mounts the instance. Both listings run with relaying off: the listing
    goes to a service that is already running."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    plant_external_instance(global_dir_name, repo_b, config)

    text, in_service = shared_stores_listed_in_text_and_json(repo_a)
    assert_store_lists_instance(text, in_service, repo_b.path, vfs, "notMounted")
    assert_store_lists_instance(text, in_service, repo_a.path, "none", "notMounted")

    repo_a.service_stop()
    text, in_process = shared_stores_listed_in_text_and_json(repo_a)
    assert_store_lists_instance(text, in_process, repo_b.path, vfs, "unknown")
    assert_store_lists_instance(text, in_process, repo_a.path, "none", "notMounted")


@pytest.mark.smoke
def test_shared_store_list_run_by_a_service_marks_an_instance_whose_vfs_cannot_be_read(
    new_lore_repo, global_dir_name, background_lore_service
):
    """A running service lists an instance whose external config can't be parsed
    as `unreadable` and not mounted. The caller receives the service's warning
    that names the instance. The warning comes before the `sharedStoreList`
    event."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    plant_external_instance(global_dir_name, repo_b, "this is not toml = = =")

    text, listed = shared_stores_listed_in_text_and_json(repo_a)
    instance_id = assert_store_lists_instance(
        text, listed, repo_b.path, "unreadable", "notMounted"
    )
    warnings = assert_warnings_precede_event(listed, "sharedStoreList")
    assert [message for message in warnings if instance_id in message], warnings


@pytest.mark.runs_in_process("asserts the mount state a listing outside a service reports")
@pytest.mark.smoke
def test_shared_store_list_reports_an_unknown_vfs_for_an_instance_whose_path_is_gone(
    new_lore_repo,
):
    """A listing outside a service still lists an ordinary instance whose
    directory is gone, with an unknown VFS and an unknown mount state. Nothing
    names a VFS for it and nothing is at its path, so it may have been a virtual
    instance. Its line carries no words after the path."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    shutil.rmtree(repo_b.path)

    text, listed = shared_stores_listed_in_text_and_json(repo_a)
    assert_store_lists_instance(text, listed, repo_b.path, "unknown", "unknown")
    assert_store_lists_instance(text, listed, repo_a.path, "none", "notMounted")


@pytest.mark.runs_in_process("asserts the mount state a listing outside a service reports")
@pytest.mark.smoke
def test_shared_store_list_marks_an_instance_whose_vfs_cannot_be_read(
    new_lore_repo, global_dir_name
):
    """An instance whose external config can't be parsed is still listed with its
    store: its line ends with `(vfs unreadable)`, and its store's lists read
    `unreadable` for it. A warning names the instance. The warning comes before
    the `sharedStoreList` event."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    plant_external_instance(global_dir_name, repo_b, "this is not toml = = =")

    text, listed = shared_stores_listed_in_text_and_json(repo_a)
    instance_id = assert_store_lists_instance(
        text, listed, repo_b.path, "unreadable", "unknown"
    )
    assert_store_lists_instance(text, listed, repo_a.path, "none", "notMounted")
    warnings = assert_warnings_precede_event(listed, "sharedStoreList")
    assert [message for message in warnings if instance_id in message], warnings


@pytest.mark.runs_in_process("asserts the mount state a listing outside a service reports")
@pytest.mark.smoke
def test_shared_store_list_warns_once_while_the_external_root_is_missing(
    new_lore_repo, global_dir_name, scratch_dir
):
    """While `external-root` names a missing directory, Lore can't read the VFS of
    any instance. The listing lists each instance as `unreadable`, and sends one
    warning for them all, not one for each. The warning counts the two
    instances. It comes before the `sharedStoreList` event."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    plant_external_instance(
        global_dir_name,
        repo_b,
        SWFS_CONFIG,
        missing_root=str(scratch_dir("missing-root")),
    )

    text, listed = shared_stores_listed_in_text_and_json(repo_a)
    for repo in (repo_a, repo_b):
        assert_store_lists_instance(text, listed, repo.path, "unreadable", "unknown")
    warnings = assert_warnings_precede_event(listed, "sharedStoreList")
    assert len(warnings) == 1, warnings
    assert " 2 instance(s)" in warnings[0], warnings


@pytest.mark.own_vfs("plants an instance's external directory, which a virtual instance's own external directory holds")
@pytest.mark.smoke
def test_shared_store_list_that_fails_still_sends_its_counted_warning(
    new_lore_repo, global_dir_name, scratch_dir
):
    """A listing that fails at a later store still sends the one warning that
    counts the instances whose VFS it couldn't read in the stores before it:
    two here.

    `external-root` names a missing directory, so the listing counts both
    instances of the first store. The second entry of the registry names a file
    where a store would be, so the listing fails there."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    plant_external_instance(
        global_dir_name,
        repo_b,
        SWFS_CONFIG,
        missing_root=str(scratch_dir("missing-root")),
    )
    register_a_file_as_a_shared_store(global_dir_name)

    output = repo_a.run(
        ["shared-store", "list", "--include-instances", "true"],
        json=True,
        check=False,
    )
    complete = parse_complete_json(output)
    assert complete is not None, output
    assert complete["status"] == INTERNAL_ERROR_CODE, output
    assert complete["error"]["errorCode"] == INTERNAL_ERROR_CODE, output
    assert parse_jsonl(output, "sharedStoreList") == [], output
    warnings = warning_messages(parse_jsonl_events(output))
    assert len(warnings) == 1, output
    assert " 2 instance(s)" in warnings[0], output


@pytest.mark.smoke
def test_config_get_remote_url(new_lore_repo):
    """config get remote_url should return the repository's remote URL."""

    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    repo.repository_create(use_shared_store=True)

    output = repo.run(["repository", "config", "get", "remote_url"], json=True)
    events = parse_jsonl(output, "repositoryConfigGet")
    assert len(events) == 1
    assert events[0]["key"] == "remote_url"
    assert events[0]["value"] != ""
    # The value should match the remote URL used during creation
    assert repo.remote.rstrip("/") in events[0]["value"]


@pytest.mark.smoke
def test_config_get_invalid_key(new_lore_repo):
    """config get with an invalid key should fail."""

    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    repo.repository_create(use_shared_store=True)

    output = repo.run(
        ["repository", "config", "get", "nonexistent_key"], json=True, check=False
    )
    complete = parse_jsonl(output, "complete")
    assert len(complete) == 1
    assert complete[0]["status"] != 0, "config get with invalid key should fail"


@pytest.mark.own_vfs("moves an instance's directory, which a virtual clone's mount holds; a virtual clone moves with instance move")
@pytest.mark.smoke
def test_update_path_after_move(new_lore_repo, scratch_dir):
    """After moving an instance directory, update-path should update the stored
    path so instance list reflects the new location."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)

    # Move instance B to a new location
    new_path = str(scratch_dir("moved_instance"))
    shutil.move(repo_b.path, new_path)

    # Create a new Lore wrapper pointing to the moved location
    moved_repo = Lore(
        lore_executable_path=repo_b.lore_executable_path,
        path=new_path,
        name=repo_b.name,
        base_env=repo_b.base_env,
        create_repo=False,
    )

    # Before update-path, instance list from A shows old path (now stale)
    output = repo_a.run(["repository", "instance", "list"], json=True)
    instances = parse_jsonl(output, "repositoryInstance")
    b_instances = [i for i in instances if to_posix(i["path"]) == to_posix(repo_b.path)]
    assert len(b_instances) == 1
    assert b_instances[0]["stale"] != 0

    # Run update-path from the moved instance
    moved_repo.run(["repository", "update-path"])

    # Now instance list from A should show the new path, not stale
    output = repo_a.run(["repository", "instance", "list"], json=True)
    instances = parse_jsonl(output, "repositoryInstance")
    new_path_instances = [
        i for i in instances if to_posix(i["path"]) == to_posix(new_path)
    ]
    assert len(new_path_instances) == 1
    assert new_path_instances[0]["stale"] == 0
    # Old path should no longer appear
    old_path_instances = [
        i for i in instances if to_posix(i["path"]) == to_posix(repo_b.path)
    ]
    assert len(old_path_instances) == 0


@pytest.mark.own_vfs("moves an instance's directory away to leave it stale, which a virtual clone's mount holds")
@pytest.mark.smoke
def test_clone_keeps_a_stale_instance_and_its_state(new_lore_repo):
    """Cloning with --use-shared-store prunes no stale instance: an instance
    whose path the clone can't see keeps its registration, branch and revision,
    and opens again once its path is back."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    instance_b = get_instance_id(repo_b.repository_info())
    assert instance_b is not None

    def listed_b(repo):
        output = repo.run(["repository", "instance", "list"], json=True)
        listed = [
            i
            for i in parse_jsonl(output, "repositoryInstance")
            if to_posix(i["path"]) == to_posix(repo_b.path)
        ]
        assert len(listed) == 1, listed
        return listed[0]["branchName"], listed[0]["revision"]

    before = listed_b(repo_a)
    assert before[0] == "main"

    # Hide instance B, as another container's mount namespace does
    hidden = repo_b.path + "-hidden"
    os.rename(repo_b.path, hidden)
    try:
        repo_c = repo_a.clone(use_shared_store=True)

        output = repo_c.run(["repository", "instance", "list"], json=True)
        instances = parse_jsonl(output, "repositoryInstance")
        paths = [to_posix(i["path"]) for i in instances]
        assert to_posix(repo_a.path) in paths
        assert to_posix(repo_c.path) in paths
        stale = [i for i in instances if i["stale"] != 0]
        assert [to_posix(i["path"]) for i in stale] == [to_posix(repo_b.path)], (
            "the clone must leave the instance it can't see registered"
        )
        assert listed_b(repo_c) == before, "the instance keeps its branch and revision"
    finally:
        os.rename(hidden, repo_b.path)

    repo_b.status()
    assert listed_b(repo_b) == before
    output = repo_a.run(["repository", "instance", "list"], json=True)
    instances = parse_jsonl(output, "repositoryInstance")
    assert all(i["stale"] == 0 for i in instances), instances


@pytest.mark.own_vfs("deletes an instance's directory to leave it stale, which a virtual clone's mount holds")
@pytest.mark.smoke
def test_instance_prune_dry_run_reports_and_removes_nothing(new_lore_repo):
    """`repository instance prune --dry-run` names the stale instance it would
    prune, says so in those words, and leaves it registered for a prune to
    remove."""
    repo_a, repo_b = create_shared_instances(new_lore_repo)
    shutil.rmtree(repo_b.path)

    output = repo_a.run(["repository", "instance", "prune"], json=True, dry_run=True)
    reported = parse_jsonl(output, "repositoryInstance")
    assert [to_posix(i["path"]) for i in reported] == [to_posix(repo_b.path)]

    text = repo_a.run(["repository", "instance", "prune"], dry_run=True)
    assert "Would prune 1 stale instance(s)" in text, text
    assert "  Would prune " in text, text
    assert "Pruned" not in text, text

    output = repo_a.run(["repository", "instance", "list"], json=True)
    instances = parse_jsonl(output, "repositoryInstance")
    stale = [i for i in instances if i["stale"] != 0]
    assert [to_posix(i["path"]) for i in stale] == [to_posix(repo_b.path)], (
        "a dry run must leave the stale instance registered"
    )

    text = repo_a.run(["repository", "instance", "prune"])
    assert "Pruned 1 stale instance(s)" in text, text
    output = repo_a.run(["repository", "instance", "list"], json=True)
    instances = parse_jsonl(output, "repositoryInstance")
    assert [to_posix(i["path"]) for i in instances] == [to_posix(repo_a.path)]


@pytest.mark.smoke
def test_backwards_compatible_with_old_location(new_lore_repo, scratch_dir):
    # Create a shared store at a non-default location
    repo: Lore = new_lore_repo(create_repo=False)
    non_default_store_path = str(scratch_dir("legacy_store_old_location"))
    repo.shared_store_create(repo.remote, non_default_store_path)
    shared_store_path = get_shared_store_info(repo).path

    # Move the shared store to the old global store location
    legacy_global_store_path = shared_store_path.replace("data/stores/", "data/")

    shutil.move(shared_store_path, legacy_global_store_path)

    # Create a repo using the shared store and verify it correctly found the legacy global_store directory
    repo: Lore = new_lore_repo(create_repo=False)
    repo.repository_create(
        use_shared_store=True, shared_store_path=non_default_store_path
    )
    immutable_store_bytes = verify_shared_store_repo(repo, legacy_global_store_path)

    # Modify the repo's config file to use the old global_store* field names
    with repo.open_file(os.path.join(repo.dot_path(), "config.toml"), mode="r+") as f:
        modified_contents = (
            f.read()
            .replace("shared_store_to_use", "global_store_to_use")
            .replace("use_shared_store", "use_global_store")
            .replace("shared_store_path", "global_store_path")
        )
        f.seek(0)
        f.write(modified_contents)
        f.truncate()

    # Add and commit a file and expect the shared store to have grown
    file_path = "file.txt"
    with repo.open_file(file_path, "w+") as file:
        file.writelines("Testing contents")
    repo.stage(file_path)
    repo.commit("Commit")
    verify_shared_store_repo(
        repo, legacy_global_store_path, previous_data_size=immutable_store_bytes
    )


@pytest.mark.smoke
def test_backwards_compatible_with_global_store(new_lore_repo, scratch_dir):
    # Create a shared store at a non-default location
    repo: Lore = new_lore_repo(create_repo=False)
    non_default_store_path = str(scratch_dir("legacy_store"))
    repo.shared_store_create(repo.remote, non_default_store_path)
    shared_store_path = get_shared_store_info(repo).path

    # Move the shared store to the old global store location
    legacy_global_store_path = (
        shared_store_path.replace("data/stores/", "data/").removesuffix("shared_store")
        + "global_store"
    )
    shutil.move(shared_store_path, legacy_global_store_path)

    # Create a repo using the shared store and verify it correctly found the legacy global_store directory
    repo: Lore = new_lore_repo(create_repo=False)
    repo.repository_create(
        use_shared_store=True, shared_store_path=non_default_store_path
    )
    immutable_store_bytes = verify_shared_store_repo(repo, legacy_global_store_path)

    # Modify the repo's config file to use the old global_store* field names
    with repo.open_file(os.path.join(repo.dot_path(), "config.toml"), mode="r+") as f:
        modified_contents = (
            f.read()
            .replace("shared_store_to_use", "global_store_to_use")
            .replace("use_shared_store", "use_global_store")
            .replace("shared_store_path", "global_store_path")
        )
        f.seek(0)
        f.write(modified_contents)
        f.truncate()

    # Add and commit a file and expect the shared store to have grown
    file_path = "file.txt"
    with repo.open_file(file_path, "w+") as file:
        file.writelines("Testing contents")
    repo.stage(file_path)
    repo.commit("Commit")
    verify_shared_store_repo(
        repo, legacy_global_store_path, previous_data_size=immutable_store_bytes
    )


@pytest.mark.smoke
def test_backwards_compatible_config_file(new_lore_repo):
    """A shared store with a config with the old file name will have it moved to the new file name when used"""
    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    shared_store_path = get_shared_store_info(repo).path

    # Move the shared store config file to the old location
    legacy_config_path = os.path.join(shared_store_path, "global.toml")
    config_path = os.path.join(shared_store_path, CONFIG_TOML)
    with open(config_path, "r") as config:
        config_contents = config.read()
    os.remove(config_path)
    with open(legacy_config_path, "w") as legacy_config:
        legacy_config.write(config_contents)

    # Create a repo using the shared store and verify it correctly behaved
    repo: Lore = new_lore_repo(create_repo=False)
    repo.repository_create(use_shared_store=True)
    verify_shared_store_repo(repo, shared_store_path)

    # Assert the config contents are in the correct file only
    assert os.path.exists(config_path)
    assert not os.path.exists(legacy_config_path)
    with open(config_path, "r") as config:
        assert config.read() == config_contents


@pytest.mark.smoke
def test_backwards_compatible_config_file_broken(new_lore_repo):
    """A shared store with a config with the old file name that fails to migrate due to not parsing will still have the
    old file left alone"""
    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    shared_store_path = get_shared_store_info(repo).path

    # Move the shared store config file to the old location but with bad contents so it won't parse correctly
    legacy_config_path = os.path.join(shared_store_path, "global.toml")
    config_path = os.path.join(shared_store_path, CONFIG_TOML)

    with open(config_path, "r") as config:
        config_contents = config.read()
    os.remove(config_path)

    config_contents += "\nNon toml gibberish"
    with open(legacy_config_path, "w") as legacy_config:
        legacy_config.write(config_contents)

    # Create a repo using the shared store which should fail due to failing to parse the bad config file
    repo: Lore = new_lore_repo(create_repo=False)
    with pytest.raises(MissingSharedStore):
        repo.repository_create(use_shared_store=True)

    # Assert the config contents are in the legacy file as they were before they failed to read
    assert not os.path.exists(config_path)
    assert os.path.exists(legacy_config_path)
    with open(legacy_config_path, "r") as legacy_config:
        assert legacy_config.read() == config_contents


@pytest.mark.smoke
def test_create_dry_run_creates_nothing(new_lore_repo, scratch_dir):
    """`shared-store create --dry-run` creates no store and registers none, and with
    `--force` keeps an existing store."""
    repo: Lore = new_lore_repo(create_repo=False)
    containing_path = scratch_dir("dry-run-store")
    store_path = per_url_store_path(str(containing_path), repo.remote)
    registry = repo.run(["shared-store", "list"])

    output = repo.shared_store_create(repo.remote, str(containing_path), dry_run=True)

    assert "Would create shared store" in output, output
    assert not os.path.exists(store_path), (
        "shared-store create --dry-run made the store"
    )
    assert repo.run(["shared-store", "list"]) == registry

    repo.shared_store_create(repo.remote, str(containing_path), make_default=False)
    marker = os.path.join(store_path, "marker")
    with open(marker, "w") as marker_file:
        marker_file.write("kept")

    repo.shared_store_create(
        repo.remote, str(containing_path), make_default=False, force=True, dry_run=True
    )

    assert os.path.exists(marker), (
        "shared-store create --force --dry-run replaced the store"
    )


@pytest.mark.smoke
def test_clone_dry_run_creates_no_shared_store(new_lore_repo, scratch_dir):
    """`repository clone --dry-run --use-shared-store` with no shared store yet fails
    instead of creating one."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("First", {"a.txt": b"first\n"})
    containing_path = scratch_dir("dry-run-clone-store")
    store_path = per_url_store_path(str(containing_path), repo.remote)
    clone_path = scratch_dir("dry-run-clone")

    with pytest.raises(LoreException) as refused:
        repo.run(
            [
                "repository",
                "clone",
                repo.remote_path,
                str(clone_path),
                "--use-shared-store",
                "--shared-store-path",
                str(containing_path),
            ],
            dry_run=True,
        )

    assert refused.value.returncode == 255, refused.value
    assert "--dry-run would create a shared store" in str(refused.value), refused.value
    assert not os.path.exists(store_path), "clone --dry-run created the shared store"
    assert not clone_path.exists(), "clone --dry-run created the destination"


@pytest.mark.smoke
def test_dry_run_keeps_a_legacy_shared_store_config(new_lore_repo, scratch_dir):
    """A dry run command on a repository whose shared store has its config in the legacy
    `global.toml` leaves it there, where the same command without `--dry-run` moves it."""
    repo: Lore = new_lore_repo(create_repo=False)
    base = str(scratch_dir("legacy_config_store"))
    repo.shared_store_create(repo.remote, base, make_default=False)
    repo.repository_create(use_shared_store=True, shared_store_path=base)
    store = per_url_store_path(base, repo.remote)
    config = os.path.join(store, CONFIG_TOML)
    legacy_config = os.path.join(store, "global.toml")
    shutil.move(config, legacy_config)
    repo.write_files({"a.txt": b"a\n"})

    repo.stage("a.txt", dry_run=True)

    assert os.path.exists(legacy_config), "a dry run moved the legacy config"
    assert not os.path.exists(config), "a dry run wrote the shared store config"

    repo.stage("a.txt")

    assert os.path.exists(config) and not os.path.exists(legacy_config), (
        "stage did not move the legacy config"
    )


@pytest.mark.smoke
def test_set_use_automatically_dry_run_changes_nothing(new_lore_repo):
    """`shared-store set-use-automatically --dry-run` leaves automatic use unset."""
    repo: Lore = new_lore_repo(create_repo=False)
    assert repo.shared_store_info().is_automatic is False

    repo.run(["shared-store", "set-use-automatically", "true"], dry_run=True)

    assert repo.shared_store_info().is_automatic is False, (
        "a dry run turned on automatic shared store use"
    )


@pytest.mark.smoke
def test_shared_store_limits_apply_to_its_instances(new_lore_repo, scratch_dir):
    """An instance over a shared store collects to the limits the store was created with, over
    the defaults in its own config, and to limits changed in the store's config from the next
    command."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("First", {"a.txt": b"a\n"})
    base = str(scratch_dir("limited_store"))
    repo.shared_store_create(
        repo.remote, base, make_default=False, max_size=100, max_capacity=1
    )
    clone = repo.clone(use_shared_store=True, shared_store_path=base)
    clone.write_files({"local.bin": os.urandom(8192)})
    clone.stage("local.bin")
    clone.commit("Unpushed, so never evicted")

    out = clone.repository_gc(json=True)

    assert parse_jsonl(out, "compactionBegin")[0]["targetBytes"] == 100, out
    assert parse_jsonl(out, "evictionBegin"), out

    config_path = os.path.join(per_url_store_path(base, repo.remote), CONFIG_TOML)
    with open(config_path, encoding="utf-8") as f:
        config = f.read()
    with open(config_path, "w", encoding="utf-8") as f:
        f.write(config.replace("max_size = 100\n", "max_size = 200\n"))

    out = clone.repository_gc(json=True)

    assert parse_jsonl(out, "compactionBegin")[0]["targetBytes"] == 200, out


@pytest.mark.own_vfs(
    "moves an instance's directory aside, which a virtual clone's mount holds"
)
@pytest.mark.smoke
def test_instances_at_one_path_in_two_namespaces_keep_their_state(
    new_lore_repo, scratch_dir
):
    """Two containers over one shared store can each hold a checkout at the same path. Neither
    one's registration, branch, revision or staged state is removed by the other's clone, by
    its branch switches or by its reading of the instance list."""
    first: Lore = new_lore_repo(create_repo=False)
    first.shared_store_create(first.remote)
    first.repository_create(use_shared_store=True)
    first.write_commit_push("First", {"init.txt": b"initial"})
    first.run(["branch", "create", "first-work"])
    first.write_files({"staged.txt": b"staged"})
    first.stage("staged.txt")
    first_id = get_instance_id(first.repository_info())
    first_status = first.status()

    def hide_checkout(path: str) -> str:
        """Move the checkout at `path` aside, as the path reads in a mount namespace that
        holds another directory there, and return where it went."""
        aside = str(scratch_dir("aside"))
        os.rename(path, aside)
        return aside

    # The second namespace: the path holds no checkout until its own clone.
    first_dir = hide_checkout(first.path)
    second: Lore = first.clone(path=first.path, use_shared_store=True)
    second_id = get_instance_id(second.repository_info())
    assert first_id is not None and second_id is not None and second_id != first_id

    def listed_ids(repo: Lore) -> set[str]:
        lines = repo.repository_instance_list().splitlines()
        return {line.split()[0] for line in lines if line.strip()}

    assert listed_ids(second) == {first_id, second_id}, "the clone removed an instance"
    second.run(["branch", "create", "second-work"])
    second.run(["branch", "switch", "main"])
    second.run(["branch", "switch", "second-work"])
    assert listed_ids(second) == {first_id, second_id}, "a switch removed an instance"
    second_status = second.status()

    # Back in the first namespace.
    second_dir = hide_checkout(second.path)
    os.rename(first_dir, first.path)
    assert first.status() == first_status, "the first instance lost its state"
    assert listed_ids(first) == {first_id, second_id}
    first.commit("Staged in the first namespace")
    first.run(["branch", "switch", "main"])
    first.run(["branch", "switch", "first-work"])

    # And in the second again.
    hide_checkout(first.path)
    os.rename(second_dir, second.path)
    assert second.status() == second_status, "the second instance lost its state"
    assert listed_ids(second) == {first_id, second_id}
