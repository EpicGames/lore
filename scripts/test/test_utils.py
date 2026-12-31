# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Shared test utility functions."""

import base64
import hashlib
import hmac
import json
import os
import stat
import subprocess
import time
from pathlib import Path
from typing import TYPE_CHECKING

import pytest
from lore_parsers import (
    SharedStoreList,
    assert_store_lists_instance,
    parse_jsonl,
    parse_shared_store_list,
    parse_status_json,
    to_posix,
)

if TYPE_CHECKING:
    from lore import Lore

_LORE_DIRECTORIES = frozenset({".urc", ".lore"})

ZERO_HASH = "0" * 64


def unsigned_identity_token(identity: str) -> str:
    """A bearer token naming `identity`, built as the client builds one for a server with
    `trust_unsigned_identity`: HS256 under an empty key, with the client's unsigned-identity
    issuer and claims."""

    def part(raw: bytes) -> str:
        return base64.urlsafe_b64encode(raw).decode().rstrip("=")

    def json_part(obj: dict) -> str:
        return part(json.dumps(obj, separators=(",", ":")).encode())

    issuer = "lore-unsigned-identity"
    now = int(time.time())
    claims = {
        "iss": issuer,
        "aud": [issuer],
        "sub": identity,
        "name": identity,
        "preferred_username": identity,
        "iat": now,
        "exp": now + 3600,
    }
    signing_input = f"{json_part({'alg': 'HS256', 'typ': 'JWT'})}.{json_part(claims)}"
    signature = hmac.new(b"", signing_input.encode(), hashlib.sha256).digest()
    return f"{signing_input}.{part(signature)}"


def posix_join(*parts: str) -> str:
    """Join path components using forward slashes.

    Lore always returns paths with forward slashes regardless of platform.
    Using os.path.join on Windows would produce backslashes, causing
    mismatches in path comparisons and regex patterns against Lore output.
    """
    return "/".join(parts)


def commit_and_push_files(
    repo: "Lore", files: list[str], directories: tuple[str, ...] = ()
) -> None:
    """Commits and pushes `files`, each holding its own path, and the empty
    `directories`, staged and committed offline."""
    repo.write_files({path: path for path in files})
    for path in directories:
        repo.make_dirs(path)
    repo.stage(scan=True, offline=True)
    repo.commit(offline=True)
    repo.push()


def working_tree_files(
    repo: "Lore", root: str = "", directories: bool = False
) -> list[str]:
    """Every file the working tree holds below `root`, and every directory where
    `directories`, repo-relative and sorted.

    Lore's own directories are left out, so the result is the content a
    consumer of the working tree sees. A missing `root` holds nothing.
    """
    base = Path(repo.path)
    found = []
    for directory, sub_directories, file_names in os.walk(base / root):
        sub_directories[:] = [
            name for name in sub_directories if name not in _LORE_DIRECTORIES
        ]
        for name in file_names + (sub_directories if directories else []):
            found.append(to_posix(Path(directory, name).relative_to(base)))
    return sorted(found)


def unstaged_entries(repo: "Lore", path: str | None = None) -> list[dict]:
    """The entries `status --unstaged` reports below `path` that are not also staged, sorted by
    path.

    The command reports both, so the staged ones have to be filtered out to be
    left with what is only on the file system. Its JSON output is the event
    stream, in the order the scan reports entries, so they are sorted here.
    """
    return sorted(
        (
            entry
            for entry in parse_status_json(repo.status(path, json=True, unstaged=True))
            if not entry.get("flagStaged", False)
        ),
        key=lambda entry: entry["path"],
    )


def unstaged_actions(repo: "Lore", path: str) -> list[tuple[str, str]]:
    """The (path, action) pairs of `unstaged_entries` below `path`."""
    return [(entry["path"], entry["action"]) for entry in unstaged_entries(repo, path)]


def status_paths(repo: "Lore", flag: str, offline: bool = True) -> list[str]:
    """The paths of the local file entries `status` reports with `flag` set, sorted. Runs `status`
    with `--offline` where `offline`."""
    return sorted(
        entry["path"]
        for entry in parse_status_json(repo.status(json=True, offline=offline))
        if entry.get(flag)
    )


