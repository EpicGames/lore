# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""A Tier 2 lore server authorizing from the `resources` claim of tokens a stub
OIDC provider mints (see mock_oidc_provider.py), and the helpers that make
repositories against it, for the smoke tests that grant or refuse a repository.

The server advertises the stub as its OIDC issuer and names partitions with
`resource_template` or `scope_template`, and `[server.auth] resource_claim`
selects `ResourceGrantsAuthorizer`. The stub serves the device grant for login
and the exchange grant, minting a `resources` claim for the partitions a test
grants in `provider.grants`.
"""

import re
import uuid
from contextlib import contextmanager
from pathlib import Path
from types import SimpleNamespace

from lore_server import (
    _kill_server_by_pid,
    allocate_free_port,
    generate_server_config,
    launch_lore_server,
)
from mock_oidc_provider import TOKEN_EXCHANGE_GRANT, USER, MockOidcProvider

from lore import Lore

RESOURCE_TEMPLATE = "https://lore.test.invalid/partitions/{id}"
SCOPE_TEMPLATE = "partition:{id}"
GRANTED = ["admin", "write", "read"]
#: The auth exchange's own debug lines, which name the repository a token is asked for.
EXCHANGE_DIAGNOSTICS = (
    "OIDC token exchange at ",
    "Auth exchange failed for repository ",
    "Authorization for repository ",
    "Using the supplied access token for ",
    "Selected identity ",
)

OIDC_CONFIG = """

# --- appended by oidc_exchange.py: Tier 2 over an OIDC issuer ---
[server.auth]
jwt_issuer = "{issuer}"
jwt_audience = ["{audience}"]
resource_claim = "resources"

[server.auth.oidc]
client_id = "{client_id}"
scopes = ["openid"]
{carrier}_template = "{template}"
"""


@contextmanager
def exchange_server(request, tmp_path_factory, lore_server_executable_path, carrier):
    """A Tier 2 server advertising a started stub, naming partitions with
    `carrier`, "resource" or "scope", as the environment the tests read: the
    stub, the carrier and its template, and the server's URL."""
    template = RESOURCE_TEMPLATE if carrier == "resource" else SCOPE_TEMPLATE
    provider = MockOidcProvider().start()
    provider.exchange_carrier = carrier
    provider.exchange_template = template

    shared_port = allocate_free_port()
    ports = {
        "quic": shared_port,
        "grpc": shared_port,
        "http": allocate_free_port(),
        "internal": allocate_free_port(),
    }
    server_root, server_env = generate_server_config(request, tmp_path_factory, ports)
    config_path = server_root / "lore-server" / "config" / "gha.toml"
    config_path.write_text(
        config_path.read_text()
        + OIDC_CONFIG.format(
            issuer=provider.issuer,
            audience=provider.audience[0],
            client_id=provider.client_id,
            carrier=carrier,
            template=template,
        )
    )
    server_proc, server_log_path, server_log_fd = launch_lore_server(
        server_root, server_env, lore_server_executable_path
    )
    try:
        yield SimpleNamespace(
            provider=provider,
            carrier=carrier,
            template=template,
            remote_url=f"lore://127.0.0.1:{shared_port}/",
        )
    finally:
        _kill_server_by_pid(
            server_proc.pid, server_log_path, label="auth-oidc-exchange server"
        )
        server_log_fd.close()
        provider.stop()


def repository_maker(exchange_env, new_lore_repo, scratch_dir):
    """A maker of repositories against the Tier 2 server, sharing one token
    store, so a login reaches every repository it makes."""
    auth_store = scratch_dir("auth-store", create=True)

    def _make_repo(repo_id: str) -> Lore:
        return new_lore_repo(
            remote_url=exchange_env.remote_url,
            repo_id=repo_id,
            create_repo=False,
            environment_vars={"LORE_AUTH_PATH": str(auth_store)},
        )

    return _make_repo


def client_with_own_token_store(
    exchange_env, new_lore_repo, scratch_dir, store: str, repo_id: str | None = None
) -> Lore:
    """A client logged in from a token store of its own, which holds no
    partition token another client's calls fetched."""
    client = new_lore_repo(
        remote_url=exchange_env.remote_url,
        repo_id=repo_id,
        create_repo=False,
        environment_vars={"LORE_AUTH_PATH": str(scratch_dir(store, create=True))},
    )
    client.run(urc_args=["auth", "login", exchange_env.remote_url, "--no-browser"])
    return client


def clone_with_own_token_store(
    exchange_env, new_lore_repo, scratch_dir, store: str, parent: Lore
) -> Lore:
    """A fresh clone of `parent` by a client logged in from a token store of its own."""
    clone = client_with_own_token_store(exchange_env, new_lore_repo, scratch_dir, store)
    Path(clone.path).mkdir()
    clone.run(["repository", "clone", parent.remote_path, clone.path])
    return clone


def created_repository(
    exchange_env,
    make_repo,
    grant: list[str] | None = GRANTED,
    token_lifetime: int | None = None,
) -> tuple[Lore, str]:
    """A repository created on the server after a login, which the stub
    grants `grant` on, or nothing when `grant` is None, and its ID. With
    `token_lifetime`, the tokens the stub mints after the login last that many
    seconds."""
    repo_id = uuid.uuid4().hex
    if grant is not None:
        exchange_env.provider.grants[repo_id] = grant
    repo = make_repo(repo_id)
    repo.run(urc_args=["auth", "login", exchange_env.remote_url, "--no-browser"])
    if token_lifetime is not None:
        exchange_env.provider.token_lifetime = token_lifetime
    repo.repository_create(repo_id=repo_id)
    return repo, repo_id


def seed_commit_and_push(repo: Lore, **kwargs) -> None:
    with repo.open_file("seed.txt", "w+") as f:
        f.write("seed\n")
    repo.stage(scan=True, **kwargs)
    repo.commit("seed", **kwargs)
    repo.push(**kwargs)


def commit_a_file(repo: Lore, name: str, content: str, **kwargs) -> str:
    with repo.open_file(name, "w+") as f:
        f.write(content)
    repo.stage(name, **kwargs)
    return repo.commit(f"edit {name}", **kwargs)


def granting_token(provider: MockOidcProvider, repo_ids) -> str:
    """A token granting `GRANTED` on `repo_ids` and nothing else, as an
    exchange mints."""
    return provider.mint_token(
        USER,
        resources=[
            {"resource_id": f"urc-{repo_id}", "permission": GRANTED}
            for repo_id in repo_ids
        ],
    )


def exchanges(provider: MockOidcProvider):
    return [
        r
        for r in provider.requests_to("/token")
        if r.form.get("grant_type") == TOKEN_EXCHANGE_GRANT
    ]


def exchanges_naming(exchange_env, repo_id: str) -> int:
    """The partition exchanges naming `repo_id` the stub received since its requests were last
    reset."""
    named = exchange_env.template.replace("{id}", repo_id)
    return sum(
        request.form.get(exchange_env.carrier) == named
        for request in exchanges(exchange_env.provider)
    )


def assert_names_none_of(output: str, names: tuple[str, ...]):
    """No line of `output` names one of `names`, but the auth exchange's diagnostics."""
    for line in output.splitlines():
        if any(diagnostic in line for diagnostic in EXCHANGE_DIAGNOSTICS):
            continue
        for name in names:
            assert not re.search(rf"(?<![\w-]){re.escape(name)}(?![\w-])", line), line
