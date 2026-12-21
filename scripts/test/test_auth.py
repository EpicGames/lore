# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
import base64
import hashlib
import hmac
import json
import logging
import os
import time
import urllib.error
import urllib.request
import uuid
from contextlib import contextmanager
from pathlib import Path
from typing import NamedTuple

import pytest
from cryptography.hazmat.primitives.asymmetric import ec
from error_types import NotSupportedError
from lore_ffi import NOT_AUTHENTICATED, NOT_SUPPORTED
from lore_server import (
    _kill_server_by_pid,
    allocate_free_port,
    generate_server_config,
    launch_lore_server,
)
from service_util import LORE_SERVICE_ENVIRONMENT

from lore import Lore

logger = logging.getLogger(__name__)


@pytest.mark.smoke
def test_auth_login_not_supported_without_auth_endpoint(new_lore_repo):
    """The local test server is authless (no auth endpoint configured), so an
    interactive `auth login` against it must fail with `NotSupported` rather
    than an opaque internal error."""

    repo: Lore = new_lore_repo()

    with pytest.raises(NotSupportedError):
        repo.run(urc_args=["auth", "login", repo.remote_path, "--no-browser"])


@pytest.mark.smoke
def test_auth_info_not_supported_without_auth_endpoint(new_lore_repo):
    """`auth info` resolves its auth endpoint from the repository's remote. The
    authless test server advertises no auth endpoint, so there is no URL to key
    a token lookup on and the command must fail with `NotSupported`."""

    repo: Lore = new_lore_repo()

    with pytest.raises(NotSupportedError):
        repo.run(urc_args=["auth", "info"])


@pytest.mark.smoke
@pytest.mark.parametrize(
    "command",
    [
        ["auth", "info"],
        ["auth", "login", "--no-browser"],
        ["auth", "login", "--token-type", "lore", "--token", "unused"],
        ["auth", "logout"],
    ],
    ids=["info", "login", "login-with-token", "logout"],
)
def test_auth_resolves_a_relative_repository_against_the_caller(
    new_lore_repo, lore_service_runner, tmp_path, command
):
    """These commands read the remote from the repository at `--repository`.
    The service runs in a directory unrelated to the caller's, so it must
    resolve a relative path where the caller ran and reach the authless test
    server, which answers `NotSupported`."""
    service_directory = tmp_path / "service_elsewhere"
    service_directory.mkdir()
    lore_service_runner.start(str(service_directory))

    repo: Lore = new_lore_repo(environment_vars=LORE_SERVICE_ENVIRONMENT.copy())

    with pytest.raises(NotSupportedError):
        repo.run(
            urc_args=command,
            path=os.path.basename(repo.path),
            cwd=os.path.dirname(repo.path),
        )


@pytest.mark.smoke
def test_auth_user_info_answers_from_the_token_only_service_without_auth_endpoint(
    new_lore_repo, lore_library_path
):
    """`authUserInfo` (remote user-info resolution) succeeds against the
    authless test server. With no auth service and no directory advertised
    there is nothing to exchange a token with and nothing to ask, so the
    token-only service answers: every ID is its own display name. Failing
    here, with `NotSupported` or worse `NotAuthenticated`, would send SDK
    consumers chasing login state that cannot exist on this server.

    No CLI command surfaces this call's result directly (the CLI only uses it
    to decorate output with display names), so the test calls the public C
    API — the surface the SDK's `authUserInfo` binding is built on — and
    asserts on the returned FFI code."""

    repo: Lore = new_lore_repo()

    result = repo.auth_user_info_capi(lore_library_path, "some-other-user")

    assert result == 0, (
        f"the token-only service answers an authless server; got FFI code {result}"
    )


def _write_throwaway_jwks(path: Path) -> None:
    """A JWKS with one freshly generated EC public key. The server insists on
    at least one usable signing key at startup. No token is ever minted
    against it, so the private half is dropped on the floor."""

    def b64url(n: int) -> str:
        return base64.urlsafe_b64encode(n.to_bytes(32, "big")).rstrip(b"=").decode()

    numbers = ec.generate_private_key(ec.SECP256R1()).public_key().public_numbers()
    path.write_text(
        json.dumps(
            {
                "keys": [
                    {
                        "kty": "EC",
                        "crv": "P-256",
                        "kid": "throwaway-test-key",
                        "alg": "ES256",
                        "use": "sig",
                        "x": b64url(numbers.x),
                        "y": b64url(numbers.y),
                    }
                ]
            }
        ),
        encoding="utf-8",
    )


