# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import contextlib
import csv
import logging
import os
import platform
import shutil
import signal
import socket
import subprocess
import sys
import threading
import uuid
from pathlib import Path
from time import monotonic, sleep

import pytest
from error_types import INVALID_ARGUMENTS

from lore import Lore, external_root, strip_protocol
from lore_parsers import last_service_status
from service_util import (
    LORE_NO_SERVICE_EXECUTABLE_MESSAGE,
    LORE_NO_SERVICE_MESSAGE,
    LORE_SERVICE_CLAIM_REFUSED_MESSAGE,
    LORE_SERVICE_ENVIRONMENT,
    LORE_SERVICE_RUNNING_MESSAGE,
    FRAME_MESSAGE,
    FRAME_REFUSAL,
    FRAME_STOP,
    FRAME_STOP_RESULT,
    SERVICE_UNAVAILABLE,
    held_lock,
    read_frame,
    service_claim_path,
    service_socket_path,
    uds_accept,
    uds_connect,
    uds_listen,
    write_frame,
    write_hello,
    stop_lore_service,
    LORE_SERVICE_STATUS_LABELS,
    LORE_EXTERNAL_ROOT_STATUS_LABELS,
)
from test_repository_info import get_instance_id
from test_utils import register_a_file_as_a_shared_store

logger = logging.getLogger(__name__)

# Commands run at once with no service running. Each of them starts one, only
# one of those can hold the socket, and the rest have to reach the one that does.
CONCURRENT_COMMAND_COUNT = 5


def _same_file_path(left: str, right: str) -> bool:
    """Whether two paths name the same file, after the differences that do not
    change which file that is: a symlinked or relative path, and, on Windows,
    the case and the separator."""
    return os.path.normcase(os.path.realpath(left)) == os.path.normcase(
        os.path.realpath(right)
    )


def service_command_environment(repo: Lore) -> dict[str, str]:
    """The environment a command run outside the `Lore` wrapper needs to reach
    the service, matching what the wrapper sets for its own commands."""
    return repo.sandboxed_env(**LORE_SERVICE_ENVIRONMENT)


@pytest.mark.smoke
def test_service_call(new_lore_repo, background_lore_service):
    repo: Lore = new_lore_repo(environment_vars=LORE_SERVICE_ENVIRONMENT.copy())

    # Add a single file so status has output
    file_name = "test.uasset"
    with repo.open_file(file_name, "w+b") as output_file:
        output_file.write(os.urandom(30))

    repo.stage(scan=True)

    status_output = repo.status()

    # Assert that single file is added
    assert "A " + file_name in map(
        lambda line: line.strip(" "), status_output.splitlines()
    )


@pytest.mark.smoke
def test_a_command_starts_the_service_when_none_is_running(
    new_lore_repo, stops_background_services, global_dir_name
):
    """A command in service mode that finds nothing listening starts a service
    and runs on it, rather than failing outright.

    Only the start is asserted. Whether state written through a service can be
    read back afterwards depends on when that service flushes it, which is a
    question about the service's guarantees rather than about starting one;
    `test_service_call` covers a write and a read against a service held open
    across both.
    """
    # Built without service mode, so nothing is listening when the command below
    # runs: the fixture cleared any service, and creating the repository started
    # none.
    repo: Lore = new_lore_repo()

    command = subprocess.run(
        [repo.lore_executable_path, "--repository", repo.path, "status"],
        capture_output=True,
        text=True,
        env=service_command_environment(repo),
        cwd=repo.path,
    )
    output = command.stdout + command.stderr

    assert command.returncode == 0, (
        f"a command that finds no service must start one and run: {output}"
    )
    # In service mode the command has no local path to fall back on, so output
    # at all means it reached a service.
    assert "On branch" in output, f"the command must report the repository: {output}"

    # The service it started outlives it, which is what stopping one here reports.
    assert LORE_NO_SERVICE_MESSAGE not in stop_lore_service(
        repo.lore_executable_path, global_dir_name
    ), "the command must leave the service it started running"


@pytest.mark.smoke
def test_relaying_without_an_executable_or_running_service_fails(
    new_lore_repo, stops_background_services, global_dir_name
):
    """A command that tries to relay without an executable set and without a
    running service fails with ServiceUnavailable.

    Commands can use a service that is already running, but starting one when
    none is running requires an executable. Without either, the command cannot
    proceed.
    """
    repo: Lore = new_lore_repo()

    env = repo.sandboxed_env(**LORE_SERVICE_ENVIRONMENT)
    # Left unnamed on purpose, which is the whole of what this test is about, so
    # the name `sandboxed_env` supplies for the other tests is dropped again.
    env.pop("LORE_SERVICE_EXECUTABLE", None)

    command = subprocess.run(
        [repo.lore_executable_path, "--repository", repo.path, "status"],
        capture_output=True,
        text=True,
        env=env,
        cwd=repo.path,
    )
    output = command.stdout + command.stderr

    assert command.returncode == SERVICE_UNAVAILABLE, (
        f"the command must fail with ServiceUnavailable: {output}"
    )

    # Nothing to stop proves nothing was started.
    assert LORE_NO_SERVICE_MESSAGE in stop_lore_service(
        repo.lore_executable_path, global_dir_name
    ), "the command must not have started a service"


@pytest.mark.smoke
def test_relaying_without_an_executable_uses_a_running_service(
    new_lore_repo, background_lore_service
):
    """A command that tries to relay without an executable set can still use a
    service that is already running.

    This allows a user to start a service manually with `lore service run` and
    have commands use it without configuring an executable.
    """
    repo: Lore = new_lore_repo()

    env = repo.sandboxed_env(**LORE_SERVICE_ENVIRONMENT)
    # Left unnamed on purpose: the running service is enough.
    env.pop("LORE_SERVICE_EXECUTABLE", None)

    command = subprocess.run(
        [repo.lore_executable_path, "--repository", repo.path, "status"],
        capture_output=True,
        text=True,
        env=env,
        cwd=repo.path,
    )
    output = command.stdout + command.stderr

    assert command.returncode == 0, (
        f"the command must succeed using the running service: {output}"
    )
    assert "On branch" in output, f"the command must report the repository: {output}"


