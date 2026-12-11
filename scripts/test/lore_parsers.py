#!/usr/bin/python3
# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
from __future__ import annotations

import json
import logging
import re
import typing
from dataclasses import dataclass, field, fields
from dataclasses import field as dc_field
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from pathlib import Path

    from lore import GlobalOptions

logger = logging.getLogger(__name__)


@dataclass
class BranchList:
    current_branch: str | None
    local_branches: list[str]
    remote_branches: list[str]
    archived_branches: list[str] = dc_field(default_factory=list)

    def has_local_branch(self, name: str) -> bool:
        return name in self.local_branches

    def has_remote_branch(self, name: str) -> bool:
        return name in self.remote_branches

    def has_archived_branch(self, name: str) -> bool:
        return name in self.archived_branches


@dataclass
class BranchDescription:
    id: str
    name: str
    local_latest: str
    remote_latest: str
    parent: str
    branch_point: str
    category: str
    creator: str
    created: str


@dataclass
class RevisionInfo:
    revision: str = ""
    signature: str = ""
    parent: str = ""
    branch: str = ""
    merge: str = ""
    creator: str = ""
    committer: str = ""
    reviewer: str = ""
    merger: str = ""
    date: str = ""
    message: str = ""
    changelist: str = ""
    restored: str = ""
    cherry_picked_from: str = ""
    reverted_from: str = ""
    change_request: str = ""
    fast_forward_merge: str = ""
    merged_by: str = ""

    def has_valid_signature(self):
        return len(self.signature) == 64


@dataclass
class BisectPath:
    start: int
    end: int


@dataclass
class BisectResults:
    is_done: bool
    current_revision: int
    left: BisectPath | None = None
    right: BisectPath | None = None


@dataclass
class FileDescription:
    path: str = ""
    type: str = ""
    size: str = ""
    mode: str = ""
    context: str = ""
    hash: str = ""
    local_size: str = ""
    local_hash: str = ""
    filtered_size: str = ""
    status: str = ""
    linked_from: str = ""


@dataclass
class LockAcquire:
    acquired: list[str] = dc_field(default_factory=list)
    already_owned: list[str] = dc_field(default_factory=list)


@dataclass
class LockRelease:
    released: list[str] = dc_field(default_factory=list)


@dataclass
class LockQuery:
    file: str = ""
    owner: str = ""
    branch: str = ""


@dataclass
class LockStatus:
    file: str = ""
    owner: str = ""
    date: str = ""
    invalid_path: bool = False


@dataclass
class SpecificSharedStoreInfo:
    path: str = ""
    exists: bool = False
    in_registry: bool = False

    def __eq__(self, other) -> bool:
        return self.path == other.path and self.exists == other.exists


@dataclass
class SharedStoreInfo:
    is_automatic: bool = False
    stores: typing.Dict[str, SpecificSharedStoreInfo] = field(default_factory=dict)


@dataclass
class SharedStoreListEntry:
    path: str = ""
    remote_url: str = ""
    instances: typing.List[typing.Tuple[str, str]] | None = None


@dataclass
class SharedStoreList:
    entries: typing.Dict[str, SharedStoreListEntry] = field(default_factory=dict)


BISECT_START_END_PATTERN = re.compile(
    r"lore revision bisect --start @(?P<start>\d+) --end @(?P<end>\d+)"
)
BISECT_SYNCHRONIZED_PATTERN = re.compile(r"Synchronized to @(?P<rev>\d+)")
BISECT_DONE_PATTERN = re.compile(r"Bisect complete")


def can_parse_output(options: GlobalOptions) -> bool:
    if ("debug" in options and options["debug"]) or (
        "json" in options and options["json"]
    ):
        return False
    return True


def parse_jsonl(output: str, tag_name: str) -> list[dict]:
    """
    Parse JSONL output and return data dicts for events matching tag_name.

    The JSON output format is line-by-line JSON objects (JSONL) with format:
    {"tagName":"<eventName>","data":{...}}

    Returns a list of the 'data' dictionaries from matching events.
    """
    entries = []
    for line in output.strip().split("\n"):
        line = line.strip()
        if not line:
            continue
        try:
            parsed = json.loads(line)
            if parsed.get("tagName") == tag_name and "data" in parsed:
                entries.append(parsed["data"])
        except json.JSONDecodeError:
            # Skip non-JSON lines (headers, etc.)
            continue
    return entries


def to_posix(path: str | Path) -> str:
    """Normalize a path to forward slashes for comparison against Lore output.

    Lore JSON output always uses forward slashes regardless of platform.
    Use this to normalize os.path.join results before comparing against
    paths extracted from Lore status, unstage events, etc.
    """
    return str(path).replace("\\", "/")