def read_text(repo: "Lore", path: str) -> str:
    with repo.open_file(path) as f:
        return f.read()


def is_executable(repo: "Lore", path: str) -> bool:
    return bool(os.stat(os.path.join(repo.path, path)).st_mode & stat.S_IXUSR)


def assert_merges_agree(control: "Lore", merged: "Lore"):
    """The merge `merged` made under a view leaves the tree the merge `control`
    made with no view leaves."""
    output = control.revision_diff(
        merged.branch_info().local_latest, target=control.branch_info().local_latest
    )
    differences = [
        line
        for line in output.splitlines()
        if line[:2] in {"A ", "M ", "D ", "V ", "C "}
    ]
    assert not differences, (
        "the merge under the view left a tree other than the merge with no view:\n"
        + output
    )


def view_file(scratch_dir, name: str, rules: list[str]) -> str:
    """A view filter file holding `rules`, one per line, beside the repositories.

    Outside every working tree, since a file inside one would be part of the tree
    the view change carries.
    """
    directory = scratch_dir("view", create=True)
    path = os.path.join(directory, name + ".txt")
    with open(path, "w+") as output_file:
        output_file.writelines(rule + "\n" for rule in rules)
    return path


def status_by_path(repo: "Lore", offline: bool = True, **kwargs) -> dict[str, dict]:
    """The local file entries `status` reports, keyed by path. Runs `status` with `--offline`
    where `offline`."""
    return {
        e.get("path"): e
        for e in parse_status_json(repo.status(json=True, offline=offline, **kwargs))
    }


def status_revisions(repo: "Lore", offline: bool = True) -> dict:
    """What `repo` reports of the revisions it stands on, against its remote unless
    `offline`."""
    entries = parse_jsonl(
        repo.status(json=True, offline=offline, revision_only=True),
        "repositoryStatusRevision",
    )
    return entries[-1]


def assert_in_sync(repo: "Lore"):
    """The local branch of `repo` holds exactly what its remote branch holds."""
    revision = status_revisions(repo, offline=False)
    assert (
        revision["remoteBranchExist"],
        revision["isLocalAhead"],
        revision["isRemoteAhead"],
    ) == (1, 0, 0), f"the local branch must be in sync with the remote: {revision}"


def has_pending_merge(repo: "Lore") -> bool:
    """Whether `repo` holds a merge started and not committed."""
    revision = status_revisions(repo)
    return revision["revisionStaged"] not in (ZERO_HASH, revision["revision"]) and (
        revision["revisionMerged"] != ZERO_HASH
    )


def assert_verifies(repo: "Lore"):
    """`repository verify` finds the state of `repo` sound, with nothing to heal."""
    [end] = parse_jsonl(repo.repository_verify(json=True), "repositoryVerifyStateEnd")
    assert end["healedStagedState"] == ZERO_HASH, f"the state must verify: {end}"


def current_revision(repo: "Lore") -> str:
    return status_revisions(repo)["revision"]


def staged_revision(repo: "Lore") -> str:
    """The staged state `repo` holds, which is zero while it holds none."""
    return status_revisions(repo)["revisionStaged"]


def has_staged_anchor(repo: "Lore") -> bool:
    """Whether `status` reports a staged revision, the state every staged or dirty mark lives in."""
    return staged_revision(repo) != ZERO_HASH


def get_unstage_counts(output: str) -> dict:
    """Extract the count object from the fileUnstageEnd event in JSON output."""
    events = parse_jsonl(output, "fileUnstageEnd")
    assert len(events) == 1, f"Expected 1 fileUnstageEnd event, got {len(events)}"
    return events[0]["count"]


#: The size of each metadata value `hold_large_metadata` sets, with one per command line, which keeps
#: each command line well under the shortest limit of the platforms the tests run on.
HELD_METADATA_VALUE_SIZE = 20_000