@pytest.mark.smoke
def test_turning_relaying_on_without_an_executable_reports_it(new_lore_repo):
    """Turning relaying on with no executable named warns that commands will fail
    if no service is already running.

    Commands can use a running service without an executable, but cannot start
    one. The warning is reported here rather than on each command: the decision
    happens before a command has anywhere to send a message, and this is the
    point at which the advice can be acted on.

    Run through subprocess rather than `repo.run()` because the test environment
    always names an executable, and this test is specifically about having none.
    """
    repo: Lore = new_lore_repo()

    # An environment with no executable set, which is the whole point of this test.
    env = repo.sandboxed_env()
    env.pop("LORE_SERVICE_EXECUTABLE", None)

    def run_service_command(*args: str) -> str:
        result = subprocess.run(
            [repo.lore_executable_path, "service", *args],
            capture_output=True,
            text=True,
            env=env,
        )
        return result.stdout + result.stderr

    output = run_service_command("set-use-automatically", "true")
    assert LORE_NO_SERVICE_EXECUTABLE_MESSAGE in output, (
        f"turning relaying on with no executable named must warn: {output}"
    )

    # With one named, commands can start a service when needed.
    named = run_service_command("set-executable", repo.lore_executable_path)
    assert LORE_NO_SERVICE_EXECUTABLE_MESSAGE not in named, (
        f"naming the executable must silence the warning: {named}"
    )

    # Clearing it brings back the warning about needing a running service.
    cleared = run_service_command("set-executable", "")
    assert LORE_NO_SERVICE_EXECUTABLE_MESSAGE in cleared, (
        f"clearing the executable with relaying on must warn again: {cleared}"
    )


@pytest.mark.smoke
def test_commands_run_at_once_all_reach_one_service(
    new_lore_repo, stops_background_services, tmp_path
):
    """Commands that all find no service all start one, and only one of those
    can hold the socket. The callers whose service lost it must run on the one
    that won rather than fail, and the services that lost must exit rather than
    run on where nothing can reach them to stop them.

    The services run from a copy of the executable under a name of this test's
    own, so that the ones left once the winner stops are found by name alone,
    apart from any service another test or worker runs."""
    # Set the repository up without service mode, so that nothing is listening
    # when the commands below start.
    repo: Lore = new_lore_repo()

    file_name = "test.uasset"
    with repo.open_file(file_name, "w+b") as output_file:
        output_file.write(os.urandom(30))
    repo.stage(scan=True)

    # The services run from a copy under a name no other process has, because
    # the check below finds them by that name and ends every process that has it.
    # Run from the build under test, the same check would also find, and end,
    # services that other tests, other xdist workers or the developer are running
    # from that build.
    service_executable = tmp_path / (
        f"lore-at-once-{uuid.uuid4().hex[:8]}" + Path(repo.lore_executable_path).suffix
    )
    shutil.copy2(repo.lore_executable_path, service_executable)
    environment = repo.sandboxed_env(
        **LORE_SERVICE_ENVIRONMENT, LORE_SERVICE_EXECUTABLE=str(service_executable)
    )
    command_args = [repo.lore_executable_path, "--repository", repo.path, "status"]
    logger.info(
        "Executing %d Lore commands at once: %s", CONCURRENT_COMMAND_COUNT, command_args
    )
    commands = [
        subprocess.Popen(
            command_args,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            env=environment,
            cwd=repo.path,
        )
        for _ in range(CONCURRENT_COMMAND_COUNT)
    ]

    outputs = [command.communicate()[0] for command in commands]

    try:
        for index, command in enumerate(commands):
            assert command.returncode == 0, (
                f"Command {index} of {CONCURRENT_COMMAND_COUNT} failed with "
                f"{command.returncode}: {outputs[index]}"
            )
            assert "A " + file_name in map(
                lambda line: line.strip(" "), outputs[index].splitlines()
            ), f"Command {index} must have reached a service: {outputs[index]}"

        stop = subprocess.run(
            [repo.lore_executable_path, "service", "stop"],
            capture_output=True,
            text=True,
            env=environment,
            check=False,
        )
        deadline = monotonic() + 10
        while (
            left := processes_running(service_executable)
        ) and monotonic() < deadline:
            sleep(0.1)
        assert not left, (
            f"{len(left)} service(s) still run once the one that answered has "
            f"stopped ({stop.stdout}{stop.stderr}): processes {left}"
        )
    finally:
        # Ended either way, so that a failure leaves nothing running.
        for pid in processes_running(service_executable):
            with contextlib.suppress(OSError):
                os.kill(pid, signal.SIGTERM)


@pytest.mark.smoke
def test_status_reports_the_running_service_and_its_metadata(
    new_lore_repo, stops_background_services
):
    """`service status` reports the service that is running, along with the
    metadata an operator asks it for.

    Against a service this test started, so that reporting one is distinct from
    reporting whatever the machine happened to have running.
    """
    repo: Lore = new_lore_repo()
    repo.run(["service", "start"])

    status = repo.service_status()
    # Both ways round: "Lore service is running" is a substring of "No Lore
    # service is running", so the first assertion alone would pass against the
    # output that says the opposite.
    assert LORE_SERVICE_RUNNING_MESSAGE in status, (
        f"status must report the running service: {status}"
    )
    assert LORE_NO_SERVICE_MESSAGE not in status, (
        f"status must not report the service as not running: {status}"
    )
    for label in LORE_SERVICE_STATUS_LABELS + LORE_EXTERNAL_ROOT_STATUS_LABELS:
        assert label in status, f"status must report {label!r}: {status}"
    assert "Runs inside another program: no" in status, (
        f"the service the CLI runs is its own program: {status}"
    )

    # The whole path rather than the file name, which every build of the client
    # shares: this is what makes the report worth reading, because an operator
    # uses it to tell which build is serving the machine.
    reported = next(
        (
            line.split("Executable:", 1)[1].strip()
            for line in status.splitlines()
            if "Executable:" in line
        ),
        None,
    )
    assert reported is not None, f"status must report an executable: {status}"
    assert _same_file_path(reported, repo.lore_executable_path), (
        f"status must name the build under test as the service: reported "
        f"{reported!r}, expected {repo.lore_executable_path!r}"
    )


@pytest.mark.smoke
def test_status_reports_no_service_rather_than_failing_to_reach_one(
    new_lore_repo, stops_background_services, lore_service_runner
):
    """With nothing running, `service status` says so and succeeds.

    A connection error would be the wrong answer: the question was whether a
    service is running, and it was answered.
    """
    repo: Lore = new_lore_repo()

    status = repo.service_status()
    assert LORE_NO_SERVICE_MESSAGE in status, (
        f"status must report that no service is running: {status}"
    )
    # Nothing to report about a service that is not running, so the metadata is
    # left off rather than printed as zeroes.
    for label in LORE_SERVICE_STATUS_LABELS:
        assert label not in status, (
            f"status must not report {label!r} with no service running: {status}"
        )
    # The external directories belong to the global data directory, not to a
    # service, so they are reported either way.
    for label in LORE_EXTERNAL_ROOT_STATUS_LABELS:
        assert label in status, (
            f"status must report {label!r} with no service running: {status}"
        )

    # Asking did not start one: a query must not change what it reports on.
    assert LORE_NO_SERVICE_MESSAGE in stop_lore_service(
        repo.lore_executable_path, lore_service_runner.global_dir_name
    ), "status must not start a service in order to report on one"


