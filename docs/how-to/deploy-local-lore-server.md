# Deploy a local Lore Server

`loreserver` is the server component of the Lore version control system. It's the centralized source of truth for your repositories. The endpoint your team pushes to, clones from, and resolves conflicts through.

In this guide, you'll deploy local Lore Servers — with durable storage and a config you can tailor to your needs — using multiple deployment methods, so your team has a reliable place to land their work.

## Prerequisites

- The `lore` CLI on your PATH. See [Install the Lore CLI](install-lore-cli.md).
- Ports `41337` (both TCP and UDP) and `41339` (TCP) free on the host.
- For clients on other machines: the host firewall allows inbound connections on those ports. This guide doesn't change firewall rules.
- OpenSSL, to generate the self-signed certificate. Windows doesn't ship it. Install it and add its `bin` folder to `PATH`, or call `openssl.exe` by its full path.

## Choose a path

The binary and Docker paths are mutually exclusive, and each is complete on its own — follow one top to bottom.

- **[Run from the binary](#run-from-the-binary):** Fewer moving parts and native performance. Pick this to run `loreserver` directly on the host.
- **[Run with Docker](#run-with-docker):** An isolated container. Pick this if you'd rather not put a binary on the host — but note the `linux/amd64` emulation caveat on Apple Silicon in the build step.

## Run from the binary

1. **Get the binary.**

    Download the release build for your platform:

    <!-- tabs:start -->

    <!-- tab -->
    **macOS / Linux**

    ```bash
    curl -fsSL https://raw.githubusercontent.com/EpicGames/lore/main/scripts/install.sh | bash -s -- --server
    ```

    <!-- tab -->
    **Windows**

    ```powershell
    $env:LORE_SERVER=1; irm https://raw.githubusercontent.com/EpicGames/lore/main/scripts/install.ps1 | iex
    ```

    Or install with [Scoop](https://scoop.sh):

    ```powershell
    scoop install loreserver
    ```

    <!-- tabs:end -->

    The install script installs the latest release. To install the release that matches your clients, pass a release tag: add `--version <tag>` after `--server` in the macOS / Linux command, or set `$env:LORE_VERSION='<tag>'` before the Windows command. The server prints its version in the first line of its log, `Server version: ...`.

2. **Run it with default settings.**

    Start the server:

    <!-- tabs:start -->

    <!-- tab -->
    **macOS / Linux**

    ```bash
    ~/.local/bin/loreserver
    ```

    <!-- tab -->
    **Windows**

    ```powershell
    & "$env:USERPROFILE\bin\loreserver.exe"
    ```

    <!-- tabs:end -->

    > [!NOTE]
    > These are the default install locations. If you passed `--install-dir` / `-InstallDir` (or `LORE_INSTALL_DIR`) when running the install script, use that path instead.

    Executed like this and with no config: The server runs in the foreground. It listens on port `41337` for QUIC and gRPC (QUIC on UDP, gRPC on TCP) and on port `41339` for HTTP. It runs using a self-signed certificate regenerated on each restart, and stores the mutable and immutable stores in a temporary directory that the OS will clear on reboot. Great for a proof of concept or a demo, but not somewhere you want to store anything important.

    When done, stop the server (`Ctrl + C`) and proceed to Step 3. `Ctrl + C` shuts the server down gracefully. See [Stop the server](#stop-the-server) for why that matters once your data is persistent.

3. **Make it persistent.**

    At a minimum, a persistent Lore server needs its mutable and immutable stores written to a real location and a QUIC certificate that survives restarts. You can define both configurables in a `local.toml` config file that the server layers over its default configs.

    Create the server directory layout:

    <!-- tabs:start -->

    <!-- tab -->
    **macOS / Linux**

    ```bash
    mkdir -p /opt/loreserver/config /opt/loreserver/certs
    ```

    <!-- tab -->
    **Windows**

    ```powershell
    New-Item -ItemType Directory -Force C:\loreserver\config, C:\loreserver\certs
    ```

    <!-- tabs:end -->

    Generate a self-signed certificate. List in `subjectAltName` every name and address clients use to reach the server. The example below covers `localhost`, `127.0.0.1`, and a host reached on the LAN as `lore-host.example.com` at `192.0.2.10`. Replace those two with your host's name and LAN IP, or leave them out if only this machine connects. Keep the last line: without it, `openssl req -x509` marks the certificate as a CA, and a `lores://` client refuses a CA certificate as the server's own:

    <!-- tabs:start -->

    <!-- tab -->
    **macOS / Linux**

    ```bash
    openssl req -x509 -newkey rsa:2048 -nodes \
      -keyout /opt/loreserver/certs/key.pem \
      -out /opt/loreserver/certs/cert.pem \
      -days 365 -subj "/CN=lore-host.example.com" \
      -addext "subjectAltName=DNS:localhost,IP:127.0.0.1,DNS:lore-host.example.com,IP:192.0.2.10" \
      -addext "basicConstraints=critical,CA:FALSE" -addext "extendedKeyUsage=serverAuth"
    ```

    <!-- tab -->
    **Windows**

    ```powershell
    openssl req -x509 -newkey rsa:2048 -nodes `
      -keyout C:\loreserver\certs\key.pem `
      -out C:\loreserver\certs\cert.pem `
      -days 365 -subj "/CN=lore-host.example.com" `
      -addext "subjectAltName=DNS:localhost,IP:127.0.0.1,DNS:lore-host.example.com,IP:192.0.2.10" `
      -addext "basicConstraints=critical,CA:FALSE" -addext "extendedKeyUsage=serverAuth"
    ```

    <!-- tabs:end -->

    Create the config file:

    <!-- tabs:start -->

    <!-- tab -->
    **macOS / Linux**

    Create `/opt/loreserver/config/local.toml`:

    ```toml
    [server.quic.certificate]
    cert_file = "/opt/loreserver/certs/cert.pem"
    pkey_file = "/opt/loreserver/certs/key.pem"

    [immutable_store.local]
    path = "/opt/loreserver/store"
    flush_delay_seconds = 10

    [mutable_store.local]
    path = "/opt/loreserver/store"
    flush_delay_seconds = 10
    ```

    <!-- tab -->
    **Windows**

    Create `C:\loreserver\config\local.toml`:

    ```toml
    [server.quic.certificate]
    cert_file = "C:\\loreserver\\certs\\cert.pem"
    pkey_file = "C:\\loreserver\\certs\\key.pem"

    [immutable_store.local]
    path = "C:\\loreserver\\store"
    flush_delay_seconds = 10

    [mutable_store.local]
    path = "C:\\loreserver\\store"
    flush_delay_seconds = 10
    ```

    <!-- tabs:end -->

    This is the minimal recommended config for a persistent Lore server: it targets a persistent path for both stores and replaces the ephemeral QUIC certificate with your own.

    Make the store directory writable only by the user the server runs as. Keeping it that way is your responsibility as the operator: the server doesn't check who can write to it. Don't use a directory someone else created or could have written to. Such a directory can hold symbolic links placed there to redirect the server's writes. Use one you created, or one you checked holds nothing but the server's own store.

    This config leaves the gRPC endpoint without a certificate, so gRPC is served without TLS. Clients then connect over `lore://`, as in the [Quickstart](../tutorials/quickstart.md). To have clients connect over `lores://`, continue with Step 4.

    With the config now defined, start the server and pass in the location of the config directory:

    <!-- tabs:start -->

    <!-- tab -->
    **macOS / Linux**

    ```bash
    ~/.local/bin/loreserver --config /opt/loreserver/config
    ```

    <!-- tab -->
    **Windows**

    ```powershell
    & "$env:USERPROFILE\bin\loreserver.exe" --config C:\loreserver\config
    ```

    <!-- tabs:end -->

    > [!NOTE]
    > For the full set of loreserver configurables and the `local.toml` field reference, see the [Lore Server config reference](../reference/lore-server-config.md).

    > [!WARNING]
    > A hard stop (a crash, a power cut, or a killed process) can lose the stores' last writes, including a repository the client was already told was created. See [Stop the server](#stop-the-server).

4. **Serve TLS to clients (optional).**

    A `lores://` client checks the server's certificate and connects to gRPC over TLS. A `lore://` client does neither (see [Connect clients](#connect-clients)). For `lores://`, you need two things.

    First, a certificate on the gRPC endpoint as well. Add a `[server.grpc.certificate]` block to `local.toml`, with the same files as the QUIC block:

    <!-- tabs:start -->

    <!-- tab -->
    **macOS / Linux**

    ```toml
    [server.grpc.certificate]
    cert_file = "/opt/loreserver/certs/cert.pem"
    pkey_file = "/opt/loreserver/certs/key.pem"
    ```

    <!-- tab -->
    **Windows**

    ```toml
    [server.grpc.certificate]
    cert_file = "C:\\loreserver\\certs\\cert.pem"
    pkey_file = "C:\\loreserver\\certs\\key.pem"
    ```

    <!-- tabs:end -->

    Second, clients that trust the certificate. A client trusts the certificates in its OS trust store and a bundled set of public CA roots. A self-signed certificate is in neither. Either use a certificate from a CA your client machines already trust, or add your certificate to the OS trust store of each client machine. To trust it without changing the OS trust store, copy `cert.pem` to the client machine and point `SSL_CERT_FILE` at it before you run `lore`. The client then reads that file instead of the OS trust store, so add to it any other CA certificate the client needs.

    Restart the server after you change `local.toml`.

    > [!IMPORTANT]
    > With a certificate on the gRPC endpoint, `lore://` clients can no longer connect, because they speak gRPC without TLS. Move every client to `lores://` at the same time.

## Run with Docker

1. **Build the image.**

    This needs Docker (and WSL2 on Windows) and the Lore repository cloned locally. Building the image compiles the server with the `release` profile, that of a published release, so it takes longer than a development build and can need up to about 16 GB of free RAM. From the repository root:

    ```bash
    docker build --platform linux/amd64 -f lore-server/Dockerfile -t lore-server .
    ```

    > [!NOTE]
    > On Apple Silicon or Windows (both arm64 and amd64), build and run with `--platform linux/amd64` as shown. The `linux/arm64` server image targets AWS Graviton3 (SVE), an instruction set those CPUs lack.

2. **Run it with default settings.**

    Map both the TCP and UDP sides of port `41337` and the HTTP port `41339`:

    <!-- tabs:start -->

    <!-- tab -->
    **macOS / Linux**

    ```bash
    docker run -d --name lore-server \
      -p 41337:41337/tcp \
      -p 41337:41337/udp \
      -p 41339:41339 \
      lore-server
    ```

    <!-- tab -->
    **Windows**

    ```powershell
    docker run -d --name lore-server `
      -p 41337:41337/tcp `
      -p 41337:41337/udp `
      -p 41339:41339 `
      lore-server
    ```

    <!-- tabs:end -->

    The image stores data under `/data` inside the container and generates an ephemeral certificate, so it starts with no config of its own and runs with auth disabled. Like the binary's defaults, this is meant to be a throwaway instance: the certificate is ephemeral, and the container data is lost when the container is removed.

3. **Make it persistent.**

    At a minimum, a persistent Lore server needs its mutable and immutable stores written to a real location and a QUIC certificate that survives restarts. The built container image is already configured to store loreserver data under `/data` and load additional loreserver config files from `/etc/lore/config`. To make it persistent: create a Docker volume for `/data` so store data survives container removal, generate a QUIC certificate on the host, and create a `local.toml` that points loreserver at it — then bind-mount both into the container.

    Generate a self-signed certificate valid for `localhost`:

    <!-- tabs:start -->

    <!-- tab -->
    **macOS / Linux**

    ```bash
    openssl req -x509 -newkey rsa:2048 -nodes -keyout key.pem -out cert.pem -days 365 \
      -subj "/CN=localhost" -addext "subjectAltName=IP:127.0.0.1,DNS:localhost"
    ```

    <!-- tab -->
    **Windows**

    ```powershell
    openssl req -x509 -newkey rsa:2048 -nodes -keyout key.pem -out cert.pem -days 365 `
      -subj "/CN=localhost" -addext "subjectAltName=IP:127.0.0.1,DNS:localhost"
    ```

    <!-- tabs:end -->

    Create a `local.toml` that points the QUIC endpoint at it — the image already stores data under `/data`, so the certificate is the only loreserver config override you need:

    ```toml
    [server.quic.certificate]
    cert_file = "/etc/lore/cert.pem"
    pkey_file = "/etc/lore/key.pem"
    ```

    Stop the throwaway container, then run again with the certificate, the overlay, and a host directory mounted for the data:

    <!-- tabs:start -->

    <!-- tab -->
    **macOS / Linux**

    ```bash
    docker stop lore-server && docker rm lore-server
    docker run -d --name lore-server \
      -p 41337:41337/tcp \
      -p 41337:41337/udp \
      -p 41339:41339 \
      -v "$PWD/cert.pem:/etc/lore/cert.pem:ro" \
      -v "$PWD/key.pem:/etc/lore/key.pem:ro" \
      -v "$PWD/local.toml:/etc/lore/config/local.toml:ro" \
      -v ~/lore-data:/data \
      lore-server
    ```

    <!-- tab -->
    **Windows**

    ```powershell
    docker stop lore-server; docker rm lore-server
    docker run -d --name lore-server `
      -p 41337:41337/tcp `
      -p 41337:41337/udp `
      -p 41339:41339 `
      -v "${PWD}/cert.pem:/etc/lore/cert.pem:ro" `
      -v "${PWD}/key.pem:/etc/lore/key.pem:ro" `
      -v "${PWD}/local.toml:/etc/lore/config/local.toml:ro" `
      -v "$env:USERPROFILE\lore-data:/data" `
      lore-server
    ```

    <!-- tabs:end -->

    Your data now persists in the mounted host directory and the certificate is stable across restarts. For everything else you can put in `local.toml`, see the [Lore Server config reference](../reference/lore-server-config.md).

## Check the server is healthy

The same probe works for both paths. In a second terminal:

```bash
curl -i http://127.0.0.1:41339/health_check
```

A healthy server returns `HTTP/1.1 200 OK` with an empty body.

Run the same probe from a client machine, with the host's LAN IP in place of `127.0.0.1`. If it fails there but works on the host, check the host firewall (see [Prerequisites](#prerequisites)).

## Connect clients

Clients name the server in a remote URL. The scheme decides how the client connects:

| Scheme | Server certificate | gRPC | Server setup |
| --- | --- | --- | --- |
| `lore://` | Not checked | Without TLS | Steps 2 and 3 as written |
| `lores://` | Checked against the client's trust store | Over TLS | Step 4 (binary path only) |

For example, from another machine on the LAN:

```bash
lore repository create lore://192.0.2.10:41337/my-project
```

> [!WARNING]
> A `lore://` client doesn't check which server it reaches, and its gRPC traffic isn't encrypted. With authentication on, its token crosses the network in clear text. Use `lore://` only on a network you trust.

A `lores://` client that can't set up TLS with the server stops with `[Error] Disconnected from server` and a trace line that ends in `failed: transport error`. The message doesn't name the cause. Check that the server has a gRPC certificate and that the client trusts it (Step 4).

## Stop the server

Stop the server with `Ctrl + C` in its terminal. That starts a graceful shutdown, which waits for the stores' pending writes. On macOS and Linux, `SIGTERM` is graceful too, so `kill <pid>` without `-9` works. On Windows, `Ctrl + C` is the only graceful stop. Ending the process from Task Manager, with `Stop-Process` or with `taskkill /F` is a hard stop.

A hard stop loses the store writes that haven't reached disk yet: at least those of the last `flush_delay_seconds`, and more while flushes wait their turn (see `max_parallel_background_flushes` in [Local store mode](../reference/lore-server-config.md#local-store-mode)). A repository created a few seconds before a hard stop is gone after the restart, although the client printed `Created repository`.

## Turn on authentication

So far the server runs with authentication disabled: every caller holds `read`, `write`, `obliterate` and `presign` in every repository (see [Authentication](../reference/lore-server-config.md#authentication)). To make users log in, and to grant each user only some actions, add `[server.auth]` to `local.toml`. This section covers a server that authorizes from token claims, without an auth service (`[environment.endpoint] auth_url`).

### What the identity provider must provide

- An issuer URL. The server takes it from `jwt_issuer`, and tokens carry it in `iss`.
- An OIDC discovery document at `<issuer>/.well-known/openid-configuration`, with at least `issuer` (the same issuer URL) and `jwks_uri`. The server fetches it at startup and doesn't start without it, also when `[server.auth.jwk] endpoint` is set.
- The keys the tokens are signed with, as a JWKS at `jwks_uri`.
- A public client registered for the Lore CLI. Its ID goes in `[server.auth.oidc] client_id`.
- Tokens with these claims:

| Claim | What the server does with it |
| --- | --- |
| `iss` | Refuses the token unless it matches an entry of `jwt_issuer`. |
| `aud` | Refuses the token unless it matches an entry of `jwt_audience`. |
| `exp` | Refuses the token after this time. |
| `identity`, or `sub` when there is no `identity` | Records it as the user, for example as the creator and committer of a commit. |
| The grants claim | Reads the user's actions from the claim that `permission_claim` (Tier 1) or `resource_claim` (Tier 2) names. See below. |

### Configure the server

**Tier 1: one set of actions for every repository.** Add to `local.toml`:

```toml
[server.auth]
jwt_issuer = "https://idp.example.com"
jwt_audience = ["lore"]
permission_claim = "roles"

[server.auth.oidc]
client_id = "lore-cli"
```

Every token holder gets `read`, and `write` by default (`implicit_actions`). The `roles` claim adds more, for example `"roles": ["obliterate"]`.

**Tier 2: actions per repository.** Add to `local.toml`:

```toml
[server.auth]
jwt_issuer = "https://idp.example.com"
jwt_audience = ["lore"]
resource_claim = "resources"

[server.auth.oidc]
client_id = "lore-cli"
resource_template = "https://lore.example.com/partitions/{id}"
```

Tier 2 needs `resource_template` or `scope_template`. Without one, the server doesn't start and says so. Each entry of the `resources` claim names a repository and the actions on it:

```json
"resources": [
  { "resource_id": "urc-01a25b64718073b2aebadff7cd9542b5", "permission": ["read", "obliterate"] }
]
```

`urc-` followed by a repository ID names that repository, and `urc-*` names every repository. `lore repository create` prints the ID of the repository it creates.

Restart the server after you change `local.toml`.

### Grant actions

Each operation needs an action. The [actions by operation](../reference/lore-server-config.md#actions-by-operation) table lists them. Grant `obliterate` on its own: neither `write` nor `owner` includes it.

### Log in

Users log in with [`lore auth login`](../reference/lore-cli-commands.md#lore-auth-login), which uses the identity provider the server advertises. A command run without a token stops with `[Error] Not authenticated`.

To check your grants without an interactive login, pass a token your provider issued in `LORE_ACCESS_TOKEN` (see the global `--access-token` option in the [Lore CLI commands reference](../reference/lore-cli-commands.md)).

### List repositories

With authentication on, `lore repository list` prints nothing by default, also for the user who created a repository, because `baseline_access` defaults to `denied`. To let users list every repository ID the server holds, set `baseline_access = "reachable"` under `[server.auth]`. It lists IDs only and grants no access to their contents.

## Not covered here

This guide stops at one server on one host. It doesn't cover:

- Setting up an identity provider.
- Serving TLS to clients (`lores://`) on the Docker path. Step 4 covers the binary path only.
- Running the server as a Windows service or a systemd unit. A service manager's stop must reach the server as one of the graceful signals in [Stop the server](#stop-the-server), or it is a hard stop.
- Upgrading the server.
- Backing up and restoring the stores.
- Rotating the server log.

## See also

- [Install the Lore CLI](install-lore-cli.md) — get `lore` on your PATH.
- [Quickstart](../tutorials/quickstart.md) — the full core loop using `lore` cli with a local server.
- [Lore Server config reference](../reference/lore-server-config.md) — every config field plus the multi-host, replication, auth, and plugin-backend surfaces this guide omits: the path to production.