#: How many values `hold_large_metadata` sets: together they stay under the 1 MiB metadata limit
#: with the keys a commit writes, and go over it with an entry of `CALLER_ENTRY_SIZE` beside them.
HELD_METADATA_VALUES = 52

#: The size of a metadata value a test passes on the command line beside held metadata.
CALLER_ENTRY_SIZE = 10_000


def hold_large_metadata(repo: "Lore") -> None:
    """Sets the keys `held-<index>` on the staged revision of `repo`, one command per key, to
    `HELD_METADATA_VALUES` values of `HELD_METADATA_VALUE_SIZE` characters."""
    for index in range(HELD_METADATA_VALUES):
        repo.revision_metadata_set(
            [f"held-{index}", "h" * HELD_METADATA_VALUE_SIZE], offline=True
        )


def metadata_value(output: str) -> str:
    """The value from a single-key `revision metadata get`, which prints the
    key's display label ahead of it."""
    _, _, value = output.partition(":")
    return value.strip()


def revision_metadata_keys(repo: "Lore") -> set[str]:
    """The keys of the current revision's metadata."""
    events = parse_jsonl(repo.revision_metadata_get(json=True), "metadata")
    return {event["key"] for event in events}


def link_entries(repo: "Lore") -> list[dict]:
    """The entries `link list` reports for `repo`."""
    return parse_jsonl(repo.link_list(json=True), "linkEntry")


def links_by_path(repo: "Lore", field: str) -> dict[str, str]:
    """`field` of every `link list` entry of `repo`, by link path."""
    return {entry["linkPath"]: entry[field] for entry in link_entries(repo)}


def registered_links(repo: "Lore") -> dict[str, str]:
    """The link registry of `repo`, as the linked repository each link path names."""
    return links_by_path(repo, "link")


def pins_by_link_path(repo: "Lore") -> dict[str, str]:
    """The revision each link of `repo` pins, by link path."""
    return links_by_path(repo, "revision")


def source_paths_by_link_path(repo: "Lore") -> dict[str, str]:
    """The path of its linked repository each link of `repo` mounts, by link path."""
    return links_by_path(repo, "sourcePath")


def commit_unstaged_below_a_staged_deletion(repo: "Lore", r: str) -> None:
    """Removes the committed directory `r`, holding `a/y`, `a/z` and `keep`, stages its
    deletion, unstages `r/a` below it and commits. Asserts that status shows `r/keep` staged
    for deletion and `r/a` as a deletion not staged before the commit, and that a scan after
    it finds the rest of `r` deleted against the revision but `r/keep`, which the commit
    deleted."""
    repo.rmtree(r)
    repo.stage(r, scan=True)
    repo.unstage(posix_join(r, "a"))

    entries = parse_status_json(repo.status(json=True))
    assert sorted(
        (to_posix(e["path"]), e["action"], e["flagStaged"]) for e in entries
    ) == [
        (posix_join(r, "a"), "delete", False),
        (posix_join(r, "keep"), "delete", True),
    ]
    repo.commit("Delete all but a")
    scanned = parse_status_json(repo.status(json=True, scan=True))
    assert sorted(to_posix(e["path"]) for e in scanned if e["action"] == "delete") == [
        r,
        posix_join(r, "a"),
        posix_join(r, "a", "y"),
        posix_join(r, "a", "z"),
    ]


def store_listing(stores: SharedStoreList, instance: "Lore") -> str | None:
    """The path of the shared store in `stores` that lists `instance`, or `None`
    where none lists it."""
    wanted = os.path.realpath(instance.path)
    for store, entry in stores.entries.items():
        if any(os.path.realpath(path) == wanted for _, path in entry.instances or []):
            return store
    return None


def register_a_file_as_a_shared_store(global_dir_name: str) -> Path:
    """Adds an entry to the shared store registry of `global_dir_name`, after
    the entries already there, whose path is an empty file, and returns that
    path. No store can be opened at a file. The file lies in the global
    directory, which the harness removes when the test ends."""
    broken_store = Path(global_dir_name) / "a-file-in-place-of-a-shared-store"
    broken_store.write_text("")
    registry_path = Path(global_dir_name) / "data" / "stores" / "registry.toml"
    registry_path.parent.mkdir(parents=True, exist_ok=True)
    with open(registry_path, "a") as registry_file:
        registry_file.write(
            f"\n[[entries]]\nremote_url = \"lore://broken\"\npath = '{broken_store}'\n"
        )
    return broken_store