@pytest.mark.smoke
def test_start_against_a_running_service_prints_what_it_buffered(
    new_lore_repo, global_dir_name, lore_service_runner
):
    """`service start` against a running service asks it for its status, and
    prints the messages the service buffered while no command ran, as logs of
    their level, and nothing else of the status.

    A file stands where a registered shared store would be, so the service warns
    at start that it can't open it. `service run` drains nothing, so the warning
    is still buffered when the start asks."""
    repo: Lore = new_lore_repo()
    broken_store = register_a_file_as_a_shared_store(global_dir_name)
    lore_service_runner.start()

    started = repo.run(["service", "start"])

    assert f"Unable to open shared store at {broken_store}" in started, (
        f"the start prints the warning the service buffered: {started}"
    )
    for label in LORE_SERVICE_STATUS_LABELS + LORE_EXTERNAL_ROOT_STATUS_LABELS:
        assert label not in started, (
            f"the start prints none of the status's {label!r}: {started}"
        )


@pytest.mark.smoke
def test_start_reports_a_reachable_service_whether_or_not_it_started_one(
    new_lore_repo, stops_background_services
):
    """`service start` asks for a service to be running. It starts one when none
    is, and reports the one that is running when one already is."""
    repo: Lore = new_lore_repo()

    started = repo.run(["service", "start"])
    assert LORE_SERVICE_RUNNING_MESSAGE in started.splitlines(), (
        f"The first start must report a running service: {started}"
    )

    already_running = repo.run(["service", "start"])
    assert LORE_SERVICE_RUNNING_MESSAGE in already_running.splitlines(), (
        f"A second start must report the service already running: {already_running}"
    )


@pytest.mark.smoke
def test_start_with_no_executable_named_serves_from_the_client_that_ran_it(
    new_lore_repo, stops_background_services
):
    """`service start` asks for a service outright, so with no executable named
    the `lore` that ran it starts one from itself, as the configuration reference
    describes. Relaying a command still needs one named, which
    `test_relaying_without_an_executable_or_running_service_fails` holds."""
    repo: Lore = new_lore_repo()
    env = repo.sandboxed_env()
    # Left unnamed on purpose, so the name `sandboxed_env` supplies is dropped.
    env.pop("LORE_SERVICE_EXECUTABLE", None)

    def service(command: str) -> str:
        ran = subprocess.run(
            [repo.lore_executable_path, "service", command],
            capture_output=True,
            text=True,
            env=env,
            cwd=repo.path,
        )
        output = ran.stdout + ran.stderr
        assert ran.returncode == 0, f"service {command} must succeed: {output}"
        return output

    started = service("start")
    assert LORE_SERVICE_RUNNING_MESSAGE in started.splitlines(), started

    status = service("status")
    reported = next(
        (
            line.split("Executable:", 1)[1].strip()
            for line in status.splitlines()
            if "Executable:" in line
        ),
        None,
    )
    assert reported is not None, f"status must report an executable: {status}"
    assert _same_file_path(reported, repo.lore_executable_path), (
        f"the service must be the client that started it: reported {reported!r}, "
        f"expected {repo.lore_executable_path!r}"
    )


@pytest.mark.smoke
@pytest.mark.skipif(
    platform.system() == "Linux", reason="Linux serves FUSE, so a FUSE clone starts a service"
)
def test_a_fuse_clone_off_linux_starts_no_service(
    new_lore_repo, stops_background_services, lore_service_runner
):
    """Off Linux, which serves no FUSE clone, a FUSE clone fails without starting a
    service to refuse it."""
    repo: Lore = new_lore_repo()
    clone_path = str(Path(repo.path).parent / Lore.generate_random_name("fuse-clone"))

    command = subprocess.run(
        [
            *(repo.lore_executable_path, "--repository", repo.path),
            *("repository", "clone", repo.remote_path, clone_path),
            *("--vfs", "fuse", "--use-shared-store"),
        ],
        capture_output=True,
        text=True,
        env=repo.sandboxed_env(),
        cwd=repo.path,
    )

    assert command.returncode != 0, command.stdout + command.stderr
    assert LORE_NO_SERVICE_MESSAGE in stop_lore_service(
        repo.lore_executable_path, lore_service_runner.global_dir_name
    ), "the clone must not have started a service"


@pytest.mark.smoke
def test_stop_ends_the_service_and_reports_when_there_is_none(
    new_lore_repo, stops_background_services
):
    """`service stop` stops the running service. With none running it reports
    that, rather than failing or starting one to stop."""
    repo: Lore = new_lore_repo()
    repo.run(["service", "start"])

    stopped = repo.run(["service", "stop"])
    assert LORE_NO_SERVICE_MESSAGE not in stopped, (
        f"The stop must have found the running service: {stopped}"
    )

    # No wait in between: a stop returns only once the socket is free, so the
    # next command sees no service rather than one that is still shutting down.
    with_none_running = repo.run(["service", "stop"])
    assert LORE_NO_SERVICE_MESSAGE in with_none_running, (
        f"A stop with no service running must report that: {with_none_running}"
    )


@pytest.mark.smoke
def test_the_api_reports_the_status_when_no_service_is_running(
    new_lore_repo, lore_library_path, stops_background_services, global_dir_name
):
    """`lore_service_status` succeeds with nothing running, as the CLI's
    `service status` does. Asking whether a service is running is answered by
    there being none, rather than failing to reach one.

    Through the C API rather than the CLI: the CLI wraps this entry point, so
    driving it covers the wrapper and not what an SDK consumer calls.
    """
    repo: Lore = new_lore_repo()

    assert repo.service_capi(lore_library_path, "service-status") == 0, (
        "a status with no service running must succeed"
    )

    # Asking did not start one, which is the other half of what a query must
    # not do. The API's code says the call succeeded, not what it left behind.
    assert LORE_NO_SERVICE_MESSAGE in stop_lore_service(
        repo.lore_executable_path, global_dir_name
    ), "the API's status must not start a service in order to report on one"


@pytest.mark.smoke
def test_the_api_reports_the_status_of_a_running_service(
    new_lore_repo, lore_library_path, stops_background_services, global_dir_name
):
    """The same call against a service that is running reaches it and succeeds.

    Paired with the test above because neither tells you much alone: a status
    that reported success without reaching anything passes the not-running
    case, and one that could only answer from inside the service passes
    nothing.
    """
    repo: Lore = new_lore_repo()
    repo.run(["service", "start"])

    assert repo.service_capi(lore_library_path, "service-status") == 0, (
        "a status must reach the running service and succeed"
    )

    # The service is still there afterwards: a query reports on what it finds
    # rather than disturbing it.
    assert LORE_NO_SERVICE_MESSAGE not in stop_lore_service(
        repo.lore_executable_path, global_dir_name
    ), "the API's status must leave the running service alone"