def parse_status_json(status_output: str) -> list[dict]:
    """Parse JSON status output into a list of status entry dictionaries."""
    return parse_jsonl(status_output, "repositoryStatusFile")


def find_status_entry(entries: list[dict], path: str | Path) -> dict | None:
    """Find a status entry by path (posix-normalized)."""
    target = to_posix(path)
    for entry in entries:
        if to_posix(entry.get("path", "")) == target:
            return entry
    return None


def parse_status_count_json(status_output: str) -> dict | None:
    """Parse `lore status --count --json` output and return the single
    repositoryStatusCount event data (with `directories` and `files` keys),
    or None if no count event was emitted."""
    entries = parse_jsonl(status_output, "repositoryStatusCount")
    return entries[-1] if entries else None


def parse_status_summary_json(status_output: str) -> dict | None:
    """Parse `lore status --scan/--check-dirty --json` output and return the
    single repositoryStatusSummary event data (with `adds`, `deletes`,
    `modifies`, `moves`, `copies` keys), or None if no summary was emitted."""
    entries = parse_jsonl(status_output, "repositoryStatusSummary")
    return entries[-1] if entries else None


def parse_commit_stats_json(output: str) -> dict | None:
    """Parse `lore commit --json` output and return the revisionCommitStats event
    data, or None if none was emitted.

    A commit emits this event once, when it has drained every background write,
    and only at statistics level one and above.
    """
    entries = parse_jsonl(output, "revisionCommitStats")
    return entries[-1] if entries else None


def parse_push_stats_json(output: str) -> dict | None:
    """Parse `lore push --json` output and return the branchPushStats event data,
    or None if none was emitted. Emitted once, as `parse_commit_stats_json`
    describes."""
    entries = parse_jsonl(output, "branchPushStats")
    return entries[-1] if entries else None


def parse_instance_list_json(output: str) -> list[dict]:
    """Parse `lore repository instance list --json` output into a list of instance
    entry dicts."""
    return parse_jsonl(output, "repositoryInstance")


def listed_instance_line(output: str, path: str | Path) -> str:
    """The line of `lore repository instance list` output for the instance at
    `path`."""
    [line] = [
        line.rstrip()
        for line in output.splitlines()
        if f" {to_posix(path)} " in to_posix(line)
    ]
    return line


def listed_instance_entry(output: str, path: str | Path) -> dict:
    """The entry of `lore repository instance list --json` output for the instance
    at `path`."""
    [entry] = [
        entry
        for entry in parse_instance_list_json(output)
        if to_posix(entry["path"]) == to_posix(path)
    ]
    return entry


def assert_instance_listed(
    text: str, json_output: str, path: str | Path, vfs_type: str, mount_state: str
) -> dict:
    """Check the instance at `path` in both outputs of `lore repository instance
    list`, and return its JSON entry. The entry must read `vfs_type` and
    `mount_state`. The text line of a virtual instance must end with its VFS and
    its mount state. Any other line must end at its revision."""
    entry = listed_instance_entry(json_output, path)
    assert (entry["vfsType"], entry["mountState"]) == (vfs_type, mount_state), entry
    if vfs_type in ("swfs", "fuse"):
        mount = {
            "mounted": "(mounted)",
            "notMounted": "(not mounted)",
            "unknown": "(mount unknown)",
        }[mount_state]
        ending = f" {vfs_type} {mount}"
    else:
        ending = f" {entry['revision']}"
    assert listed_instance_line(text, path).endswith(ending), text
    return entry


def parse_layer_list_json(output: str) -> list[dict]:
    """Parse `lore layer list --json` output into a list of layer entry dicts."""
    return parse_jsonl(output, "layerEntry")


def parse_layer_remove_json(output: str) -> dict | None:
    """Parse `lore layer remove --json` output and return the single layerRemove
    event data, or None if no event was emitted."""
    entries = parse_jsonl(output, "layerRemove")
    return entries[0] if entries else None


def parse_file_audit_json(output: str) -> list[dict]:
    """Parse `lore file audit --json` output into a list of range dicts, sorted
    by first line. The command emits ranges as it resolves them, not in line
    order; read them with `parse_jsonl` to check the emitted order."""
    return sorted(
        parse_jsonl(output, "fileAudit"), key=lambda entry: entry["lineFirst"]
    )


def parse_complete_json(output: str) -> dict | None:
    """Parse `--json` output and return the terminal complete event."""
    entries = parse_jsonl(output, "complete")
    return entries[-1] if entries else None


