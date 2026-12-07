# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""With the global `--json` option, every line a command writes to stdout is one JSON event
object, and messages that no event carries go to stderr."""

import json
import subprocess
import time
from pathlib import Path

import pytest
from service_util import held_lock

from lore import Lore

own_vfs = pytest.mark.own_vfs("links a repository, which a virtual clone does not hold")

# How long the test waits for an earlier command, such as the one that created the
# repository, to let the immutable store go.
FREE_BOUND_SECONDS = 30

# How long a command may take once the instance it waited for is free.
COMMAND_BOUND_SECONDS = 60

# How long a progress bar is left running: three of the one-second intervals at which a
# bar writes its plain progress line where stdout is not a terminal.
PROGRESS_SECONDS = 3


def run_json(repo: Lore, args: list[str]) -> subprocess.CompletedProcess:
    """Runs `lore --json <args>` in `repo`, keeping stdout and stderr apart."""
    return subprocess.run(
        [repo.lore_executable_path, "--repository", repo.path, "--json", *args],
        capture_output=True,
        text=True,
        check=False,
        env=repo.sandboxed_env(),
        cwd=repo.path,
    )


def json_events(result: subprocess.CompletedProcess) -> list[dict]:
    """The events on `result`'s stdout, failing unless every line is a JSON object with a
    `tagName`."""
    events = []
    for line in result.stdout.splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            pytest.fail(f"stdout line is not JSON: {line!r}\nstdout:\n{result.stdout}")
        assert isinstance(event, dict) and "tagName" in event, line
        events.append(event)
    return events


def tags(events: list[dict]) -> list[str]:
    return [event["tagName"] for event in events]


def completed(events: list[dict]) -> list[int]:
    """The statuses of the `complete` events among `events`."""
    return [
        event["data"]["status"] for event in events if event["tagName"] == "complete"
    ]


def linked_parent(new_lore_repo, link_path: str) -> Lore:
    """A repository with another repository linked at `link_path`, committed and pushed."""
    parent: Lore = new_lore_repo()
    parent.write_commit_push("Initial commit", {"parent.txt": "parent\n"})
    linked: Lore = new_lore_repo()
    linked.write_commit_push("Initial commit", {"linked.txt": "linked\n"})
    parent.link_add(link_path, linked.get_id(), "/")
    parent.commit("Add the link")
    parent.push()
    return parent


@pytest.mark.smoke
def test_json_layer_list_without_layers(new_lore_repo):
    """`layer list --json` with no layers writes only JSON events: no layer entries and a
    successful `complete`."""
    repo: Lore = new_lore_repo()
    result = run_json(repo, ["layer", "list"])
    events = json_events(result)
    assert result.returncode == 0, result.stderr
    assert "layerEntry" not in tags(events)
    assert completed(events) == [0]


@pytest.mark.smoke
def test_json_link_list_without_links(new_lore_repo):
    """`link list --json` with no links writes only JSON events: no link entries and a
    successful `complete`."""
    repo: Lore = new_lore_repo()
    result = run_json(repo, ["link", "list"])
    events = json_events(result)
    assert result.returncode == 0, result.stderr
    assert "linkEntry" not in tags(events)
    assert completed(events) == [0]


@pytest.mark.smoke
@own_vfs
def test_json_link_list_staged_without_staged_changes(new_lore_repo):
    """`link list --staged --json` with a link and nothing staged in it writes JSON events:
    no staged entries and a successful `complete`."""
    parent = linked_parent(new_lore_repo, "lib")
    result = run_json(parent, ["link", "list", "--staged"])
    events = json_events(result)
    assert result.returncode == 0, result.stderr
    assert "linkStagedEntry" not in tags(events)
    assert completed(events) == [0]


@pytest.mark.smoke
@own_vfs
def test_json_link_list_staged_with_staged_changes(new_lore_repo):
    """`link list --staged --json` with a change staged inside a link writes one
    `linkStagedEntry` event for the link, counting the staged file, and a successful
    `complete`."""
    parent = linked_parent(new_lore_repo, "lib")
    parent.write_files({"lib/linked.txt": "changed\n"})
    parent.stage("lib/linked.txt")
    result = run_json(parent, ["link", "list", "--staged"])
    events = json_events(result)
    assert result.returncode == 0, result.stderr
    staged = [
        event["data"] for event in events if event["tagName"] == "linkStagedEntry"
    ]
    assert [(entry["path"], entry["stagedFileCount"]) for entry in staged] == [
        ("lib", 1)
    ]
    assert completed(events) == [0]


@pytest.mark.smoke
@pytest.mark.parametrize(
    "args",
    [["commit", "Nothing staged"], ["revision", "amend", "Initial commit"]],
    ids=["commit", "amend"],
)
def test_json_failing_commit(new_lore_repo, args):
    """A `commit --json` with nothing staged, or a `revision amend --json` with the message
    the latest revision already holds, fails with a non-zero exit code and writes only JSON
    events, ending in a failed `complete`."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Initial commit", {"file.txt": "content\n"})
    result = run_json(repo, args)
    events = json_events(result)
    assert result.returncode != 0
    statuses = completed(events)
    assert statuses and statuses[-1] != 0