@pytest.mark.smoke
def test_service_resolves_relative_paths_against_caller(
    new_lore_repo, lore_service_runner, tmp_path
):
    """Relative paths belong to the directory the command was run in.

    The service resolves them, and its own working directory is unrelated to
    the caller's, so a service started elsewhere must not pull them towards
    itself. Every other service test passes an absolute repository path, which
    cannot catch this.
    """
    # Start the service in a directory unrelated to where the commands run, so
    # that a relative path resolved there rather than at the caller would show.
    service_directory = tmp_path / "service_elsewhere"
    caller_directory = tmp_path / "caller"
    service_directory.mkdir()
    caller_directory.mkdir()
    lore_service_runner.start(str(service_directory))

    # Seed a remote to clone from. Routed through the service like the rest,
    # but against the repository's own absolute path, so unaffected by the
    # service's directory.
    source: Lore = new_lore_repo(environment_vars=LORE_SERVICE_ENVIRONMENT.copy())
    with source.open_file("seed.txt", "w+") as seed_file:
        seed_file.write("seed\n")
    source.stage(scan=True, offline=True)
    source.commit("Seed", offline=True)
    source.push()

    # Clone to a relative path from the caller's directory. It must land there,
    # not under the service's directory.
    clone_name = "relative_clone"
    source.run(
        ["repository", "clone", source.remote_path, clone_name],
        cwd=str(caller_directory),
        use_os_dir=True,
    )

    clone_path = caller_directory / clone_name
    assert (clone_path / ".lore").is_dir(), (
        f"Clone must land under the caller's directory, not the service's. "
        f"{caller_directory} contains {list(caller_directory.iterdir())}"
    )
    assert not (service_directory / clone_name).exists(), (
        f"Clone must not land under the service's directory. "
        f"{service_directory} contains {list(service_directory.iterdir())}"
    )

    # Stage a relative path from inside the clone.
    clone = Lore(
        lore_executable_path=source.lore_executable_path,
        path=str(clone_path),
        name=clone_name,
        base_env=source.base_env,
        environment_vars=LORE_SERVICE_ENVIRONMENT.copy(),
        remote_url=source.remote,
        remote_path=source.remote_path,
        create_repo=False,
    )
    file_name = "added.uasset"
    (clone_path / file_name).write_bytes(os.urandom(30))
    clone.stage(file_name, relative_paths=True)

    status_output = clone.status()
    assert "A " + file_name in map(
        lambda line: line.strip(" "), status_output.splitlines()
    ), f"Staged file should show as added: {status_output}"


# What can be sent to a service to ask it to stop. Windows has no SIGTERM to
# send: `Popen.send_signal(SIGTERM)` there ends the process outright. A console
# signal is the graceful route, and Ctrl-Break is the one that can be aimed at a
# process in a group of its own, which is how the runner starts the service.
TERMINATION_SIGNALS = (
    [signal.CTRL_BREAK_EVENT]
    if platform.system() == "Windows"
    else [signal.SIGTERM, signal.SIGINT]
)


@pytest.mark.smoke
@pytest.mark.parametrize("termination_signal", TERMINATION_SIGNALS)
def test_the_service_shuts_down_cleanly_on_a_signal(
    lore_service_runner, tmp_path, termination_signal
):
    """A termination signal stops the service rather than ending it outright, so
    it releases its socket and exits 0.

    The handlers are registered before the socket is bound, which is what makes
    this hold for the whole time the service is reachable rather than only once
    it has reached its wait.
    """
    service_directory = tmp_path / f"service_{termination_signal}"
    service_directory.mkdir()
    service = lore_service_runner.start(str(service_directory))

    service.send_signal(termination_signal)
    try:
        code = service.wait(timeout=30)
    except subprocess.TimeoutExpired:
        service.kill()
        pytest.fail(f"the service did not exit on {termination_signal!r}")

    assert code == 0, (
        f"the service must stop rather than be killed by {termination_signal!r}, "
        f"got exit code {code}"
    )


@pytest.mark.smoke
def test_stops_run_at_once_all_report_success(new_lore_repo, stops_background_services):
    """Two stops racing one live service both report success.

    The one whose request finds the service already gone must still exit 0: it
    asked for no service to be running, and none is.
    """
    repo: Lore = new_lore_repo()

    env = repo.sandboxed_env()

    # Repeated, because which stop loses the race is timing rather than
    # something the test can choose.
    for attempt in range(3):
        started = repo.run(["service", "start"])
        assert LORE_SERVICE_RUNNING_MESSAGE in started.splitlines(), (
            f"attempt {attempt} must have a service to stop: {started}"
        )

        stops = [
            subprocess.Popen(
                [repo.lore_executable_path, "service", "stop"],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                env=env,
            )
            for _ in range(2)
        ]
        for index, stop in enumerate(stops):
            output = stop.communicate(timeout=30)[0]
            assert stop.returncode == 0, (
                f"stop {index} of attempt {attempt} failed with "
                f"{stop.returncode}: {output}"
            )


@pytest.mark.smoke
def test_the_setters_write_the_settings_the_config_reference_documents(
    new_lore_repo, global_dir_name
):
    """Both settings reach the shared config under the documented names, and
    clearing them removes them rather than storing a value that reads as unset.

    Asserted on the file rather than on what the setter printed: a setter that
    reports correctly while writing the wrong key passes otherwise, and the file
    is what the next process reads.
    """
    repo: Lore = new_lore_repo()
    config = Path(global_dir_name) / "config" / "config.toml"

    repo.run(["service", "set-executable", repo.lore_executable_path])
    repo.run(["service", "set-use-automatically", "true"])

    written = config.read_text(encoding="utf-8")
    assert "[service]" in written, written
    assert "executable = " in written, written
    assert "use_automatically = true" in written, written

    repo.run(["service", "set-executable", ""])
    repo.run(["service", "set-use-automatically", "false"])

    cleared = config.read_text(encoding="utf-8")
    assert "executable = " not in cleared, cleared
    assert "use_automatically" not in cleared, cleared


@pytest.mark.smoke
def test_the_setters_store_nothing_in_a_dry_run(new_lore_repo, global_dir_name):
    """`service set-executable --dry-run` and `service set-use-automatically --dry-run` say
    what they would set and leave the shared config as it was."""
    repo: Lore = new_lore_repo()
    config = Path(global_dir_name) / "config" / "config.toml"

    def config_text() -> str | None:
        return config.read_text(encoding="utf-8") if config.exists() else None

    before = config_text()

    named = repo.run(
        ["service", "set-executable", repo.lore_executable_path], dry_run=True
    )
    automatic = repo.run(["service", "set-use-automatically", "true"], dry_run=True)

    assert "would be set to" in named, named
    assert "would be carried out by the service" in automatic, automatic
    assert config_text() == before, "a dry run changed the shared config"