def shared_stores_listed_in_text_and_json(repo: "Lore") -> tuple[str, str]:
    """The output of `lore shared-store list --include-instances true` run in
    `repo`, as text and with `--json`."""
    command = ["shared-store", "list", "--include-instances", "true"]
    return repo.run(command), repo.run(command, json=True)


def assert_shared_store_list_reports_a_mounted_instance(
    repo: "Lore", mounted: "Lore", vfs: str
):
    """Check how `lore shared-store list --include-instances true` lists
    `mounted`, an instance cloned from `repo` over a shared store. The running
    service has mounted it with `vfs`, which is `swfs` or `fuse`. While the
    service runs, the listing gives the instance's VFS and lists it as mounted.
    Once the service has stopped, the listing still gives the VFS, with an
    unknown mount state: only a service holds the mounts. An ordinary instance
    over the same store lists as not mounted both times, and its line ends at
    its path.

    Clones an ordinary instance from `repo` over the shared store, and stops
    the service of `repo`. Both listings run from the ordinary instance with
    relaying off. A running service still runs the first, as the listing goes
    to a service that is already running. An instance that `Lore.clone` returns
    shares its origin's environment, so the ordinary instance gets an
    environment of its own."""
    ordinary = repo.clone(use_shared_store=True)
    ordinary.environment_vars = {
        **ordinary.environment_vars,
        "LORE_USE_SERVICE": "0",
    }

    text, in_service = shared_stores_listed_in_text_and_json(ordinary)
    assert_store_lists_instance(text, in_service, mounted.path, vfs, "mounted")
    assert_store_lists_instance(text, in_service, ordinary.path, "none", "notMounted")

    repo.service_stop()
    text, in_process = shared_stores_listed_in_text_and_json(ordinary)
    assert_store_lists_instance(text, in_process, mounted.path, vfs, "unknown")
    assert_store_lists_instance(text, in_process, ordinary.path, "none", "notMounted")


def shared_stores_listed_outside_the_service(
    repo: "Lore",
) -> tuple[SharedStoreList, str]:
    """The shared stores with their instances, as `lore shared-store list` lists
    them run in `repo` with relaying off, and the command's output.

    Runs the CLI directly, bounded, as a listing that waits for a store the
    service holds would otherwise run until the test's own timeout."""
    listed = subprocess.run(
        [
            *(repo.lore_executable_path, "shared-store", "list"),
            *("--include-instances", "true"),
        ],
        capture_output=True,
        check=False,
        text=True,
        env=repo.sandboxed_env(LORE_USE_SERVICE="0"),
        cwd=repo.path,
        timeout=60,
    )
    output = listed.stdout + listed.stderr
    assert listed.returncode == 0, output
    return parse_shared_store_list(listed.stdout), output


def without_lines(output: str, listed: str) -> list[str]:
    """The lines of `output` without the lines of `listed`, which `output` holds in order."""
    remaining = listed.splitlines()
    kept = []
    for line in output.splitlines():
        if remaining and line == remaining[0]:
            remaining.pop(0)
        else:
            kept.append(line)
    assert not remaining, f"{remaining} missing from:\n{output}"
    return kept


ERROR_PRIVILEGE_NOT_HELD = 1314


def symlink_or_skip(link: Path, target: Path | str) -> None:
    """Makes `link` a symbolic link to `target`, or skips the test where Windows doesn't let the
    account running it create one."""
    try:
        link.symlink_to(target, target_is_directory=(link.parent / target).is_dir())
    except OSError as error:
        if getattr(error, "winerror", None) == ERROR_PRIVILEGE_NOT_HELD:
            pytest.skip("this Windows account may not create symbolic links")
        raise