def parse_lock_acquire(output: str):
    lines = output.strip().splitlines()
    is_parsing_already_owned = False
    results = LockAcquire()
    for line in lines:
        if "Lock acquired on" in line:
            is_parsing_already_owned = False
            continue
        if "Lock already owned on" in line:
            is_parsing_already_owned = True
            continue
        if is_parsing_already_owned:
            results.already_owned.append(line.strip())
        else:
            results.acquired.append(line.strip())
    return results


def parse_lock_release(output: str):
    if "Lock does not exist" in output:
        return LockRelease()
    lines = output.strip().splitlines()
    results = LockRelease()
    for line in lines:
        if "Lock released on" in line:
            continue
        results.released.append(line.strip())
    return results


def parse_lock_query(output: str) -> list[LockQuery]:
    lines = output.strip().splitlines()
    results = []
    for line in lines:
        if "Locks found" in line:
            continue
        splits = line.split(" by ")
        (file, rest) = (splits[0], splits[1])
        splits = rest.split(" on branch ")
        (owner, branch) = (splits[0], splits[1])
        result = LockQuery(file, owner, branch)
        results.append(result)
    return results


def parse_lock_status(output: str) -> list[LockStatus]:
    lines = output.strip().splitlines()
    results = []
    for line in lines:
        if "Files locked for edit" in line:
            continue
        if "Ignoring invalid path" in line:
            file = line.split("Ignoring invalid path: ")[0]
            result = LockStatus(file, invalid_path=True)
            results.append(result)
            continue
        splits = line.split(" by ")
        (file, rest) = (splits[0], splits[1])
        splits = rest.split(" on ")
        (owner, date) = (splits[0], splits[1])
        result = LockStatus(file, owner, date)
        results.append(result)
    return results


def parse_branch_list(output: str):
    # Split off archived section first
    archived_split = output.strip().split("Archived local branches:")
    main_output = archived_split[0]
    archived_part = archived_split[1] if len(archived_split) > 1 else ""

    output_split = main_output.split("Remote branches:")
    local_branches = []
    current_branch = None
    for line in output_split[0].replace("Local branches:", "").strip().splitlines():
        line = line.strip()
        if not line:
            continue
        if line.startswith("*"):
            current_branch = line.lstrip("*").strip()
            local_branches.append(current_branch)
        else:
            local_branches.append(line)

    remote_string = output_split[1].strip() if len(output_split) > 1 else ""

    remote_branches = [
        branch.lstrip("*").strip()
        for branch in remote_string.splitlines()
        if branch.strip()
    ]

    archived_branches = [
        branch.strip()
        for branch in archived_part.strip().splitlines()
        if branch.strip() and not branch.strip().startswith("No ")
    ]

    return BranchList(
        current_branch, local_branches, remote_branches, archived_branches
    )


def parse_branch_list_json(output: str) -> BranchList:
    """Parse JSON branch list output into a BranchList."""
    entries = parse_jsonl(output, "branchListEntry")
    current_branch = None
    local_branches = []
    remote_branches = []
    for entry in entries:
        name = entry.get("name", "")
        location = entry.get("location", "local")
        if location == "local":
            local_branches.append(name)
            if entry.get("isCurrent"):
                current_branch = name
        elif location == "remote":
            remote_branches.append(name)
    return BranchList(current_branch, local_branches, remote_branches)


def parse_branch_info(output: str):
    header_to_field_map = {
        "ID": "id",
        "Latest": "local_latest",
        "Remote Latest": "remote_latest",
        "Parent": "parent",
        "Branch point": "branch_point",
        "Category": "category",
        "Creator": "creator",
        "Created": "created",
    }
    result_values = {key: "" for key in header_to_field_map.values()}
    result_values["name"] = ""
    for line in output.splitlines():
        stripped = line.strip()
        if stripped.startswith("Branch ") and ":" not in stripped:
            result_values["name"] = stripped[len("Branch ") :]
            continue
        if ":" in line:
            header, data = line.split(":", 1)
            field = header_to_field_map.get(header.strip())
            if field:
                result_values[field] = data.strip()
    return BranchDescription(**result_values)


# Revision metadata keys are open-ended, so a revision may carry keys this
# harness has no field for. Those are skipped rather than failing the parse.
_REVISION_INFO_FIELDS = frozenset(f.name for f in fields(RevisionInfo))