@pytest.mark.smoke
@pytest.mark.parametrize(
    "args",
    [
        ["file", "metadata", "set", "file.txt", "key"],
        ["branch", "metadata", "set", "key"],
        ["repository", "metadata", "set", "key"],
        ["revision", "metadata", "set", "key"],
        ["file", "dirty"],
        ["clone", "no-host"],
        ["commit", "Message", "--layer-message", "not-a-layer", "Layer message"],
        [],
    ],
    ids=[
        "file-metadata-set",
        "branch-metadata-set",
        "repository-metadata-set",
        "revision-metadata-set",
        "file-dirty",
        "clone",
        "commit-layer-message",
        "no-command",
    ],
)
def test_json_argument_check_goes_to_stderr(new_lore_repo, args):
    """A command the CLI refuses before it runs the operation, such as `metadata set` with
    a key and no value or `lore` with no command, exits non-zero with stdout empty and its
    message on stderr."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Initial commit", {"file.txt": "content\n"})
    result = run_json(repo, args)
    assert result.returncode != 0
    assert result.stdout == ""
    assert result.stderr != ""


@pytest.mark.smoke
def test_json_notices_go_to_stderr(new_lore_repo):
    """`--time branch merge start --id <id> --json` writes only JSON events to stdout, and
    the `--branch-id` deprecation notice and the execution time to stderr."""
    repo: Lore = new_lore_repo()
    result = run_json(
        repo,
        [
            "--time",
            "branch",
            "merge",
            "start",
            "--id",
            "0123456789abcdef0123456789abcdef",
        ],
    )
    json_events(result)
    assert result.stderr != ""


@pytest.mark.smoke
@pytest.mark.runs_in_process(
    "a relayed subscription delivers to the subscribe call's connection, which closes "
    "when the call returns"
)
def test_json_notification_subscribe(new_lore_repo):
    """`notification subscribe 1 --json` subscribes, waits a second and unsubscribes,
    writing only JSON events, among them `notificationSubscribed`, and exits with 0."""
    repo: Lore = new_lore_repo()
    result = run_json(repo, ["notification", "subscribe", "1"])
    events = json_events(result)
    assert result.returncode == 0, result.stderr
    assert "notificationSubscribed" in tags(events)


@pytest.mark.smoke
def test_json_log_text_of_a_sub_call_goes_to_stderr(new_lore_repo):
    """`commit --layer-message --json --log-level debug` naming a path that is not a layer
    lists the layers before it refuses. The listing is a call of its own, whose log lines
    are text: they go to stderr, below the error level too, and stdout stays empty."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Initial commit", {"file.txt": "content\n"})
    result = run_json(
        repo,
        [
            "--log-level",
            "debug",
            "commit",
            "Message",
            "--layer-message",
            "not-a-layer",
            "Layer message",
        ],
    )
    assert result.returncode != 0
    assert result.stdout == ""
    # More than the one line of the refusal: the listing's log lines are here too.
    assert len(result.stderr.splitlines()) > 1


@pytest.mark.smoke
@pytest.mark.own_vfs("locks the store in the repository's own Lore directory")
@pytest.mark.runs_in_process("the command must open the instance in its own process")
def test_json_progress_bar_writes_nothing(new_lore_repo):
    """`branch create --json` starts its progress bar, which it keeps until it returns,
    and then waits for the immutable store another process holds. With stdout not a
    terminal and `LORE_PROGRESS_INTERVAL` at one second, the bar writes no progress line
    in the seconds it waits: once the store is free the command exits with 0 and every
    stdout line is a JSON event, among them `branchCreate`."""
    repo: Lore = new_lore_repo()
    repo.write_commit_push("Initial commit", {"file.txt": "content\n"})
    lock = Path(repo.dot_path()) / "immutable" / "lock"
    with held_lock(lock, FREE_BOUND_SECONDS):
        command = subprocess.Popen(
            [
                repo.lore_executable_path,
                "--repository",
                repo.path,
                "--json",
                "branch",
                "create",
                "waited",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=repo.sandboxed_env(LORE_PROGRESS_INTERVAL="1"),
            cwd=repo.path,
        )
        # The interval is time-based: the bar's lines would be written while this waits.
        time.sleep(PROGRESS_SECONDS)
        assert command.poll() is None, "the command must still wait for the store"
    stdout, stderr = command.communicate(timeout=COMMAND_BOUND_SECONDS)
    result = subprocess.CompletedProcess(
        command.args, command.returncode, stdout, stderr
    )
    events = json_events(result)
    assert result.returncode == 0, result.stderr
    assert "branchCreate" in tags(events)
    assert completed(events) == [0]