_AUTH_URL = "https://auth.test.invalid/realms/lore"


class _AuthServer(NamedTuple):
    port: int
    http_port: int
    jwks_path: Path


@contextmanager
def _server_with_auth_url(
    request, tmp_path_factory, lore_server_executable_path, jwk_settings: str = ""
):
    """Launches a server instance whose advertised environment carries an auth
    URL and no OIDC issuer, and yields its ports and the path of its JWKS file.
    The session server is authless, so tests of the authenticated case need
    their own. `jwk_settings` adds lines to its `[server.auth.jwk]` table.

    The URL never answers: `.invalid` names no host, so the client fails
    before reaching it, and the server's authorizer fails on a token it has
    verified.

    `auth_url` without `[server.auth]` is a config error (tokens would go
    unverified), so the server also gets a `[server.auth]` block naming the
    same issuer. Both go in `local.toml` following the pattern in
    test_forwarded_requests.py. The server fetches its JWKS
    eagerly at startup and refuses to start without a usable signing key,
    so the block points `[server.auth.jwk]` at a `file://` JWKS holding a
    throwaway public key, which a test may replace at the yielded path."""

    shared_port = allocate_free_port()
    ports = {
        "quic": shared_port,
        "grpc": shared_port,
        "http": allocate_free_port(),
        "internal": allocate_free_port(),
    }
    (server_root, server_env) = generate_server_config(request, tmp_path_factory, ports)
    auth_url = _AUTH_URL
    jwks_path = server_root / "jwks.json"
    _write_throwaway_jwks(jwks_path)
    with open(
        server_root / "lore-server" / "config" / "local.toml",
        "a",
        encoding="utf-8",
    ) as f:
        f.write("[environment.endpoint]\n")
        f.write(f'auth_url = "{auth_url}"\n')
        f.write("[server.auth]\n")
        f.write(f'jwt_issuer = "{auth_url}"\n')
        f.write('jwt_audience = ["lore-service"]\n')
        f.write("[server.auth.jwk]\n")
        f.write(f'endpoint = "{jwks_path.as_uri()}"\n')
        f.write(jwk_settings)
    server_proc, server_log_path, server_log_fd = launch_lore_server(
        server_root, server_env, lore_server_executable_path
    )
    try:
        yield _AuthServer(shared_port, ports["http"], jwks_path)
    finally:
        _kill_server_by_pid(server_proc.pid, server_log_path, label="auth-url server")
        server_log_fd.close()


@pytest.mark.smoke
def test_auth_user_info_not_authenticated_with_auth_endpoint(
    request,
    tmp_path_factory,
    lore_server_executable_path,
    new_lore_repo,
    lore_library_path,
):
    """Counterpart to the authless test above: against a server that DOES
    advertise an auth endpoint, a logged-out `authUserInfo` must fail with
    `NotAuthenticated` — the endpoint exists, the caller just holds no token.
    Guards against the authless `NotSupported` mapping leaking into the
    authenticated case, and against the logged-out state (identity saved in
    the repository config by a previous login, tokens removed by logout)
    collapsing into an internal error.

    The repository is created offline so the first server contact is the
    `authUserInfo` call itself."""

    with _server_with_auth_url(
        request, tmp_path_factory, lore_server_executable_path
    ) as server:
        repo: Lore = new_lore_repo(
            remote_url=f"lore://127.0.0.1:{server.port}/", create_repo=False
        )
        repo.repository_create(offline=True)

        result = repo.auth_user_info_capi(lore_library_path, "some-other-user")

        assert result == NOT_AUTHENTICATED, (
            f"expected NotAuthenticated ({NOT_AUTHENTICATED}), got FFI code {result}"
        )