def parse_revision_list(revision_output: str, oneline: bool) -> list[RevisionInfo]:
    revision_output = revision_output.replace("\\n", "\n")
    revisions = []
    if oneline:
        revision_strings = revision_output.split("\n")
        for rev in revision_strings:
            split_rev = rev.split(maxsplit=1)
            if len(split_rev) == 0:
                continue
            rev_info = RevisionInfo()
            rev_info.revision = split_rev[0].strip()
            if len(split_rev) > 1:
                rev_info.message = split_rev[1]
            revisions.append(rev_info)
    else:
        revision_strings = [
            b.strip() for b in re.split(r"(?=Revision)", revision_output) if b.strip()
        ]
        for rev in revision_strings:
            record = {}
            message_lines = []
            splitlines = rev.splitlines()
            for line in splitlines:
                s = line.strip()
                if not s:
                    continue
                if ":" in s:
                    split = s.split(":")
                    key = split[0].strip().lower().replace("-", "_")
                    record[key] = split[1].strip()
                else:
                    message_lines.append(s)
            if message_lines:
                record["message"] = "\n".join(message_lines)
            revisions.append(
                RevisionInfo(
                    **{k: v for k, v in record.items() if k in _REVISION_INFO_FIELDS}
                )
            )
    revisions.reverse()
    return revisions


def parse_revision_list_json(output: str) -> list[dict]:
    """Parse `--json` revision output into one dict per revision, in the order the
    events arrive: newest first for `history`.

    A revision arrives as a `revisionInfo` or `revisionHistoryEntry` event carrying its
    signature, number and parents, followed by one `metadata` event per key it records.
    Those go under `metadata` on the revision they followed, keyed as they are recorded -
    `branch`, `timestamp` and `message` among them - rather than beside the event's own
    fields, which a metadata key is free to be named the same as.
    """
    revisions = []
    for line in output.strip().split("\n"):
        try:
            parsed = json.loads(line.strip())
        except json.JSONDecodeError:
            # Skip non-JSON lines (headers, etc.)
            continue
        data = parsed.get("data")
        if not isinstance(data, dict):
            continue
        if parsed.get("tagName") in ("revisionInfo", "revisionHistoryEntry"):
            revisions.append(dict(data) | {"metadata": {}})
        elif parsed.get("tagName") == "metadata" and revisions:
            revisions[-1]["metadata"][data["key"]] = data["value"]["data"]
    return revisions


def parse_revision_bisect(output: str):
    is_done = len(BISECT_DONE_PATTERN.findall(output)) > 0
    if is_done:
        next_commands = []
    else:
        next_commands = [
            BisectPath(int(match.group("start")), int(match.group("end")))
            for match in BISECT_START_END_PATTERN.finditer(output)
        ]
    current_revision = int(BISECT_SYNCHRONIZED_PATTERN.findall(output)[0])
    result = BisectResults(is_done, current_revision)
    if len(next_commands) == 2:
        result.left = next_commands[0]
        result.right = next_commands[1]
    return result


def parse_file_info(output: str):
    results: list[FileDescription] = []
    for section in re.split(r"(?=Path)", output):
        if section == "":
            continue
        result = {}
        for line in section.splitlines():
            split_line = line.split(":", 1)
            if len(split_line) < 2:
                logger.critical(f'file_info: Issue finding header in line "{line}"')
                continue
            (header, value) = (split_line[0].strip().lower(), split_line[1].strip())
            header = "_".join(header.split())
            result[header] = value
        results.append(FileDescription(**result))
    return results


def get_prefix(line: str) -> typing.Tuple[str, str] | None:
    (prefix, postfix) = line.strip().split(":", 1)
    return prefix.strip(), postfix.strip()


def parse_shared_store_info(output: str) -> SharedStoreInfo:
    info = SharedStoreInfo()
    latest_url = None
    lines = list(output.splitlines())
    info.is_automatic = "true" in lines.pop(0)
    for line in lines:
        prefix_result = get_prefix(line)
        if prefix_result is None:
            continue
        (prefix, value) = prefix_result
        if prefix == "Remote URL":
            latest_url = value
            info.stores[latest_url] = SpecificSharedStoreInfo()
        elif prefix == "Path":
            info.stores[latest_url].path = value
        elif prefix == "Exists":
            info.stores[latest_url].exists = value == "true"
    return info


def parse_shared_store_list(output: str) -> SharedStoreList:
    store_list = SharedStoreList()
    lines = list(output.splitlines())
    latest_entry: SharedStoreListEntry | None = None
    for line in lines:
        prefix_result = get_prefix(line)
        if prefix_result is None:
            continue
        (prefix, value) = prefix_result
        if prefix == "Store at path":
            if latest_entry is not None:
                store_list.entries[latest_entry.path] = latest_entry
            latest_entry = SharedStoreListEntry(path=value)
        elif prefix == "Remote URL":
            latest_entry.remote_url = value
        elif prefix == "Instances":
            latest_entry.instances = []
        elif prefix.startswith("-"):
            latest_entry.instances.append((prefix.removeprefix("-"), value))
    if latest_entry is not None:
        store_list.entries[latest_entry.path] = latest_entry
    return store_list