@pytest.mark.smoke
def test_a_command_that_reaches_no_service_reports_service_unavailable(
    new_lore_repo, stops_background_services, global_dir_name
):
    """The exit code an integrator driving the CLI branches on: the command never
    ran, because no service could be reached or started.

    Distinct from the command itself failing, which is the whole point of the
    code. Shown without a real service by naming an executable that cannot be
    spawned, and controlled against the same command forced to run locally.
    """
    repo: Lore = new_lore_repo()

    env = repo.sandboxed_env(
        **LORE_SERVICE_ENVIRONMENT,
        LORE_SERVICE_EXECUTABLE=str(Path(global_dir_name) / "no-such-lore-binary"),
    )

    command_args = [repo.lore_executable_path, "--repository", repo.path, "status"]
    routed = subprocess.run(
        command_args,
        capture_output=True,
        text=True,
        env=env,
        cwd=repo.path,
        check=False,
    )
    output = routed.stdout + routed.stderr
    assert routed.returncode == SERVICE_UNAVAILABLE, (
        f"expected the service-unavailable code {SERVICE_UNAVAILABLE}, got "
        f"{routed.returncode}: {output}"
    )

    # Control: the same command forced to run where it was called succeeds, so
    # the failure above was the routing rather than the command.
    local_env = dict(env)
    local_env["LORE_USE_SERVICE"] = "0"
    local = subprocess.run(
        command_args,
        capture_output=True,
        text=True,
        env=local_env,
        cwd=repo.path,
        check=False,
    )
    assert local.returncode == 0, (
        f"forcing local execution must not reach for the service: "
        f"{local.stdout}{local.stderr}"
    )


@contextlib.contextmanager
def held_claim(socket_name: str):
    """Holds the claim on `socket_name` as a service would, for a test to see
    what a service started meanwhile does: an exclusive lock on the file a
    service locks, which conflicts with the one it takes on either system."""
    claim = service_claim_path(socket_name)
    claim.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with held_lock(claim):
        yield