@pytest.mark.smoke
def test_auth_login_asking_for_oidc_fails_when_the_server_advertises_none(
    request,
    tmp_path_factory,
    lore_server_executable_path,
    new_lore_repo,
):
    """A client asking for the OIDC path (`--auth-mode oidc`) against a server
    that advertises only its gRPC auth service must fail with `NotSupported`,
    not fall back to the gRPC path. A fall back would contact the auth URL,
    which here is unreachable, so the error kind is what tells the two apart."""

    with _server_with_auth_url(
        request, tmp_path_factory, lore_server_executable_path
    ) as server:
        repo: Lore = new_lore_repo(
            remote_url=f"lore://127.0.0.1:{server.port}/", create_repo=False
        )
        repo.repository_create(offline=True)

        with pytest.raises(NotSupportedError):
            repo.run(
                urc_args=[
                    "--auth-mode",
                    "oidc",
                    "auth",
                    "login",
                    repo.remote_path,
                    "--no-browser",
                ]
            )


_HMAC_SECRET = b"withdrawn-key-test-secret"


def _b64url(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode()


def _hmac_jwks(kids: list[str]) -> str:
    """A JWKS of HS256 keys under `kids`, each with `_HMAC_SECRET`."""
    keys = [
        {"kty": "oct", "alg": "HS256", "kid": kid, "k": _b64url(_HMAC_SECRET)}
        for kid in kids
    ]
    return json.dumps({"keys": keys})


def _publish_jwks(path: Path, kids: list[str]) -> None:
    """Replace the JWKS at `path` with `_hmac_jwks(kids)` in one rename, so the
    server never reads a partly written file."""
    staged = path.with_suffix(".tmp")
    staged.write_text(_hmac_jwks(kids), encoding="utf-8")
    os.replace(staged, path)


def _hmac_token(kid: str, issuer: str) -> str:
    """A token for `alice` from `issuer`, valid for an hour, signed under `kid`."""
    now = int(time.time())
    header = _b64url(json.dumps({"alg": "HS256", "typ": "JWT", "kid": kid}).encode())
    claims = _b64url(
        json.dumps(
            {
                "iss": issuer,
                "sub": "alice",
                "aud": "lore-service",
                "iat": now,
                "exp": now + 3600,
            }
        ).encode()
    )
    signature = hmac.new(
        _HMAC_SECRET, f"{header}.{claims}".encode(), hashlib.sha256
    ).digest()
    return f"{header}.{claims}.{_b64url(signature)}"


def _http_status(http_port: int, token: str) -> int:
    """The status of a content read through the HTTP API with `token`. A token
    that fails verification answers 403; any other status is past it."""
    request = urllib.request.Request(
        f"http://127.0.0.1:{http_port}/v1/repository/{uuid.uuid4()}/content/0",
        headers={"Authorization": f"Bearer {token}"},
    )
    try:
        return urllib.request.urlopen(request, timeout=10).status
    except urllib.error.HTTPError as error:
        return error.code


@pytest.mark.smoke
@pytest.mark.slow
def test_a_withdrawn_signing_key_is_refused_once_the_key_set_is_older_than_the_max_age(
    request, tmp_path_factory, lore_server_executable_path
):
    """A key the issuer withdraws from its key set stops verifying tokens once
    the cached key set is older than `[server.auth.jwk] max_age_seconds`, while
    the keys it still lists verify on."""
    max_age_seconds = 10
    with _server_with_auth_url(
        request,
        tmp_path_factory,
        lore_server_executable_path,
        jwk_settings=f"max_age_seconds = {max_age_seconds}\n",
    ) as server:
        withdrawn = _hmac_token("withdrawn", _AUTH_URL)
        _publish_jwks(server.jwks_path, ["withdrawn", "kept"])
        deadline = time.monotonic() + max_age_seconds + 15
        while _http_status(server.http_port, withdrawn) == 403:
            assert time.monotonic() < deadline, "the listed key never verified"
            time.sleep(0.25)

        _publish_jwks(server.jwks_path, ["kept"])
        deadline = time.monotonic() + max_age_seconds + 15
        while _http_status(server.http_port, withdrawn) != 403:
            assert time.monotonic() < deadline, "the withdrawn key still verifies"
            time.sleep(0.25)

        assert _http_status(server.http_port, _hmac_token("kept", _AUTH_URL)) != 403