def processes_running(executable: Path) -> list[int]:
    """The processes running `executable`, by its file name on Windows, where
    `tasklist` matches no more than that, and by its path elsewhere."""
    if sys.platform == "win32":
        listing = subprocess.run(
            ["tasklist", "/FO", "CSV", "/NH", "/FI", f"IMAGENAME eq {executable.name}"],
            capture_output=True,
            text=True,
            check=True,
        ).stdout
        return [
            int(row[1])
            for row in csv.reader(listing.splitlines())
            if len(row) > 1 and row[0].lower() == executable.name.lower()
        ]
    listing = subprocess.run(
        ["ps", "-A", "-o", "pid=", "-o", "args="],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    return [
        int(pid)
        for pid, _, args in (
            line.strip().partition(" ") for line in listing.splitlines()
        )
        if args.strip().split(" ", 1)[0] == str(executable)
    ]


def catches_sigterm(pid: int) -> bool:
    """Whether the process has a handler for SIGTERM, read from its status."""
    status = Path(f"/proc/{pid}/status").read_text()
    caught = next(line for line in status.splitlines() if line.startswith("SigCgt:"))
    return bool(int(caught.split()[1], 16) & (1 << (signal.SIGTERM - 1)))


# Seconds the service keeps a connection open once no command is using it, in the
# test that closes them: long enough for the next command to reach it first.
IDLE_CONNECTION_TIMEOUT = 5


def descriptor_target(descriptor: Path) -> str | None:
    """What a descriptor in /proc links to, or `None` once it has closed."""
    try:
        return os.readlink(descriptor)
    except OSError:
        return None


def udp_sockets(pid: int) -> set[str]:
    """The inodes of the UDP sockets the process holds open: those of its descriptors
    in /proc whose `system.sockprotoname` attribute names `UDP` or `UDPv6`.

    Each socket is read from its own descriptor, so one the process holds is counted
    whatever sockets other processes open and close meanwhile. A descriptor that
    closes or links elsewhere during the walk is skipped, and the attribute of a
    socket still open that can't be read raises."""
    held = set()
    for descriptor in Path(f"/proc/{pid}/fd").iterdir():
        target = descriptor_target(descriptor)
        if target is None or not target.startswith("socket:["):
            continue
        try:
            protocol = os.getxattr(descriptor, "system.sockprotoname")
        except OSError:
            if descriptor_target(descriptor) == target:
                raise
            continue
        if descriptor_target(descriptor) != target:
            continue
        if protocol.rstrip(b"\0") in (b"UDP", b"UDPv6"):
            held.add(target[len("socket:[") : -1])
    return held


@pytest.mark.smoke
@pytest.mark.skipif(
    platform.system() != "Linux", reason="reads the service's sockets from /proc"
)
def test_the_service_closes_connections_no_command_has_used_for_the_timeout(
    new_lore_repo, lore_service_runner, global_dir_name
):
    """The service keeps the connections a command opened for the next command,
    which reuses them, and closes them once no command has used them for
    `[service] idle_connection_timeout` seconds. A command after that connects
    again.

    Read from the service's UDP sockets, one for each storage connection, so a
    connection the service closed but still holds would show as open.
    """
    config = Path(global_dir_name) / "config" / "config.toml"
    config.parent.mkdir(parents=True, exist_ok=True)
    config.write_text(
        f"[service]\nidle_connection_timeout = {IDLE_CONNECTION_TIMEOUT}\n",
        encoding="utf-8",
    )
    service = lore_service_runner.start()
    before = udp_sockets(service.pid)
    repo: Lore = new_lore_repo(environment_vars=LORE_SERVICE_ENVIRONMENT.copy())
    with repo.open_file("pushed.txt", "w+") as written:
        written.write("pushed\n")
    repo.stage(scan=True, offline=True)
    repo.commit("Add pushed.txt", offline=True)

    repo.push()
    opened = udp_sockets(service.pid) - before
    assert opened, "the push left no storage connection open in the service"

    repo.sync()
    used = monotonic()
    assert udp_sockets(service.pid) - before == opened, (
        "the sync connected again rather than reusing the push's connections"
    )

    deadline = used + IDLE_CONNECTION_TIMEOUT + 30
    while udp_sockets(service.pid) & opened and monotonic() < deadline:
        sleep(0.2)
    assert not udp_sockets(service.pid) & opened, (
        "the service kept its connections open past the timeout"
    )
    assert monotonic() - used >= IDLE_CONNECTION_TIMEOUT - 1, (
        "the service closed its connections before the timeout"
    )

    repo.sync()
    assert udp_sockets(service.pid) - before - opened, (
        "the sync after the connections closed opened none"
    )


@pytest.mark.smoke
@pytest.mark.skipif(
    platform.system() != "Linux", reason="reads the signal mask from /proc"
)
def test_a_service_waiting_on_a_claimed_socket_stops_on_a_signal(
    lore_service_runner, lore_service_socket
):
    """A service that finds the socket claimed waits for the holder to answer
    before it exits, and a termination signal ends that wait."""
    with held_claim(lore_service_socket):
        waiting, log_path = lore_service_runner.launch()
        deadline = monotonic() + 10
        while (
            monotonic() < deadline
            and waiting.poll() is None
            and not catches_sigterm(waiting.pid)
        ):
            with contextlib.suppress(subprocess.TimeoutExpired):
                waiting.wait(timeout=0.05)
        alive = waiting.poll() is None
        signalled = monotonic()
        waiting.terminate()
        with contextlib.suppress(subprocess.TimeoutExpired):
            waiting.wait(timeout=5)
        waited = monotonic() - signalled

    output = log_path.read_text(errors="replace")
    assert alive, f"the service exited before the signal: {output}"
    assert waiting.poll() is not None and waited < 5, (
        f"the service ended {waited:.1f}s after the signal: {output}"
    )
    assert (
        LORE_SERVICE_CLAIM_REFUSED_MESSAGE in output
        and "stopped waiting for it on a quit" in output
    ), f"the signal ends the wait on the claim: {output}"


def test_a_service_waiting_on_a_claimed_socket_nobody_answers_on_gives_up(
    lore_service_runner, lore_service_socket
):
    """A service that finds the socket claimed, by a holder that never answers,
    exits once its wait runs out and says that nothing answered."""
    with held_claim(lore_service_socket):
        waiting, log_path = lore_service_runner.launch()
        waiting.wait(timeout=60)

    output = log_path.read_text(errors="replace")
    assert (
        LORE_SERVICE_CLAIM_REFUSED_MESSAGE in output
        and "it did not answer in time" in output
    ), f"the refusal says nothing answered: {output}"


@pytest.mark.smoke
def test_a_second_service_exits_rather_than_take_the_socket(
    lore_service_runner, tmp_path
):
    """A service started while another serves the socket exits without serving,
    and the first keeps answering. Commands that find no service each start one,
    so services started at once are the ordinary case. On Windows, binding
    deletes the socket file even under a service listening on it, so without a
    claim the second took the socket and the first ran on unreachable, holding
    the mounts it made, with nothing able to stop it."""
    first = lore_service_runner.start()
    second, log_path = lore_service_runner.launch(str(tmp_path))
    with contextlib.suppress(subprocess.TimeoutExpired):
        second.wait(timeout=60)

    output = log_path.read_text(errors="replace")
    assert second.poll() is not None, f"the second service still runs: {output}"
    assert LORE_SERVICE_CLAIM_REFUSED_MESSAGE in output, (
        f"the second service refuses the claimed socket: {output}"
    )
    status = subprocess.run(
        [lore_service_runner.lore_executable_path, "service", "status"],
        capture_output=True,
        text=True,
        env=lore_service_runner.lore_subprocess_env,
        check=False,
    )
    assert first.poll() is None, "the first service still runs"
    assert LORE_SERVICE_RUNNING_MESSAGE in status.stdout.splitlines(), (
        f"the first service still answers: {status.stdout}{status.stderr}"
    )


# Schemas no build has: a hello carrying them is one from a client of another
# build.
FOREIGN_SCHEMAS = (0x1111111111111111, 0x2222222222222222)


def run_service_command(
    lore_service_runner, *args: str
) -> subprocess.CompletedProcess[str]:
    """Runs `lore service <args>` against this run's socket."""
    return subprocess.run(
        [lore_service_runner.lore_executable_path, "service", *args],
        capture_output=True,
        text=True,
        env=lore_service_runner.lore_subprocess_env,
        check=False,
        timeout=60,
    )


@pytest.mark.smoke
def test_a_service_refuses_a_client_of_another_build(
    lore_service_runner, lore_service_socket
):
    """A service refuses a client whose message schemas differ from its own,
    before it decodes the command the client sent after its hello, says why,
    and goes on serving clients of its own build. The refusal reaches the
    service's log, which `service status` hands back."""
    service = lore_service_runner.start()

    with uds_connect(service_socket_path(lore_service_socket)) as connection:
        connection.settimeout(30)
        write_hello(connection, *FOREIGN_SCHEMAS)
        # A command its service would fail to decode, sent back-to-back with
        # the hello as a client sends its first.
        write_frame(connection, FRAME_MESSAGE, b"not a command of this build")
        answer = read_frame(connection)
        assert answer is not None, "the service closed without answering"
        kind, payload = answer
        reason = payload.decode()
        assert kind == FRAME_REFUSAL, (
            f"expected a refusal, got frame {kind}: {payload!r}"
        )
        assert reason, "the refusal gives a reason"
        assert read_frame(connection) is None, "the service closes a refused connection"

    status = run_service_command(lore_service_runner, "status")
    output = status.stdout + status.stderr
    assert service.poll() is None, f"the service exited on the refusal: {output}"
    assert status.returncode == 0, f"the service serves its own build: {output}"
    assert reason in output, f"the refusal reaches the service's log: {output}"


@pytest.mark.smoke
def test_a_service_stops_on_the_stop_request_of_a_client_of_another_build(
    lore_service_runner, lore_service_socket
):
    """A stop carries no hello, so a service honours it from a client of any
    build: that is how a client replaces a service of another build."""
    service = lore_service_runner.start()

    with uds_connect(service_socket_path(lore_service_socket)) as connection:
        connection.settimeout(30)
        write_frame(connection, FRAME_STOP, bytes([False]))  # Not forced.
        answer = read_frame(connection)
    assert answer is not None, "the service closed without answering the stop"
    kind, payload = answer
    assert kind == FRAME_STOP_RESULT, f"expected a stop result, got frame {kind}"
    status = int.from_bytes(payload[:4], "little", signed=True)
    assert (status, payload[4:]) == (0, b""), f"the stop failed: {payload!r}"
    try:
        code = service.wait(timeout=30)
    except subprocess.TimeoutExpired:
        pytest.fail("the service did not exit on the stop")
    assert code == 0, f"the service exits cleanly on a stop, got exit code {code}"


@contextlib.contextmanager
def fake_service(socket_name: str, answer):
    """Listens on `socket_name` in place of a service, handing each connection
    to `answer`, which plays a service of another build."""
    path = service_socket_path(socket_name)
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    path.unlink(missing_ok=True)
    listener = uds_listen(path)
    stopping = threading.Event()

    def serve():
        while True:
            connection = uds_accept(listener)
            with connection:
                if stopping.is_set():
                    return
                connection.settimeout(30)
                answer(connection)

    server = threading.Thread(target=serve, daemon=True)
    server.start()
    try:
        yield
    finally:
        stopping.set()
        # Wakes the accept the server waits in, so that it sees it is stopping.
        uds_connect(path).close()
        server.join(timeout=30)
        listener.close()
        path.unlink(missing_ok=True)


def answer_as_an_older_protocol(connection: socket.socket):
    """Answers as a service built before the handshake does: it reads the
    first byte, finds a protocol it doesn't read, and closes the connection
    without answering."""
    connection.recv(1)


# `MountsBusy`, which a service serving a busy mount refuses a stop with.
# Paired with its `ffi_code` in `lore-base/src/error.rs`.
MOUNTS_BUSY = 51


@pytest.mark.smoke
def test_a_stop_the_service_refuses_reports_why(
    lore_service_runner, lore_service_socket, stops_background_services
):
    """A service that refuses a stop, as one serving a busy mount does,
    answers with the status and its reason. The client exits with that status
    and prints the reason, which is all a user has to go on. Played by a fake
    service, since only a busy FUSE mount makes a real one refuse."""
    reason = "Mounts are busy: /a-mount-a-shell-is-in"

    def refuse_the_stop(connection: socket.socket):
        request = read_frame(connection)
        assert request is not None and request[0] == FRAME_STOP, request
        write_frame(
            connection,
            FRAME_STOP_RESULT,
            MOUNTS_BUSY.to_bytes(4, "little", signed=True) + reason.encode(),
        )

    with fake_service(lore_service_socket, refuse_the_stop):
        stop = run_service_command(lore_service_runner, "stop")
    output = stop.stdout + stop.stderr
    assert stop.returncode == MOUNTS_BUSY, (
        f"the stop exits with the status the service refused it with: {output}"
    )
    assert reason in output, f"the stop prints the service's reason: {output}"


@pytest.mark.smoke
def test_a_client_reports_a_service_of_an_older_protocol_as_unavailable(
    lore_service_runner, lore_service_socket, stops_background_services
):
    """A service that predates the handshake closes the connection rather than
    answer the hello. The client fails a command and a stop with the
    service-unavailable code, rather than as an internal error."""
    with fake_service(lore_service_socket, answer_as_an_older_protocol):
        for command in ("status", "stop"):
            result = run_service_command(lore_service_runner, command)
            output = result.stdout + result.stderr
            assert result.returncode == SERVICE_UNAVAILABLE, (
                f"`service {command}` exits with the service-unavailable code "
                f"{SERVICE_UNAVAILABLE}, got {result.returncode}: {output}"
            )


# What `service status` prints of the external root's state while a move hasn't finished.
EXTERNAL_ROOT_MOVING = "a move hasn't finished"


def external_root_repo(
    new_lore_repo, global_dir_name: str, registered: bool = False
) -> tuple[Lore, str, str]:
    """A repository over a shared store, with an external directory planted for it at the
    default location as a virtual instance's would be, whose config names that store, and
    named for the repository's instance where `registered`. Answers the repository, the
    planted external directory's name, and the store."""
    repo: Lore = new_lore_repo(create_repo=False)
    repo.shared_store_create(repo.remote)
    repo.repository_create(use_shared_store=True)
    name = get_instance_id(repo.repository_info()) if registered else uuid.uuid4().hex
    dot_lore = Path(external_root(global_dir_name)) / name / ".lore"
    dot_lore.mkdir(parents=True)
    shutil.copyfile(Path(repo.dot_path()) / "config.toml", dot_lore / "config.toml")
    (dot_lore.parent / "file").write_text("kept")
    store = repo.shared_store_info().stores[strip_protocol(repo.remote)].path
    return repo, name, store


def _wait_for(condition, what: str, timeout: float = 60.0):
    deadline = monotonic() + timeout
    while not condition():
        assert monotonic() < deadline, f"timed out waiting for {what}"
        sleep(0.1)


@contextlib.contextmanager
def held_store(store: str):
    """Holds the lock file of the shared store `store` with an OS lock of the test's own, as
    another process holding the store does."""
    import fcntl

    with open(Path(store) / "immutable" / "lock", "a+") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(lock, fcntl.LOCK_UN)


def _service_status(repo: Lore) -> dict:
    """What `lore --json service status` reports, whether a service runs or not: its last
    `serviceStatus` event, or an empty one where it reports none."""
    return last_service_status(repo.service_status(check=False, json=True))


def _move_ended(repo: Lore) -> bool:
    """Whether `service status` reports the external root's state as other than interrupted: no
    command holding the socket moves the root, and no move is left on disk."""
    state = _service_status(repo).get("externalRootState")
    return state is not None and state != "interrupted"


def _service_runs(repo: Lore) -> bool:
    """Whether `service status` reports a running service."""
    return _service_status(repo).get("running") == 1


def _set_external_directory_process(repo: Lore, target: Path) -> subprocess.Popen:
    """`service set-external-directory` to `target`, run in the background."""
    return subprocess.Popen(
        [repo.lore_executable_path, "service", "set-external-directory", str(target)],
        env=repo.sandboxed_env(),
        cwd=repo.path,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )


@pytest.mark.verified_volume
@pytest.mark.smoke
def test_set_external_directory_moves_the_root_by_rename_and_back(
    new_lore_repo, global_dir_name, scratch_dir, stops_background_services
):
    """A move by rename stops the running service, moves the external directories with the
    root, leaves the redirect at the default location, and starts the service again; moving
    back puts the root at the default location."""
    repo, name, _ = external_root_repo(new_lore_repo, global_dir_name)
    default = Path(global_dir_name) / "data" / "external"
    repo.service_start()
    target = scratch_dir("external-root") / "root"

    repo.service_set_external_directory(target)

    assert (target / name / "file").read_text() == "kept"
    assert Path(external_root(global_dir_name)) == target
    assert default.is_symlink() or default.is_junction()
    assert default.resolve() == target.resolve()
    assert _service_runs(repo)
    status = repo.service_status()
    assert str(target) in status, status

    repo.service_set_external_directory("")

    assert (default / name / "file").read_text() == "kept"
    assert not default.is_symlink() and not default.is_junction()
    assert not target.exists()
    assert _service_runs(repo)


@pytest.mark.verified_volume
@pytest.mark.smoke
def test_set_external_directory_moves_the_root_by_copy_and_back(
    new_lore_repo, global_dir_name, apfs_volume, stops_background_services
):
    """On macOS, a move to another volume stops the running service, copies the external
    directories to the target, leaves the redirect at the default location, and starts the
    service again; moving back copies them to the default location and sets the target aside."""
    repo, name, _ = external_root_repo(new_lore_repo, global_dir_name)
    default = Path(global_dir_name) / "data" / "external"
    repo.service_start()
    target = apfs_volume / "root"

    repo.service_set_external_directory(target)

    assert (target / name / "file").read_text() == "kept"
    assert Path(external_root(global_dir_name)) == target
    assert default.is_symlink()
    assert default.resolve() == target.resolve()
    assert _service_runs(repo)
    status = repo.service_status()
    assert str(target) in status, status

    repo.service_set_external_directory("")

    assert (default / name / "file").read_text() == "kept"
    assert not default.is_symlink()
    assert not target.exists()
    assert _service_runs(repo)


@pytest.mark.verified_volume
@pytest.mark.smoke
def test_set_external_directory_dry_run_and_refusals(
    new_lore_repo, global_dir_name, scratch_dir, stops_background_services
):
    """A dry run changes nothing, and the CLI refuses a target that
    exists, one inside the current root, and `--adopt` with `--abandon`, with
    `InvalidArguments`."""
    repo, name, _ = external_root_repo(new_lore_repo, global_dir_name)
    target = scratch_dir("external-root") / "root"

    repo.service_set_external_directory(target, dry_run=True)

    assert not target.exists()
    assert not (Path(global_dir_name) / "data" / "external-root").exists()
    root = Path(external_root(global_dir_name))
    existing = scratch_dir("external-root-existing", create=True)
    for refused, options in [
        (existing, {}),
        (root / name / "inside", {}),
        (target, {"adopt": True, "abandon": True}),
    ]:
        with pytest.raises(Exception) as error:
            repo.service_set_external_directory(refused, **options)
        assert error.value.returncode == INVALID_ARGUMENTS, (refused, options)
    assert (root / name / "file").read_text() == "kept"


@pytest.mark.verified_volume
@pytest.mark.smoke
def test_set_external_directory_adopt_and_abandon(
    new_lore_repo, global_dir_name, scratch_dir, stops_background_services
):
    """`--adopt` points the setting at a copy of the root and makes the redirect lead there;
    `--abandon` gives up a root that is gone for a new, empty one."""
    repo, name, _ = external_root_repo(new_lore_repo, global_dir_name)
    first = scratch_dir("external-root") / "root"
    repo.service_set_external_directory(first)
    copy = scratch_dir("external-root-copy")
    shutil.copytree(first, copy, symlinks=True)

    repo.service_set_external_directory(copy, adopt=True)

    assert Path(external_root(global_dir_name)) == copy
    assert (copy / name / "file").read_text() == "kept"
    assert (Path(global_dir_name) / "data" / "external").resolve() == copy.resolve()

    shutil.rmtree(copy)
    new = scratch_dir("external-root-new") / "root"
    repo.service_set_external_directory(new, abandon=True)

    assert Path(external_root(global_dir_name)) == new
    assert [entry.name for entry in new.iterdir()] == [".lore-external-root"]


@pytest.mark.verified_volume
@pytest.mark.smoke
@pytest.mark.skipif(sys.platform == "win32", reason="holds the store with flock")
def test_calls_during_a_move_that_waits_for_a_held_store(
    new_lore_repo, global_dir_name, scratch_dir, stops_background_services
):
    """While a move waits for a store another process holds, the occupied socket answers each
    call: a relayed command in an ordinary instance and one outside any instance run in their
    own process, status reports the move, and stop and start fail. Once the store is free,
    the move finishes and a service runs again."""
    repo, name, store = external_root_repo(new_lore_repo, global_dir_name)
    ordinary: Lore = new_lore_repo()
    repo.service_start()
    target = scratch_dir("external-root") / "root"

    with held_store(store):
        moving = _set_external_directory_process(repo, target)
        _wait_for(
            lambda: EXTERNAL_ROOT_MOVING in repo.service_status(check=False),
            "the move to wait for the store",
        )
        relayed = {**LORE_SERVICE_ENVIRONMENT}
        ordinary.environment_vars.update(relayed)
        ordinary.run(["status"])
        ordinary.run(
            ["shared-store", "list"],
            use_os_dir=True,
            cwd=str(scratch_dir("outside", create=True)),
        )
        for refused in (["service", "stop"], ["service", "start"]):
            with pytest.raises(Exception) as error:
                repo.run(refused)
            assert error.value.returncode == SERVICE_UNAVAILABLE, refused
        assert moving.poll() is None, "the move waits while the store is held"

    output, _ = moving.communicate(timeout=120)
    assert moving.returncode == 0, output
    assert (target / name / "file").read_text() == "kept"
    assert _service_runs(repo)


@pytest.mark.verified_volume
@pytest.mark.smoke
def test_a_refusal_after_the_stop_leaves_a_service_running(
    new_lore_repo, global_dir_name, stops_background_services
):
    """A target inside the path of a registered virtual instance is refused once the service
    is stopped, with `InvalidArguments`, and the service is started again."""
    repo, _, _ = external_root_repo(new_lore_repo, global_dir_name, registered=True)
    caller: Lore = new_lore_repo()
    registered = Path(repo.path)
    # The registered instance's path empties, as an unmounted virtual instance's does, so
    # only the registration tells that the target lies inside it.
    shutil.rmtree(registered)
    caller.service_start()

    with pytest.raises(Exception) as error:
        caller.service_set_external_directory(registered / "root")

    assert error.value.returncode == INVALID_ARGUMENTS
    assert not (Path(global_dir_name) / "data" / "external-root").exists()
    assert _service_runs(caller)


@pytest.mark.verified_volume
@pytest.mark.smoke
@pytest.mark.skipif(sys.platform != "linux", reason="sends SIGINT")
def test_sigint_during_a_move_undoes_it_and_starts_the_service_again(
    new_lore_repo, global_dir_name, scratch_dir, stops_background_services
):
    """SIGINT to the CLI while the move waits for a held store undoes the move, and a service
    runs again."""
    repo, name, store = external_root_repo(new_lore_repo, global_dir_name)
    repo.service_start()
    target = scratch_dir("external-root") / "root"

    with held_store(store):
        moving = _set_external_directory_process(repo, target)
        _wait_for(
            lambda: EXTERNAL_ROOT_MOVING in repo.service_status(check=False),
            "the move to wait for the store",
        )
        moving.send_signal(signal.SIGINT)
        # The service the command starts again waits for the store before it listens, and the
        # command waits for that service to answer, so the test lets the store go before it
        # waits for the command. It lets the store go only once the command has ended the move
        # and given up the socket: earlier, the move could go on.
        _wait_for(lambda: _move_ended(repo), "the command to end the move")
    output, _ = moving.communicate(timeout=120)

    assert moving.returncode != 0, output
    assert not target.exists()
    root = Path(external_root(global_dir_name))
    assert (root / name / "file").read_text() == "kept"
    assert not (Path(global_dir_name) / "data" / "external.move").exists()
    _wait_for(lambda: _service_runs(repo), "the service to run again")
