# Lore Server configuration reference

## Synopsis

```bash
loreserver [--config <DIR>] [--env <ENV>]
```

The Lore Server binary (`loreserver`) reads its settings from three layered sources: the built-in defaults baked into the binary at compile time, optional TOML files layered over them, and `LORE__`-prefixed environment variables. All configuration is optional — run `loreserver` with no arguments and it starts a throwaway single-node server from the built-in defaults. This page catalogs every CLI flag, config-file layer, and settings field, including the AWS, DynamoDB, Consul, and hook plugin backends, and the default each falls back to.

This page documents the configuration surface only. To stand up a server step by step, see [Deploy a local Lore Server](../how-to/deploy-local-lore-server.md). For the guided first-run flow, see the [Quickstart](../tutorials/quickstart.md).

## CLI flags

| Flag | Argument | Environment fallback | Default | Description |
| --- | --- | --- | --- | --- |
| `--config` | `<DIR>` | `LORE_CONFIG_PATH` | `lore-server/config` (relative to the working directory) | Directory of TOML config files layered over the built-in defaults. |
| `--env` | `<ENV>` | `LORE_ENV` | `local` | Environment name selecting the `<environment>.toml` override to load. |
| `--help`, `-h` | none | none | none | Print help and exit. |
| `--version`, `-V` | none | none | none | Print the version and exit. |

### `--config`

Sets the directory the server loads optional override files from (see [Config-file layering](#config-file-layering)). When neither `--config` nor `LORE_CONFIG_PATH` is set, the directory defaults to the relative path `lore-server/config` — so launched from the repository root the server picks up `lore-server/config/local.toml`, while launched from a directory without a `lore-server/config` folder it runs on the built-in defaults alone. Each file in the directory is optional. The flag falls back to its environment variable, so `LORE_CONFIG_PATH=/etc/lore/config` is equivalent to `--config /etc/lore/config`.

### `--env`

Selects which `<environment>.toml` file the server layers over the defaults. Defaults to `local` when neither `--env` nor `LORE_ENV` is set, so a config directory with a `local.toml` overlay is picked up without any extra flag.

## Config-file layering

The server layers the following files from the config directory over the built-in defaults. The config directory is whatever `--config` / `LORE_CONFIG_PATH` names, or the relative `lore-server/config` path when neither is set. Each file is optional; a missing file — or a missing config directory — is silently skipped. Sources merge field by field rather than replacing one another wholesale: each later source overrides only the individual fields it sets and leaves every other field intact. When two files set **different** fields, both apply; when they set the **same** field, the later source wins.

| Order | Source | When it loads |
| --- | --- | --- |
| 1 | Built-in `default.toml` | Always. Baked into the binary at compile time. |
| 2 | `<environment>.toml` | When present in the config directory. The environment comes from `--env` / `LORE_ENV` (default `local`). |
| 3 | `local.toml` | When present in the config directory. If it exists, `local.toml` is applied as the last file layer, and will override every file above it. |
| 4 | `LORE__`-prefixed environment variables | Always. Overrides every file layer (see [Environment-variable overrides](#environment-variable-overrides)). |

For example, with `--env dev`, the server reads `default.toml` (baked in), then `dev.toml`, then `local.toml`, then applies environment variables.
For the complete loading sequence — including advanced region-scoped overlays and other power-user layers — see the inline documentation in the `loreserver` configuration source.

> [!NOTE]
> Field-level merging applies to TOML tables. **Array-valued fields** — for example `topology.fixed.peers` — are replaced wholesale by the last source that sets them; values are not concatenated across layers. The same holds for `LORE__` environment-variable overrides.

<!-- -->

> [!IMPORTANT]
> When `--config` and `LORE_CONFIG_PATH` are both unset, the config directory defaults to the relative path `lore-server/config`, resolved against the current working directory. The server still layers any optional files it finds there — so running from the repository root loads `lore-server/config/local.toml`, while running from a directory that has no `lore-server/config` folder applies only the built-in defaults (see [Zero-config defaults](#zero-config-defaults)). To load a specific overlay regardless of working directory, point `--config` at the directory that holds it.

## Environment-variable overrides

Any scalar field can be overridden with an environment variable prefixed `LORE__`. Nested keys use a double-underscore (`__`) separator that maps to the TOML table path; single underscores inside a field name are preserved (so `presigned_url_hmac_key` stays intact). The entire variable name is matched case-insensitively — both the `LORE__` prefix and the segments after it may be in any case.

| Field | Environment variable |
| --- | --- |
| `topology.provider` | `LORE__TOPOLOGY__PROVIDER` |
| `server.http.presigned_url_hmac_key` | `LORE__SERVER__HTTP__PRESIGNED_URL_HMAC_KEY` |
| `immutable_store.local.path` | `LORE__IMMUTABLE_STORE__LOCAL__PATH` |

Environment-variable overrides apply last, after every file layer, so they win over anything in the config directory.

> [!NOTE]
> Only scalar fields can be set this way. Array-valued fields — such as the `peers` list under `[topology.fixed]` — cannot be overridden through a single environment variable; configure those in a file layer instead. Nor can an environment variable set a hook's fields: the variable's value reaches the hook as text, so a hook's `enabled` flag stays `false` and a number field, such as `max_concurrent`, stops server startup (see [Hook system config](#hook-system-config)).

## Runtime environment variables

`LORE_CORE_TIMER` is not a settings field, so it has no `LORE__` form and no config-file key. The server reads it once, when it builds its async runtime at startup.

| Variable | Values | Default | Effect |
| --- | --- | --- | --- |
| `LORE_CORE_TIMER` | `per-worker`, `shared` | `per-worker` | The timer the server's core runtime keeps its sleeps and timeouts in. `per-worker` gives each worker thread its own timer, which suits a server whose requests set many timers at once. `per-worker` is Tokio's unstable alternative timer; `shared` selects Tokio's default timer, one for the whole runtime, without a rebuild. |

Unset or blank, `LORE_CORE_TIMER` is `per-worker`. Surrounding whitespace is ignored. Any other value keeps `per-worker`, and the server logs a warning once its logging is set up. Only the server reads it: the CLI and programs that embed Lore always use the shared timer.

The gRPC connections a `remote` store opens also follow `LORE_TCP_ZERO_LINGER` (see [Environment variables](lore-cli-config.md#environment-variables)).

## Zero-config defaults

With no config files loaded, the server runs as a self-contained, single-node instance, substituting ephemeral local artifacts for what a production deployment would configure. It logs each substitution so the choice is visible.

- **TLS certificate.** When a QUIC endpoint that does not require mutual TLS has no certificate, the server writes a self-signed certificate for `localhost`, `127.0.0.1`, and `::1` to `<temp>/lore-server/<endpoint>-<pid>-cert.pem` (and `-key.pem`), where `<pid>` is the server's process id. It's untrusted, regenerated on every restart, and for local development only.
- **Local store path.** When a local store has no `path`, it uses `<temp>/lore-server`. Because that path is fixed, a later run reopens the same directory and reuses whatever the previous run left.
- **Presigned URL feature.** When `presigned_url_hmac_key` is absent, the feature starts disabled.

> [!NOTE]
> `<temp>` is the OS temporary directory (`$TMPDIR` or `/tmp` on Linux; a per-user `/var/folders/…` path on macOS). The server always uses the same fixed subdirectory, `<temp>/lore-server`, so the store path above is stable across runs. Certificate file names carry the process id so that servers sharing a machine cannot overwrite each other's certificate; they are not stable across runs, and old pairs are left behind rather than cleaned up.

<!-- -->

> [!WARNING]
> The zero-config store lives under `<temp>/lore-server`, which the OS can clear on reboot — taking every fragment and branch pointer with it. Set an explicit `path` on the local stores for any data that must survive a reboot.

<!-- -->

> [!WARNING]
> Make each local store directory writable only by the user the server runs as. Keeping it that way is the operator's responsibility: the server doesn't check who can write to it. Don't use a directory someone else created or could have written to. Such a directory can hold symbolic links placed there to redirect the server's writes. Use one you created, or one you checked holds nothing but the server's own store.

## Server and endpoint settings

The `[server]` table and its sub-tables configure the network endpoints, graceful-shutdown behavior, and the disk space check on the local stores.

| Field | Default | Description |
| --- | --- | --- |
| `server.connection_close_timeout_seconds` | `5` | Seconds to wait for open connections to close after a shutdown signal. |
| `server.runtime_shutdown_timeout_seconds` | `25` | Seconds to wait for the async runtime to shut down after connections close. Accepts the alias `shutdown_delay_seconds`. |
| `server.storage_usage_report_interval_seconds` | `3600` | Seconds between the reports an open usage window makes to the [`StorageUsage` hooks](#storageusage-hook-point), at least `1`. The server refuses to start with `0`. A shorter interval lowers the delay of the reports and the usage an abrupt stop loses, and raises the rate of reports in proportion. |
| `server.trust_unsigned_identity` | `false` | Without `[server.auth]`, take the caller's identity from an unsigned bearer token on gRPC, HTTP and QUIC. See [Unsigned identity](#unsigned-identity). The server refuses to start if it is set beside `[server.auth]`. |
| `server.upstream_connections` | `4` | Storage connections the server opens to the [upstream](../glossary.md#upstream) of a `remote` immutable or mutable store for each identity it authenticates there as (see [Remote store mode](#remote-store-mode)), from `1` to `10`; `0` reads as `1`. The connections belong to the upstream and the identity, not to a repository: every repository the server reaches there as that identity shares them, as do its QUIC, gRPC and socket handlers. |

### Advertised endpoints

`[environment.endpoint]` defines the external service endpoints advertised for the client.

| Field | Default | Description |
| --- | --- | --- |
| `auth_url` | none | The authentication service clients log in at and exchange tokens with. Setting it requires `[server.auth]`. If `auth_url` and `[server.auth]` are not set, starts the server unauthenticated. |
| `user_url` | none | A user directory served over `lore.user.v1.UserService`, which clients use to resolve user IDs to display names, and back. If not set, clients speak the `UrcAuthApi` `GetUserInfo` and `GetUserId` RPCs to `auth_url` instead. If neither is set, clients fall back to an offline resolver that returns user IDs as names. When set, the server also calls `lore.user.v1.RepositoryRegistryService` there: its repository catalog lists repositories with `RepositoryList` by default (see `repository_catalog`), and it registers the repositories it creates and deletes with `RepositoryRegister` and `RepositoryUnregister` instead of the `RebacApi` `CreateResource` and `DeleteResource` calls to `auth_url`. A refused `RepositoryRegister` fails the create, and a refused `RepositoryUnregister` the delete. |
| `storage_url` | none | The endpoint advertised for the storage service. If not set, clients use the server they connected to. |
| `repository_url` | none | The endpoint advertised for the repository service. If not set, clients use the server they connected to. |
| `revision_url` | none | The endpoint advertised for the revision service. If not set, clients use the server they connected to. |
| `lock_url` | none | The endpoint advertised for the lock service. If not set, clients use the server they connected to. |
| `notification_url` | none | The endpoint advertised for the notification service. If not set, clients use the server they connected to. |

```toml
[environment.endpoint]
auth_url = "ucs-auth://auth.example.com"
user_url = "ucs-auth://directory.example.com"
```

A client connected over `lores://` refuses to connect if the server advertises a `storage_url`, `repository_url`, `revision_url`, `lock_url`, or `notification_url` whose scheme doesn't authenticate the server, such as `lore://`. Give these endpoints a scheme that does, such as `lores://`.

### Advertised client settings

`[environment.config]` defines settings the environment service hands to clients with the endpoints. Every field is optional. Where a store limits a batch, the server narrows the advertised value to that limit.

| Field | Default | Description |
| --- | --- | --- |
| `max_query_batch` | none | The most addresses a client puts in one storage query. When the immutable store has a limit, `0` or unset advertises that limit, and any other value advertises the smaller of the two. Otherwise the value is advertised as set, and a client told `0` uses its own default. |
| `max_lock_batch` | none | The most resources a client puts in one lock, unlock or lock status request. A client splits a larger request into batches of this size. `0` or unset advertises the lock store's limit, and any other value advertises the smaller of the two. The limit is 100 for both the `local` and the `aws` lock stores. The lock service refuses a request with more resources than the limit. |
| `compression_mode` | none | The codec the server asks clients to compress new payloads with: `NoCompression`, `Lz4` or `Zstd`. `Oodle` is advertised as `Zstd`. A client that already has a mode selected keeps it. Unset leaves the choice to the client. |
| `causal_locks` | `false` | Whether clients take locks through `lore.lock.v1.CausalLockService` rather than `urc.lock.LockService`. A client reads it once when it connects, so set it the same on every server of a deployment, and only once every server serves the causal lock service. A server set to `true` doesn't start where its `[lock_store]` builds no causal lock store, such as mode `none` or a plugin without one, or where `[server.grpc_public_services.causal_lock_service]` sets `enabled = false`. |

```toml
[environment.config]
max_lock_batch = 50
```

### Local store disk space

`[server.local_store_monitor]` configures the periodic check of the disk space left to the local stores (see [Store settings](#store-settings)). Only stores the server writes at are watched, so a `[local]` block left in a remote deployment's configuration is ignored, as is a composite immutable tier that names a path other than the first local tier's — every local tier is handed the store the first one creates.

| Field | Default | Description |
| --- | --- | --- |
| `check_interval_seconds` | `10` | Seconds between checks. `0` turns the check off. |
| `low_space_threshold_bytes` | `10737418240` | Warn while free space on a volume holding a local store is below this (10 GiB). |

The check reads free space only at the store paths themselves, so a volume elsewhere on the host that stops responding doesn't hold it up, and a store under a directory quota gets its own reading. Stores on one volume that see the same total size are named together in a single warning, with the least free space any of them read; a ZFS dataset's total moves with writes elsewhere in its pool, so its stores can now and then be warned about apart. On Linux the warning names the volume by the store path that read the least, or its nearest existing parent directory, since finding the mount point would read other directories; on macOS it names the mount point and on Windows the volume root. A composite store's `local_cache_min_free_bytes` acts on the reading of its local tier's path (see [Store settings](#store-settings)). The first check runs at startup, so a server starting on a full volume says so immediately. A store that doesn't exist yet is read at its nearest existing parent directory. A store path whose volume can't be read is warned about once and goes unmonitored until it can be read again.

At startup the server also reports where each local store lands, warning when the configuration names no path, when the path is inside a system temporary directory (see [Zero-config defaults](#zero-config-defaults)), and when a composite tier names a path nothing is written at.

### QUIC endpoints

`[server.quic]` is the public-facing QUIC endpoint that clients push to and clone from. `[server.quic_internal]` is the internal replication endpoint, opt-in per environment and requiring mutual TLS. Both use the same field set.

| Field | Default (`server.quic`) | Description |
| --- | --- | --- |
| `enabled` | `true` (`quic`), `false` (`quic_internal`) | Whether to start this QUIC endpoint. |
| `host` | `0.0.0.0` | Bind address. |
| `port` | `41337` (`quic`), `41340` (`quic_internal`) | Listen port. |
| `verify_client_certs` | `false` (`quic`), `true` (`quic_internal`) | Require client certificates (mutual TLS); `false` accepts unverified clients. The compile-time fallback is `true`, but the shipped `default.toml` sets the public endpoint to `false` so token (JWT) auth carries verification. `quic_internal` omits the key and so keeps the `true` default. |
| `idle_timeout` | `30000` | Connection idle timeout in milliseconds. |
| `keep_alive` | `500` | Keep-alive interval in milliseconds. |
| `max_bidi_streams` | `8` | Maximum concurrent bidirectional streams per connection. Each stream gets an equal share of the connection's receive window. At least `1`. |
| `num_listeners` | `1` | Accept tasks per socket. One keeps up, as an accept task only hands each connection to a task of its own. |
| `num_sockets` | `16`, or one per processor on a machine with fewer (`quic`); `4` (`quic_internal`) | UDP sockets bound to `port` with `SO_REUSEPORT`, each with its own QUIC endpoint and receive buffer of about 2.9 MiB. Linux hands each datagram to one socket by a hash of its source and destination, which spreads the clients across the sockets; other platforms bind one. Each socket asks the kernel for a 512 KiB receive buffer, which Linux caps at `net.core.rmem_max`. The sockets share the limits on connections not yet accepted, 65,536 attempts and 100 MiB of buffered datagrams. A client whose address changes mid-connection can reach another socket, whose endpoint resets the connection; the client reconnects. |
| `transport_bits_per_second` | `1610612736` (`quic`), `16106127360` (`quic_internal`) | Transport bandwidth estimate in bits per second. With `transport_rtt` it sizes each connection's receive window, which is split equally across `max_bidi_streams`. Startup fails if the window exceeds 2^62 - 1 bytes or a stream's share would be 0 bytes. |
| `transport_rtt` | `100` (`quic`), `220` (`quic_internal`) | Expected round-trip time in milliseconds. Together with `transport_bits_per_second` it sizes the receive and send windows of every connection the endpoint accepts: how much a client may have in flight, and how much of a response the server holds until it is acknowledged. One value serves every client, so set it for the most distant one; a window sized too short limits a distant client's throughput, and a nearer client never fills a larger one. Each connection may buffer up to one window in each direction, so a larger value raises the server's worst-case memory per connection. The internal endpoint's default covers peers in other regions. |
| `initial_cwnd_bytes` | none (`quic`), `1048576` (`quic_internal`) | Congestion window, in bytes, that each accepted connection starts with: how much the server sends before the peer's first acknowledgements arrive. The congestion controller may cap it at the send window derived from `transport_bits_per_second` and `transport_rtt`. When unset, `quic` uses the congestion controller's own default and `quic_internal` always uses `1048576`. At least `2400`. |
| `congestion_algorithm` | `bbr` (`quic`), `cubic` (`quic_internal`) | Congestion controller of each connection the endpoint accepts: `bbr` or `cubic`. It paces only what the server sends, such as the data of a get. What a client sends, such as the data of a put, follows the client's controller: a CLI or storage API client's is the one `LORE_QUIC_CONGESTION_ALGORITHM` names, another server's `remote` store's is its `congestion_algorithm` (see [Remote store mode](#remote-store-mode)), and on `quic_internal`, a peer's replicated store's is the `congestion_algorithm` of its `[immutable_store.replicated]` table, Cubic unless configured (see [Replicated store mode](#replicated-store-mode)). [Environment variables](lore-cli-config.md#environment-variables) in the Lore CLI configuration reference says when to choose which. Any other value fails startup. |
| `handler_timeout_seconds` | `50` | Per-request handler timeout. Guards against handlers that hang indefinitely. |
| `connection_message_limit` | none | Maximum in-flight messages per connection. When unset, the server falls back to `500` for the public endpoint and `50000` for the internal endpoint. |
| `unauthorized_stream_held_bytes_limit` | `10485760` | Bytes a stream may hold that are not yet framed into messages, while its connection is not authorized. A stream over it makes the server close the whole connection, with application close code `1`. A connection is authorized once a verified token has been granted access to a repository on it, and from the start when the server has no `[server.auth]` or the endpoint verified the client's certificate. Below one whole message, a header and the largest payload, the server refuses to start. |
| `authorized_stream_held_bytes_limit` | `52428800` | As `unauthorized_stream_held_bytes_limit`, once the connection is authorized. Below `unauthorized_stream_held_bytes_limit`, the server refuses to start. |
| `unauthorized_stream_held_chunks_limit` | `1024` | Chunks a stream may hold that are not yet framed into messages, while its connection is not authorized. A chunk is a piece of a stream's data as the server reads it, about one per QUIC STREAM frame received. A held chunk keeps alive the whole buffer it was received in, so this limit bounds the memory of a stream sent in small chunks, which the bytes limit does not. A stream over it makes the server close the connection as over `unauthorized_stream_held_bytes_limit`. The server reads up to 32 chunks of a stream at a time and checks the limit as it frames each, so a stream can hold up to 31 chunks more than the limit, read and not yet framed. Below one whole message in chunks of 1024 bytes, the server refuses to start. |
| `authorized_stream_held_chunks_limit` | `16384` | As `unauthorized_stream_held_chunks_limit`, once the connection is authorized. Below `unauthorized_stream_held_chunks_limit`, the server refuses to start. |

The four stream held limits apply to `[server.quic]` only and have no effect under `[server.quic_internal]`, whose streams hold what they are sent without a cap. A server whose internal endpoint does not verify client certificates therefore has no such cap there.

#### Certificate block

Each QUIC endpoint takes an optional `[server.quic.certificate]` (or `[server.quic_internal.certificate]`) block. A configured block is always used as given. When it is omitted, the server generates an ephemeral certificate (see [Zero-config defaults](#zero-config-defaults)) on the public endpoint, and on the internal endpoint when `verify_client_certs = false` — there the certificate only has to satisfy the handshake, since no client is being verified. The internal endpoint with `verify_client_certs = true` has no such fallback: mutual TLS is the authentication, so a missing certificate fails startup. The block as a whole is optional, but when it is present `cert_file` and `pkey_file` are both required — only `cert_chain` is individually optional.

| Field | Default | Description |
| --- | --- | --- |
| `cert_file` | none | Path to the PEM-encoded server certificate. |
| `pkey_file` | none | Path to the PEM-encoded private key. |
| `cert_chain` | none | Path to PEM-encoded CA certificate(s) used to verify client certificates (and also appended to the chain the server presents). Required on any endpoint with `verify_client_certs = true`; the internal endpoint enforces this at startup. |

### HTTP endpoint

`[server.http]` configures the HTTP endpoint that serves the health check and, when enabled, presigned URLs.

| Field | Default | Description |
| --- | --- | --- |
| `enabled` | `true` | Whether to start the HTTP endpoint. |
| `health_only` | `false` | Serve only `/health_check`, without repository or presigned URL routes. Requires `enabled = true`. |
| `host` | `0.0.0.0` | Bind address. |
| `port` | `41339` | Listen port. |
| `max_file_size` | `10485760` | Maximum upload size in bytes (10 MiB). |
| `request_timeout_seconds` | `300` | Overall request timeout. |
| `request_body_timeout_seconds` | `3600` | Request-body read timeout. |
| `available_interval_seconds` | `30` | Interval between store-availability probes. |
| `available_timeout_seconds` | `5` | Timeout for each store-availability probe. |
| `store_health_check` | `false` | Whether the health check also probes the store. |
| `presigned_url_hmac_key` | none | Optional hex-encoded HMAC key that enables the presigned URL feature. See below. |
| `presigned_url_min_ttl_seconds` | `1` | Minimum lifetime a presigned URL may request. |
| `presigned_url_default_ttl_seconds` | `3600` | Default presigned URL lifetime. |
| `presigned_url_max_ttl_seconds` | `86400` | Maximum presigned URL lifetime. |
| `presigned_url_extra_content_types` | `[]` | Content types added to the default set. See below. |
| `presigned_url_denied_content_types` | `[]` | Content types removed from that set. See below. |

#### `presigned_url_hmac_key`

This field is optional. When it's absent, the server starts with the presigned URL feature disabled and logs `Presigned URL feature disabled (presigned_url_hmac_key not configured)`. When it's set, the value must be valid hexadecimal that decodes to at least 32 bytes — generate one with `openssl rand -hex 32`. An invalid or too-short key stops the server from starting. Set this only for deployments that hand out presigned URLs, and use a fresh key per deployment. Vending a presigned URL needs the `presign` permission on the repository. Without `[server.auth]`, every caller holds it.

#### Presigned URL content types

Redeemed content is served only with a `Content-Type` on an allowlist. A type off the allowlist is rejected at mint with 400 and coerced to `application/octet-stream` at redeem.

Both fields are additive: they build on the default set rather than replacing it, so adding one type does not require restating the others. The default set is `application/octet-stream`, `binary/octet-stream`, `image/png`, `image/jpeg`, `image/gif`, `image/webp`, `application/pdf`, and `text/plain`. Both fields default to empty, so a config that sets neither gets exactly that set.

```toml
[server.http]
presigned_url_extra_content_types = ["application/zip", "audio/mpeg"]
presigned_url_denied_content_types = ["application/pdf"]
```

Removals apply after additions, so a type named in both fields is not allowed. Denying every default type is valid. The server logs the resolved set at startup.

Some types can never be allowed, because a browser executes them as a document and redeemed bytes are caller-supplied: `text/html`, `application/xhtml+xml`, `image/svg+xml`, `text/xml`, `application/xml`, `application/xslt+xml`, `text/javascript`, `application/javascript`, and `application/ecmascript`. Naming one in `presigned_url_extra_content_types` stops the server from starting; naming one in `presigned_url_denied_content_types` has no effect.

Each entry must be a bare `type/subtype` drawn from the RFC 9110 token character set. Any of the following stops the server from starting:

| Rejected entry | Example |
| --- | --- |
| Empty or whitespace-only | `""` |
| A parameter | `text/plain; charset=utf-8` |
| A comma-joined list | `image/png,image/gif` |
| A wildcard | `image/*`, `*/*` |
| Whitespace inside the value | `text / html`, `image/pn g` |
| A control character or any non-ASCII character | `image/pñg` |
| Not exactly one `type` and one `subtype` | `png`, `image/`, `image/png/extra` |

> [!NOTE]
> These are array fields, so they cannot be set through a `LORE__` environment variable, and a later config layer replaces the whole array rather than merging it.

### gRPC endpoints

`[server.grpc]` is the public gRPC API over HTTP/2 and TCP. It serves the admin,
storage, revision, repository, environment, thin-client, lock, causal lock, and
notification services in normal mode. `[server.grpc_internal]` is the opt-in server-to-server
endpoint. It is disabled by default and requires mutual TLS. Both tables share
the same fields.

> [!NOTE]
> `[server.grpc]`'s default port `41337` is the same number as `[server.quic]`, but the two do not conflict: gRPC listens on TCP and QUIC on UDP.

| Field | Default (`server.grpc`) | Description |
| --- | --- | --- |
| `host` | `0.0.0.0` | Bind address. |
| `port` | `41337` (`grpc`), `41340` (`grpc_internal`) | Listen port. |
| `request_handler_timeout_seconds` | `50` | Per-request handler timeout in seconds. Keep below any upstream load-balancer timeout. |
| `http2_keepalive_interval_seconds` | none | HTTP/2 keep-alive PING interval in seconds. Unset by default. |
| `http2_keepalive_timeout_seconds` | none | HTTP/2 keep-alive PING timeout in seconds. Unset by default. |
| `certificate` | none | Optional `[server.grpc.certificate]` / `[server.grpc_internal.certificate]` block — same fields as the [Certificate block](#certificate-block). When present, the endpoint serves TLS. A `lore://` client speaks gRPC without TLS, so it can't connect to an endpoint that has a certificate. Clients then connect over `lores://`. |

`[server.grpc_internal]` additionally honors two fields that `[server.grpc]` ignores:

| Field | Default | Description |
| --- | --- | --- |
| `enabled` | `false` | Whether to start the replication endpoint. Set `true` to opt in. |
| `verify_client_certs` | `true` | Require client certificates (mutual TLS). The endpoint refuses to start unless this is `true` with a full certificate triple (`cert_file` + `pkey_file` + `cert_chain`), or explicitly set to `false` to accept unverified clients. |

### gRPC public services

`[server.grpc_public_services]` holds one block per service the public gRPC endpoint can register, plus `forwarded_requests`.

Every service block accepts `enabled` and a `general` namespace. A block may
also define service-specific fields. A `general` field affects only the
services named in its description:

| Field | Default | Description |
| --- | --- | --- |
| `enabled` | `true` | Whether the public router registers this service. Set `false` and every RPC on it answers `UNIMPLEMENTED`. |
| `general.max_encoding_message_size` | unset | Maximum encoded gRPC response size in bytes. When unset, the gRPC framework default applies. Honored by `lock_service`. |

Use `lock_service.general.max_encoding_message_size` instead of
`lock_service.max_encoding_message_size`, which current servers ignore. During
a mixed-version rollout, set both paths. Legacy servers read the direct key;
current servers read the key beneath `general`. Remove the direct key after all
servers are upgraded.

#### Selecting services

An absent block means enabled. A present block without `enabled` also means
enabled. Restrict a deployment by disabling every service it must not serve:

| Block | Registers |
| --- | --- |
| `admin_service` | `urc.rpc.AdminService` (`ServerInfo`, `Obliterate`) |
| `storage_service` | `urc.rpc.StorageService` and `lore.storage.v1.StorageService` |
| `revision_service` | `urc.rpc.RevisionService` and `lore.revision.v1.RevisionService` |
| `repository_service` | `urc.rpc.RepositoryService` and `lore.repository.v1.RepositoryService` |
| `environment_service` | `urc.rpc.EnvironmentService` and `lore.environment.v1.EnvironmentService` |
| `thin_client_service` | `lore.thin_client.v1.ThinClientService`. Every RPC it serves is a read. |
| `lock_service` | `urc.lock.LockService`. Also requires `[lock_store]` at a mode other than `none`. |
| `causal_lock_service` | `lore.lock.v1.CausalLockService`. Also requires a lock store with a causal lock store: `[lock_store]` mode `local`, or a plugin that provides one. See [Causal lock service](#causal-lock-service). |
| `notification_service` | `lore.notification.NotificationService`. Registers for local notification mode, the default when `[notification]` is absent. Notification plugins provide a sender but do not register this public service. |

One block gates a whole proto family. The legacy `urc.rpc` services are not
read-only shadows of their `v1` twins. They carry `BranchPush`,
`RepositoryCreate`, and `RepositoryDelete`.

Each flag is a scalar, so it is also settable from the environment:

```shell
LORE__SERVER__GRPC_PUBLIC_SERVICES__STORAGE_SERVICE__ENABLED=false
```

Disabling every service is legal. The process starts, and the public gRPC
listener answers every RPC with `UNIMPLEMENTED`. The same result occurs when
only `lock_service` is enabled without a store, or only `notification_service`
is enabled with a notification plugin. An empty effective set logs a warning:
`No public gRPC services registered; every RPC on this listener will answer
UNIMPLEMENTED`.

Unknown keys are ignored, as elsewhere in the settings. A misspelled block or
key therefore leaves the service registered. Verify the effective set in the
startup log.

The startup message `Registered public gRPC services` lists the services that
the router registered. Its `authenticated` field reports whether `[server.auth]`
is active. The effective set can differ from the configured set because
`lock_service` requires a store, `causal_lock_service` requires a causal lock
store, and `notification_service` requires local mode.

For example, a read-only thin-client deployment disables every other service:

```toml
# Enabled by default; written out so the file states what the process serves.
[server.grpc_public_services.thin_client_service]
enabled = true

[server.grpc_public_services.admin_service]
enabled = false

[server.grpc_public_services.storage_service]
enabled = false

# ... revision_service, repository_service, environment_service,
#     lock_service, causal_lock_service, notification_service
```

`lore-server/config/thin.example.toml` is a complete example. It contains the
exclusions above, disables the QUIC and HTTP listeners, and points both stores
at a separate full server so the process keeps no repository copy. Copy it to a
separate directory as `default.toml`, then point `LORE_CONFIG_PATH` at that
directory. The server does not load the example in place.

> [!IMPORTANT]
> These flags govern only the gRPC router. For a read-only process, disable
> QUIC and either disable HTTP or enable its health-only mode. Set `server.quic.enabled = false` for the thin role. To serve HTTP health
> without repository content routes, use the block below. The gRPC listener
> continues serving thin RPCs on port 41337; this feature adds no gRPC Health RPCs.
>
> A service added in a later release defaults to enabled. It therefore mounts on
> a restricted deployment without an edit. Check the `Registered public gRPC
> services` line after an upgrade.

```toml
[server.http]
enabled = true
health_only = true
host = "0.0.0.0"
port = 41339
store_health_check = true
available_interval_seconds = 30
available_timeout_seconds = 5
```

Health-only mode serves unauthenticated `GET /health_check`: cached store
availability returns 200, or 503 when unavailable and `store_health_check` is true.
Repository and presigned content routes return 404. The server ignores presign
configuration in this mode. Omitting `health_only` keeps existing full HTTP
behavior; `enabled = false` prevents the listener regardless of `health_only`.

The health cache starts available and the monitor waits before its first sample.
The interval above is thirty seconds; the monitor enforces a minimum ten-second
interval. The store receives the configured five-second availability budget.
Replicated-store availability reads a client health flag, rather than verifying
an upstream transaction or continuously testing authentication and tables.

Maintenance retains its existing 200 response without store checks. This single
endpoint does not distinguish liveness from readiness: account for maintenance
and store outages when choosing readiness and restart policies. A binary built
with health-only support is required before using this configuration.

#### Causal lock service

The `causal_lock_service` block takes these fields beside `enabled` and `general`, of which it
honors `general.max_encoding_message_size`:

| Field | Default | Description |
| --- | --- | --- |
| `max_acquire_entries` | `32000` | The most entries one `Acquire` stream takes. A stream whose `Open` declares more, or that sends an entry past it, fails with `RESOURCE_EXHAUSTED` and the reason `ERROR_REASON_ENTRY_CAP`, naming the cap, and the transaction keeps nothing; a client splits its acquisition at the cap. A stream keeps about 180 bytes for each entry, and up to twice that while its lists grow. A transaction stops reserving 20 seconds after its first reservation, 10 seconds before that reservation lapses: at 32 reservations in flight and 17 milliseconds a reservation, about 38,000 entries reserve in that time, so a stream at the default cap fits. A deployment that raises the cap past that can have a full stream give up and keep nothing. |
| `max_acquire_streams` | `64` | The most `Acquire` streams the server runs at once. A stream opened past it fails with `RESOURCE_EXHAUSTED` and no reason, a throttle a client retries, before it reserves anything; it doesn't wait. With `max_acquire_entries`, it bounds the memory the streams hold together. The server refuses to start with a value above `2305843009213693951`. |
| `acquire_idle_timeout_seconds` | `60` | How long an `Acquire` stream waits for the client's next message, or for the client to take a result, from the later of the client's last message and the server's last result or the end of its work on the client's last message. A stream past it fails with `DEADLINE_EXCEEDED` and cancels its reservations. Set a load balancer's idle timeout in front of the server above it. The server refuses to start with a value above `3600`, one hour. |

At a shutdown signal, the server stops taking connections and ends each `Acquire` stream with
`UNAVAILABLE`, which a client can retry, where the stream waits for its client, as soon as it next
does, or before it confirms; a stream that confirmed keeps its locks. It waits for the other streams
in flight for up to `server.connection_close_timeout_seconds`. An `Acquire` stream still busy then
runs until it next waits for its client or confirms; any other stream still open then is stopped.
Before it exits, the server waits for each `Acquire` stream to cancel the reservations it didn't
confirm and to send the notifications of the locks it confirmed. A reservation a stream fails to
cancel lapses 30 seconds after it was written.

```toml
[environment.config]
causal_locks = true

[server.grpc_public_services.causal_lock_service]
max_acquire_entries = 20000
max_acquire_streams = 32
acquire_idle_timeout_seconds = 120
```

#### Forwarded requests

`[server.grpc_public_services.forwarded_requests]` lets this server answer selected
public RPCs by forwarding them to another Lore server's internal endpoint. It is
absent by default, and no RPC is forwarded until it is named under `enabled_rpcs`.

`[server.grpc_public_services.forwarded_requests.enabled_rpcs]` takes one boolean
per forwardable RPC, all `false` by default. Releases add to the set; an unknown
key here is ignored, so a name that is not yet forwardable forwards nothing.

`lock_query`, `lock_lock`, `lock_status` and `lock_unlock` forward the lock
service's `Query`, `Lock`, `Status` and `Unlock`. The peer answers them only if
its own `[lock_store]` is at a mode other than `none`; otherwise it answers
`UNIMPLEMENTED`, which the forwarding server relays to its client. The
forwarding server authorizes the caller before it forwards, including whether
an `Unlock` may release other users' locks, and the peer sends the lock and
unlock notifications. The peer trusts that authorization, as it does for every
forwarded RPC, so only Lore servers should hold a client certificate its
internal endpoint accepts. A peer running a release without one of
these RPCs answers it `UNIMPLEMENTED` as well, so upgrade the peer before
turning a flag on.

`[server.grpc_public_services.forwarded_requests.client]` configures the channel to
the peer. The defaults suit a long-lived connection that sits idle between
forwards; tune them to the path the peer is actually reached over:

| Field | Default | Description |
| --- | --- | --- |
| `url` | none (required) | The peer's internal gRPC endpoint, for example `https://peer.example.com:41340`. |
| `certs` | none | Optional certificate block for mutual TLS to the peer — same fields as the [Certificate block](#certificate-block). The peer's `[server.grpc_internal]` requires client certificates unless it sets `verify_client_certs = false`. |
| `connect_timeout_seconds` | `5` | Ceiling on the TCP connect, divided across the addresses the URL resolves to. It covers neither DNS resolution nor the TLS handshake, so it is not a bound on the whole of establishing a connection. |
| `request_timeout_seconds` | `40` | Deadline for each forwarded request. Keep below the `request_handler_timeout_seconds` of the endpoint doing the forwarding, so that handler outlives the call it forwards. |
| `tcp_keepalive_seconds` | `30` | TCP keep-alive probe interval. Holds open any NAT or proxy flow state on the path while the channel is idle between requests. |
| `http2_keepalive_interval_seconds` | `20` | HTTP/2 keep-alive PING interval. Keep below the idle timeout of anything on the path that reaps idle connections. Pings are sent while the channel is idle, not only while requests are in flight. |
| `http2_keepalive_timeout_seconds` | `10` | How long a keep-alive PING may go unanswered before the connection is dropped and redialled. |

```toml
[server.grpc_public_services.forwarded_requests.client]
url = "https://peer.example.com:41340"

[server.grpc_public_services.forwarded_requests.client.certs]
cert_file = "/etc/lore/tls/client.crt"
pkey_file = "/etc/lore/tls/client.key"
cert_chain = "/etc/lore/tls/ca.crt"

[server.grpc_public_services.forwarded_requests.enabled_rpcs]
repository_get = true
```

### Authentication

`[server.auth]` configures JWT verification for the gRPC API. When `[server.auth]` is defined, JWT verification is enabled. If it is absent, the services accept unauthenticated requests, and every caller holds `read`, `write`, `obliterate` and `presign` on every partition. Repository delete and branch protection, which otherwise need `owner` or `admin`, or `write` for the repository's creator, need only `write` there, since an unauthenticated caller has no identity to compare with the creator. So does a change of the repository metadata key `unmergeable`, `lock-enforcement` or `chain-enforcement`, which otherwise needs `owner` or `admin`, beside `write`, whoever created the repository. With `[server.auth]`, `set-protected` also permits branch protection; `lore branch protect` and `lore branch unprotect` also need `write`. If `[server.auth.jwk].endpoint` is set, it will be used as the JWKS endpoint. If not, the validation keys will be discovered from JWT issuer OIDC discovery document.

When `[server.auth]` is present, `jwt_issuer` and `jwt_audience` are both mandatory and the server refuses to start without them: A deployment that verifies tokens without pinning issuer would accept tokens from any issuer. And a deployment that doesn't pin the audience would accept tokens minted for any service.

| Field | Default | Description |
| --- | --- | --- |
| `jwt_issuer` | required | Accepted JWT `iss` values, as a string or an array. Tokens whose issuer matches no entry are rejected. Two entries are for the duration of an issuer's `iss` cutover if the issuer is changed. The validator accepts tokens minted under both the old and the new value while both are in flight. |
| `jwt_audience` | required | Array of accepted JWT `aud` values. A token's audience must match one entry. |
| `jwt_typ` | none | Accepted JWT `typ` header values, as a string or an array. When set, a token whose header carries no `typ`, or a `typ` that doesn't match any of the entries, is rejected. If unset, the token value is not checked. `jwt_typ = "at+jwt"` is the RFC 9068 access-token profile for OAuth2/OIDC deployments, and should be used for OIDC-compliant setups. Values compare as media types: case-insensitively, and with or without the `application/` prefix, so `at+jwt` also accepts `application/at+jwt`. |
| `jwk` | none | The optional `[server.auth.jwk]` sub-table below. |
| `oidc` | none | The optional `[server.auth.oidc]` sub-table below, which configures the OIDC provider info shown to clients. |
| `permission_claim` | none | Dotted path of the JWT claim carrying the caller's allowed actions, e.g. `realm_access.roles` (Keycloak) or `groups` (Dex). When using `GlobalGrantsAuthorizer` (Tier 1), this JWT claim defines where the user's global permissions are read from. When `resource_claim` is set and `ResourceGrantsAuthorizer` (Tier 2) is in use, it instead names the field inside each resource entry holding the per-partition actions, defaulting to `permission`. |
| `implicit_actions` | `["write"]` | Actions every token holder gets under `GlobalGrantsAuthorizer` (Tier 1), added to those `permission_claim` carries and to `read`, which any token implies. Set `[]` to grant `write` through a role only, or, without `permission_claim`, to make the server read-only. Any of `read`, `write`, `owner`, `admin`, `migrate`, `push-protected`, `set-protected`, `obliterate`, `presign` and `conclude-on-behalf` may be listed; any other name is a configuration error. The server refuses to start with it set beside `resource_claim` or `auth_url`, where it would do nothing. |
| `resource_claim` | none | Dotted path of the JWT claim carrying per-repository resource grants. If this is set, enables the granular `ResourceGrantsAuthorizer` (Tier 2) authorizer. |
| `resource_id_claim` | `resource_id` | The field inside each resource entry that names the resource, for providers whose entry shape cannot be changed. Keycloak's UMA `authorization.permissions` entries carry the resource name in `rsname`, for example: set `resource_claim = "authorization.permissions"`, `resource_id_claim = "rsname"` and `permission_claim = "scopes"` to read them. Tier 2 only. |
| `resource_id_template` | `urc-{id}` | Template that renders a repository id into the corresponding resource name. `{id}` is replaced by the repository id. When verifying permissions with `ResourceGrantsAuthorizer` (Tier 2), uses this string to search for the matching resource entry in the JWT. |
| `resource_wildcard` | `urc-*` | The resource name that matches every repository. |
| `baseline_access` | `denied` | What the `baseline` repository catalog answers to `lore repository list`: `denied` (the default) lists none, `reachable` lists every partition ID the server holds. Gates listing of the IDs only, never grants access to the contents. `denied` blocks no operation on a partition the caller holds a grant for. Not consulted by the `auth_service` or `user_service` catalogs. A server with no `[server.auth]` lists everything it holds. |
| `repository_catalog` | derived | Which catalog answers `lore repository list`: `user_service` fetches the list from `RepositoryList` on the `lore.user.v1.RepositoryRegistryService` at `[environment.endpoint] user_url`, and requires `user_url`. `auth_service` fetches the list from `UrcAuthApi` gRPC service's `LookupUserPermissions`. `baseline` fetches the list from the server's own store, based on `baseline_access` configuration rule. When unset, uses `user_service` if `[environment.endpoint] user_url` is set, else `auth_service` if `auth_url` is set, and `baseline` otherwise. Both remote catalogs forward the caller's own token. A listing of more than 100,000 partitions fails with `RESOURCE_EXHAUSTED`. Set this to `auth_service` to keep an auth-service catalog on a deployment authorizing from token claims, or set it to `baseline` to list from the server store on a `UrcAuthApi` deployment. |
| `repository_catalog_url` | `auth_url` | The `UrcAuthApi` endpoint the `auth_service` catalog asks. The `user_service` catalog ignores it and asks `user_url`. Defaults to `[environment.endpoint] auth_url`. This is required with `repository_catalog = "auth_service"` when `auth_url` is unset. The catalog forwards the caller's own token, so the endpoint must accept the tokens this server verifies. |

The caller's identity, recorded as the creator of what the caller makes and compared wherever an identity is checked, is read from the token: its `identity` claim, or the namespaced alias `https://lore.org/claims/identity`, where the issuer mints one, and `sub` otherwise. No setting names it.

#### Actions by operation

With `[server.auth]`, each operation needs an action on the repository. Under `GlobalGrantsAuthorizer` (Tier 1) the actions come from `implicit_actions` and `permission_claim` and hold for every repository. Under `ResourceGrantsAuthorizer` (Tier 2) they come from the resource entry that names the repository, or from the `resource_wildcard` entry.

| Operation | Action needed |
| --- | --- |
| Clone a repository | `read` |
| Create a repository | `write` |
| Push | `write` |
| Obliterate (`lore file obliterate`) | `obliterate`. Neither `write` nor `owner` includes it. |
| Delete a repository | `owner` or `admin`, or `write` for the repository's creator |
| Protect or unprotect a branch | `write`, plus `owner`, `admin` or `set-protected`, or being the repository's creator |
| Change the repository metadata key `unmergeable`, `lock-enforcement` or `chain-enforcement` | `owner` or `admin`, beside `write` |
| Vend a presigned URL | `presign` |

`[server.auth.jwk]`:

| Field | Default | Description |
| --- | --- | --- |
| `endpoint` | none | URL of the JWKS (JSON Web Key Set) endpoint, as an override for providers with non-standard discovery. It replaces only the `jwks_uri` lookup, not the discovery document fetch that `[server.auth.oidc]` makes at startup (see `[server.auth.oidc]` below). When unset and `jwt_issuer` is an issuer URL, the server resolves the endpoint through OIDC discovery: it fetches `<jwt_issuer>/.well-known/openid-configuration` (the first jwt_issuer entry, when several issuers are configured) and takes `jwks_uri` from it. The server fetches and caches signing keys at startup, and fetches them again on an unknown key ID, on a failed signature check, and once they are older than `max_age_seconds`. If this is unset, and `jwt_issuer` has no issuer URL, this is a startup error. |
| `max_age_seconds` | `600` | The age, in seconds, past which the server fetches the keys of `jwt_issuer`, and of a separate `token_exchange_issuer`, again. The fetch drops the keys the issuer no longer lists, so tokens signed by a withdrawn key are refused within this time. A value below `10` is read as `10`, the shortest interval between two fetches. If the fetch fails, the server logs a warning, keeps accepting the cached keys, and tries again this long after the failed fetch started. Verifying a token whose key is cached never waits for this fetch. |

```toml
# Presence of `[server.auth]` enables JWT verification. By default the
# JWKS endpoint is resolved through OIDC discovery against jwt_issuer.
# Add [server.auth.jwk] endpoint = "..." to override the jwks_uri lookup.
# Without [environment.endpoint] auth_url, [server.auth.oidc] is required:
# it tells clients where to log in.
[server.auth]
jwt_issuer = "https://accounts.example.com"
jwt_audience = ["lore-service"]

[server.auth.oidc]
client_id = "lore-cli"
```

`[server.auth.oidc]`:

When this table is present, the environment service advertises an OIDC provider to clients. `GlobalGrantsAuthorizer` (Tier 1) and `ResourceGrantsAuthorizer` (Tier 2) require it, since without `[environment.endpoint] auth_url` clients have no other way to log in. If `auth_url` is set, it is optional, and advertises the OIDC path next to the auth service during a migration. The advertised OIDC issuer is the first `jwt_issuer` entry, which must be an issuer URL. To advertise it, the server fetches `<issuer>/.well-known/openid-configuration` for that entry at startup, also when `[server.auth.jwk].endpoint` is set. The document must carry `jwks_uri` and an `issuer` equal to that entry. If the fetch fails, the server doesn't start.

| Field | Default | Description |
| --- | --- | --- |
| `client_id` | required | The public client ID clients present to the provider. |
| `scopes` | `[]` | Default scopes clients request at an interactive (device) login. Empty leaves the choice to the client. |
| `client_credentials_scopes` | `[]` | Scopes clients request when they log in with the client credentials grant, `lore auth login --client-id`. Set it for a provider that adds the claims Lore reads only for a requested scope. Empty requests no scope, which leaves the client's default scopes to the provider. `scopes` doesn't apply to this grant. Clients from the release that adds this setting on send the scopes; older clients send none. |
| `preferred` | `false` | Whether a client should use OIDC auth rather than at `auth_url`, if both are configured. Used during migration to route clients to the old auth by default, while allowing testing of the new OIDC auth. |
| `token_exchange_issuer` | `jwt_issuer` | The issuer of the RFC 8693 token-exchange endpoint that mints partition-scoped tokens. Set it only when a separate token service does the exchange, as an http or https issuer URL. If `jwt_issuer` lists it, the `jwt_issuer` keys verify its tokens. Otherwise, the server verifies a token naming the service as `iss` against the service's own keys, found through `<token_exchange_issuer>/.well-known/openid-configuration`, and every other token against the `jwt_issuer` keys. It fetches the service's keys at startup and doesn't start if it can't. `jwt_audience` and `jwt_typ` apply to the service's tokens too, and `[server.auth.jwk].endpoint` to the `jwt_issuer` keys only. Tier 2. |
| `resource_template` | none | Template string for mapping a partition to an RFC 8707 resource, for example `https://lore.example.com/partitions/{id}`. `{id}` is replaced by the partition ID. Tier 2. |
| `scope_template` | none | Template string for mapping a partition to a scope value, for example `partition:{id}`. For OIDC providers that use scope for token exchange, not `resource`. Tier 2. |

`ResourceGrantsAuthorizer` (Tier 2, `resource_claim` set) requires one of `resource_template` and `scope_template`. The templates are mutually exclusive.

```toml
[server.auth]
jwt_issuer = "https://accounts.example.com"
jwt_audience = ["lore-service"]
resource_claim = "resources"

[server.auth.oidc]
client_id = "lore-cli"
scopes = ["openid", "offline_access"]
resource_template = "https://lore.example.com/partitions/{id}"
```

#### Unsigned identity

Without `[server.auth]`, the server records every caller as `<unknown>`, so a lock or a notification can't tell one user from another. With `server.trust_unsigned_identity = true`, the server reads the identity from a bearer token without checking its signature or the values of `iss`, `aud` and `exp`. The token must still carry `iss`, `sub`, `aud`, `iat` and `exp`. It takes the `identity` claim, or `sub` when there is none, as other deployments do. A client sends such a token when the server advertises no authentication and the call has an identity, from `--identity` or the repository or global configuration. A request without a token is still accepted as `<unknown>`. A token that doesn't decode or names no identity is refused: with `UNAUTHENTICATED` on gRPC, with `401` on HTTP, and as an authorization failure on QUIC.

The identity names the caller and grants nothing: permissions stay as described above for a server without `[server.auth]`. Any caller can claim any identity, and hooks receive the token's `is_service_account` claim as given. No caller holds `owner` or `admin`, so only a caller naming the lock's owner can release it: `lore --identity <owner> lock release <path>`. A lock that a client without an identity took is owned by `<unknown>`.

#### Auth service client

Permission checks, the repository catalog and the repository registry each keep one channel to the
service they call: the URL `[environment.endpoint]` names in `auth_url` or `user_url`, or the
catalog's `repository_catalog_url`. Every call each of them makes shares its channel, so the server
looks a service's name up and makes a connection only when it first needs one or a connection drops.
A server therefore holds at most three connections to these services. A malformed URL stops it at
startup if a component it selected uses that URL; one no selected component uses is never read.
Calls to these services have no deadline. A call sent on a connection that died without closing
waits for the next keep-alive PING to go unanswered, up to the interval plus the timeout, and then
fails. A call made while its channel redials waits for the redial. Its TCP connect
is bounded by the connect timeout, but its name lookup and TLS handshake have no limit of their own.

`[server.auth_service_client]` tunes how a connection is made and kept open. Each duration is a
whole number of seconds from 1 to 86400 (one day).

| Field | Default | Description |
| --- | --- | --- |
| `connect_timeout_seconds` | `5` | How long the TCP connect may take, split evenly across the service's addresses of each IP family, with the two families racing. It covers neither the name lookup nor the TLS handshake. Calls made while a channel redials wait on the connect, so it bounds how long an address that answers nothing holds them. |
| `tcp_keepalive_seconds` | `30` | Idle time before TCP keep-alive probes start. Holds open any NAT or proxy flow state on the path while the channel is idle between calls. |
| `http2_keepalive_interval_seconds` | `20` | HTTP/2 keep-alive PING interval while a call is open. Keep below the idle timeout of anything on the path that reaps idle connections, and above the shortest PING interval the service allows: a gRPC server may close a connection that PINGs more often than it permits. |
| `http2_keepalive_timeout_seconds` | `10` | How long a keep-alive PING may go unanswered before the connection is dropped and redialed. |
| `http2_keepalive_while_idle` | `false` | Also send PINGs while no call is open. A gRPC server may close a connection that PINGs often with no call open, so turn this on only where the service allows it. |

```toml
[server.auth_service_client]
http2_keepalive_interval_seconds = 30
```

### Container sockets

`[server.uds]` serves the containers of one machine over stream sockets in the filesystem, one socket per container: Unix domain sockets on Linux and macOS, and `AF_UNIX` sockets on Windows. A server that does so is the machine's [machine server](../glossary.md#machine-server); [Run a machine server for containers](../how-to/run-a-machine-server-for-containers.md) sets one up. A client reaches a socket through a `lore-unix://<upstream host>/<repository>` remote, with `LORE_UDS_SOCKET` naming the socket (see the [Lore CLI configuration reference](lore-cli-config.md#environment-variables)). A connection that opens with the storage handshake speaks the storage protocol, and the server answers it from its stores with the same storage service as `[server.quic]`. A connection that opens with the HTTP/2 client preface carries gRPC over plaintext HTTP/2, which the server forwards to the host each request names (see [Forwarded gRPC](#forwarded-grpc)). The server closes a connection that opens with neither. The table does nothing unless it sets `enabled = true`.

| Field | Default | Description |
| --- | --- | --- |
| `enabled` | `false` | Whether to serve the sockets. |
| `sockets` | `[]` | Socket paths, one per container, each in a directory bind-mounted into its container. A relative path resolves against the server's working directory. See [Socket files](#socket-files). |
| `socket_mode` | `0o666` | Permission bits of each socket file on Unix. On Windows, a mode that lets others write (`0o002`) lets the machine's users connect to the socket; otherwise the socket keeps what its directory grants. |
| `credits` | `4000` | Requests a connection may have in handling. The server states it in its handshake, and a client never has more requests outstanding. |
| `credit_bytes` | `268435456` | Bytes a connection may hold (256 MiB): its request bodies in handling, the largest response, `262480` bytes, for each read (`Get`, `GetResolved`) in handling, and its responses the socket has not taken yet. The server states it in its handshake. |
| `max_connections_per_socket` | `64` | Connections a socket holds at once, storage and gRPC alike, which the container's processes share. The server closes a connection past the limit as it accepts it. A closed connection counts until its requests in handling finish. |
| `socket_bytes` | `1073741824` | Bytes all of a socket's connections may hold together (1 GiB): request bodies of `4096` bytes or more in handling, the largest response for each read in handling, and responses not yet written. Smaller request bodies count against their connection's `credits` and `credit_bytes` only, so a socket may have up to `max_connections_per_socket` times `credits` of those requests in handling, `256000` by default. |
| `handler_timeout_seconds` | `50` | Longest the server handles one storage request before it answers `SlowDown`, from `1` to `65535`. The server states it in its handshake. |
| `forward` | `{}` | Hosts gRPC is forwarded to: a table from the host name a request names to the URL the server reaches that host at. See [Forwarded gRPC](#forwarded-grpc). |

When a connection reaches `credits`, `credit_bytes` or `socket_bytes`, the server stops reading it until a handler finishes or a response is written, and the socket's own buffer holds the client back. The server never answers `SlowDown` for these limits.

The server closes a connection whose first four bytes, or the rest of its storage handshake or HTTP/2 client preface after them, take more than 5 seconds to arrive. It also closes a storage connection whose client takes none of its responses for 30 seconds. No setting changes either bound.

At the shutdown signal, the server stops accepting on its sockets and closes every socket connection, storage and gRPC alike, as it closes its QUIC connections. Requests still in handling get no response. A client reconnects with back-off once a server answers on the socket again, and sends a request the closed connection failed once more.

With `enabled = true`, the server refuses to start unless all of these hold:

- `[server.auth]` is set, since the sockets verify every token.
- The authorizer grants per partition: `[environment.endpoint] auth_url` is set, or `[server.auth] resource_claim` is (Tier 2). `GlobalGrantsAuthorizer` (Tier 1) lets every authenticated caller reach every partition, so the sockets refuse it.
- `sockets` names at least one path.
- `handler_timeout_seconds` is from `1` to `65535`.
- Every key in `forward` is a bare host name, with no scheme or port, and every value is a valid URL.

An empty `forward` starts the server with a warning: its containers then reach no host over gRPC, so they can't clone or push.

Whatever its configuration, the server refuses to start with `LORE_UDS_SOCKET` set in its own environment: the variable would send the server's own gRPC, such as a `remote` store's calls to its upstream, into a socket (see the [Lore CLI configuration reference](lore-cli-config.md#environment-variables)). An empty value reads as unset.

The server raises a value below its floor instead of refusing it: `credits` to `1`, `credit_bytes` and `socket_bytes` to `524960`, twice the largest message body, and `max_connections_per_socket` to `1`. It lowers `credits` above `1048575` to `1048575`.

#### Socket files

For each path in `sockets`, the server:

- Creates the socket's directory when it is missing. On Unix it leaves the directory's permissions to the operator. On Windows a directory it creates lets only SYSTEM, the Administrators and its owner change it, and the machine's users list and traverse it; the server refuses an existing directory that another account owns or may change.
- Claims the path with a lock file beside the socket, `<socket>.lock`, and refuses a path that another server has claimed or answers on. The lock file stays after the server stops.
- Removes whatever file is at the path once nothing answers on it, a socket or not, so a `sockets` entry must name a path that holds no other file. Then binds a new socket at the path and applies `socket_mode` to it.
- Removes the socket file when it stops.

A socket the server cannot claim or bind stops the server.

#### Forwarded gRPC

A client that names a socket sends every gRPC request through it, with the host it would have dialed as the request's authority: the upstream, its authentication service, and each service endpoint the upstream advertises. `forward` maps each such host name, without its port and compared without regard to case, to the URL the server reaches it at, so it names every one of them. Each socket reaches each host over a connection of its own, with TLS for an `https` URL, so a container that stops reading a response holds up no other container's requests. It answers a request for a host the table does not name with `PERMISSION_DENIED`, and a request it cannot deliver with `UNAVAILABLE`. A request's metadata, its token included, passes through unchanged: the server verifies no token on gRPC, and the host it forwards to authorizes the caller.

```toml
# Also needs [server.auth] and an authorizer that grants per partition; see above.
[server.uds]
enabled = true
sockets = ["/var/run/lore/build-1/lore.sock", "/var/run/lore/build-2/lore.sock"]

[server.uds.forward]
"lore.example.com" = "https://lore.example.com:41337"
"auth.example.com" = "https://auth.example.com"
```

## Store settings

Lore Server keeps three stores: an immutable store for content-addressed fragments, a mutable store for branch pointers, and a lock store for distributed locking. Each is configured by a top-level table — `[immutable_store]`, `[mutable_store]`, `[lock_store]` — whose `mode` field selects the backend.

| Table | `mode` default | Available modes |
| --- | --- | --- |
| `[immutable_store]` | `local` | `local`, `composite`, `replicated`, `remote`, or a plugin name such as `aws`. |
| `[mutable_store]` | `local` | `local`, `remote`, or a plugin name such as `aws`. |
| `[lock_store]` | `local` | `local`, `none`, or a plugin name such as `aws` (DynamoDB). |

`lock_store.mode = "none"` builds no lock store, so `LockService` does not register. The mode exists because `default.toml` sets `[lock_store]` and a layered configuration cannot remove a key a lower layer supplied.

A lock-store plugin that builds a causal lock store, such as `aws` with `causal_dynamodb_table` set, needs a mutable store that lists the repositories it holds: its reaper reaps the repositories the mutable store lists, and a `remote` mutable store lists none, so the server refuses to start with that pairing. The `local` lock store reaps what its own index lists, beside any mutable store.

Each mode reads its settings from a matching sub-table. The `local` mode uses `[immutable_store.local]`, `[mutable_store.local]`, and the in-memory local lock store. Plugin modes such as `aws` read from `[plugins.<name>]` (see [Plugin backends](#plugin-backends)).

### Local store mode

`[immutable_store.local]` and `[mutable_store.local]` configure the on-disk local stores. The mutable store accepts only `path`, `flush_delay_seconds` and `max_parallel_background_flushes`; the immutable store accepts the full set below.

| Field | Default | Applies to | Description |
| --- | --- | --- | --- |
| `path` | derived `<temp>/lore-server` | both | Filesystem location for the store. When empty, the server derives a path under the system temporary directory at startup (ephemeral — see [Zero-config defaults](#zero-config-defaults)). |
| `flush_delay_seconds` | `10` | both | Seconds between background flushes to disk. In the immutable store, index writes pending after a capacity eviction pass are also spread across this interval, group by group, except in maintenance mode, where they are written as the pass ends. If the server stops before a group's writes reach disk, the entries evicted from that group are back when it restarts. A graceful shutdown waits for pending writes. A hard stop (a crash, a power cut, a killed process) loses the writes not yet on disk: at least those of the last interval, such as a repository created just before it, and those of groups still waiting their turn (see `max_parallel_background_flushes`). |
| `max_parallel_background_flushes` | `16` | both | Most background flushes of the store's index groups written at once. A group past the limit waits its turn once its flush delay is up, in the order the groups became due, so that a push or read touching every group does not queue all their index writes at once. `0` sets no limit. No value turns background flushes off. Flushes the server waits for, such as at shutdown, are not limited. A group waiting its turn keeps its changes unwritten past `flush_delay_seconds`, and a server that stops meanwhile loses them as it would within the delay. |
| `max_capacity` | none | immutable | Maximum number of entries before eviction. |
| `max_size` | none | immutable | Maximum total store size in bytes before background compaction reclaims space. Compaction rewrites a group's packfiles only once at least 10% of their bytes are no longer referenced. |
| `eviction_delay` | none | immutable | Interval in milliseconds between eviction passes. Defaults to 10 s when unset. |
| `compaction_delay` | none | immutable | Interval in milliseconds between compaction passes. Defaults to 24 h when unset. |
| `target_capacity_percentage` | `70` | immutable | Capacity-utilization target (percent) that eviction reclaims down to. Applies only when `max_capacity` is set; 0 or ≥100 is treated as `70`. |
| `target_size_percentage` | `70` | immutable | Size-utilization target (percent) that compaction reclaims down to. Applies only when `max_size` is set; 0 or ≥100 is treated as `70`. |
| `compaction_parallel_groups` | `8` | immutable | Number of compaction groups processed in parallel. |

> [!NOTE]
> The `composite` mode layers a local cache tier over a durable plugin tier (for example, a local cache in front of S3). It reads `[immutable_store.composite.local]` and `[immutable_store.composite.durable]`, where the durable tier names a plugin mode such as `aws`, or `remote` (see [Remote store mode](#remote-store-mode)). `[immutable_store.composite] local_cache_min_free_bytes` sets the free space, in bytes, read at the local tier's path below which the composite store stops writing to the local tier what it reads, stores and copies; those are still answered and stored durably. Writes start again once free space reaches the threshold plus a tenth. Absent, the local tier is written whatever its free space. Writes that peers send to the local store, such as replicated puts, are not stopped by it. The reading is the one `[server.local_store_monitor]` takes, so with the monitor off the threshold has no effect. Other composite store internals are out of scope here. Of the replicated store's settings, only `congestion_algorithm` is covered, in [Replicated store mode](#replicated-store-mode).

The lock store's `local` mode takes no sub-table — it builds two in-process, in-memory stores with no fields to configure: the lock store, and the causal lock store, which holds each scope's latest entries beside its locks. Neither persists: a server restart clears every lock and latest entry they hold. Because they live entirely within one server process, they coordinate locks only on that node; distributed locking across a multi-node cluster requires a plugin backend such as `aws` (DynamoDB).

### Causal lock store sweeps

A server with a causal lock store, the `local` mode's or a plugin's, runs two sweeps of it for as long as it serves, from startup until it shuts down: the reaper and the item count sampler. Maintenance mode runs neither. Every server of a deployment runs both. Each lock the reaper releases is released by a write conditional on the lock as the sweep found it, so where several servers share a store, one of them releases each expired lock and announces it. With `local` notifications each server announces only to its own subscribers, so a fleet whose servers share a causal lock table needs a notification plugin for subscribers to see the locks any server's reaper releases, as for every other announcement.

The reaper releases each expired lock without concluding it: a reservation its transaction never confirmed, counted in `lore.causal_lock.lock.abandoned`, and a confirmed lock left past its lease, counted in `lore.causal_lock.lock.expired`, with how long it was held, from when it came to its branch, in the histogram `lore.causal_lock.lock.hold_duration` as `ended` `expired`. A repository it couldn't sweep is counted in `lore.causal_lock.reap.failed`, and the next sweep tries it again. It announces the confirmed locks it releases with the `resource_unlocked` notification, in bounded batches: each batch of locks a sweep releases is announced on its own, one notification for each holder branch and user, split again at 1,024 resources or 1 MiB of encoded resources, so one holder branch and user can get several notifications from a sweep. Each names a file under its path at the branch's latest revision, or, where the file's node there no longer holds the file, at the revision the lock was taken against. It leaves out a confirmed lock whose path neither revision gives, and, for each batch that leaves any out, logs a warning with how many. A reservation that was never confirmed was never announced, and sends nothing. An expired lock that an acquisition takes over before a sweep reaches it is replaced by that acquisition, and isn't announced as unlocked.

The sampler sets the gauge `lore.causal_lock.latest.live_entries` to the store's item count. On DynamoDB that's the table's `ItemCount`, which DynamoDB refreshes about every six hours, so the store calls `DescribeTable` for it at most once an hour while its reads succeed, and answers the count it read in between. After a failed read, the next sample calls again.

| Field | Default | Description |
| --- | --- | --- |
| `reap_interval_ms` | `600000` | How often the reaper sweeps, in milliseconds. An expired lock blocks no acquisition; the reaper releases one that no acquisition has taken over at most about this long after it expires, besides the time the sweep takes. The `local` mode's store can pass over a lock that a write moved in its index during the sweep, which waits for a later sweep, and its sweep of n locks one branch holds walks past about n²/2,048 index entries in all, in pages of at most 1,024. Each sweep lists every repository's held locks, on every server, so a shorter interval costs more reads. A sweep that takes longer than the interval delays the next one rather than running beside it. With `local` notifications, a sweep announces the locks it releases only to this server's subscribers. From 1 to 86,400,000 (a day); any other value fails startup. |
| `sample_interval_ms` | `60000` | How often the sampler reads the item count, in milliseconds. From 1 to 86,400,000 (a day); any other value fails startup. |

```toml
[lock_store]
mode = "local"
reap_interval_ms = 600000
sample_interval_ms = 60000
```

### Remote store mode

The `remote` mode keeps a store at another Lore server, the upstream, which the server reaches as a client does: the immutable store reads and writes content there, and the mutable store loads and stores mutable keys there, but lists none. `[immutable_store] mode = "remote"` reads `[immutable_store.remote]`, `[mutable_store] mode = "remote"` reads `[mutable_store.remote]`, and a composite store's durable tier in `remote` mode reads `[immutable_store.composite.durable.remote]`. The server refuses to start in `remote` mode without the table. How many storage connections it opens to the upstream follows `server.upstream_connections` (see [Server and endpoint settings](#server-and-endpoint-settings)).

| Field | Default | Applies to | Description |
| --- | --- | --- | --- |
| `remote_url` | required | both | URL of the upstream as a client names it, without a repository, for example `lores://lore.example.com:41337`. |
| `verify` | `false` | immutable | Whether the store checks each payload the upstream serves against its address, decoding and hashing it. When `false`, the store trusts the upstream and checks only a payload's sizes. Either way, a client checks each payload it fetches from the server against its address, except a client that trusts its remote (`--trust-remote`, or `trust_remote` or `skip_verify` through the C API), which checks only the sizes. A client that finds a payload corrupt asks the server to heal it: the server drops its own copy only if that copy is corrupt, and asks the upstream to heal only where its own copy was corrupt or missing. |
| `auth_url` | none | immutable | Despite its name, the identity the store authenticates at the upstream as, not a URL. The server uses the login stored for that identity in the token store of the user it runs as. When unset, the store uses the first identity stored there that the upstream accepts. The `remote` mutable store ignores the field and always uses that first identity. |
| `congestion_algorithm` | `bbr` | both | Congestion controller a storage connection to the upstream runs when the store establishes it, which paces what the server sends there, such as content it writes through: `bbr` or `cubic`. A connection to the upstream already established is reused as it is, so where the immutable and mutable stores reach one upstream as the same identity, their connections run the controller of the store that established them. Any other value fails startup. The server reads no environment variable for it; `LORE_QUIC_CONGESTION_ALGORITHM` is for clients with no settings to name one. The most commands each of these connections holds queued or in flight follows `LORE_QUIC_INFLIGHT_COMMAND_LIMIT`, and the gRPC connections to the upstream and to its authentication service follow `LORE_TCP_ZERO_LINGER` (see [Environment variables](lore-cli-config.md#environment-variables)). |

```toml
[mutable_store]
mode = "remote"

[mutable_store.remote]
remote_url = "lores://lore.example.com:41337"
```

### Replicated store mode

The `replicated` mode forwards the immutable store's operations to another Lore server, the peer, which the server reaches on the peer's internal QUIC endpoint, `[server.quic_internal]` (see [QUIC endpoints](#quic-endpoints)). `[immutable_store] mode = "replicated"` reads `[immutable_store.replicated]`, and a composite store's tier in `replicated` mode reads the `replicated` table of that tier, such as `[immutable_store.composite.durable.replicated]`. The server refuses to start in `replicated` mode without the table. Only the table's `congestion_algorithm` and `slow_response_threshold_ms` fields are covered here.

| Field | Default | Description |
| --- | --- | --- |
| `congestion_algorithm` | `cubic` | Congestion controller of each connection the store establishes to the peer's internal QUIC endpoint, which paces what the server sends there, such as the content it stores at the peer: `bbr` or `cubic`. It applies to every connection the store establishes, including those that replace a connection at a periodic refresh or after a failure. A connection already established is reused as it is, with the controller it was established with. What the peer sends back follows the `congestion_algorithm` of the peer's `[server.quic_internal]`. Any other value fails startup. `LORE_QUIC_CONGESTION_ALGORITHM` doesn't apply to it. |
| `slow_response_threshold_ms` | unset | How long, in milliseconds, a request to the peer may wait to be written, its response may take to start arriving after it, or the response may take to arrive once started, before the response is logged as slow. The time to start arriving includes the peer's handling and the round trip. The log names the client slot, opcode and status, and the connection's congestion window, round-trip time and lost packets, and is rate limited across the process. Unset, no response is logged. The `urc.store.replicated.request.queue_to_written`, `urc.store.replicated.response.time_to_header` and `urc.store.replicated.response.header_to_last_byte` metrics record every response either way. |

```toml
[immutable_store]
mode = "replicated"

[immutable_store.replicated]
# remote_url and the store's other settings, not covered here
congestion_algorithm = "bbr"
slow_response_threshold_ms = 1000
```

## Topology settings

`[topology]` selects how the server discovers its peers. The `provider` field is the selector.

| `provider` | Discovery model | Configuration |
| --- | --- | --- |
| `none` (default) | Single-node mode, no peers. | None. |
| `fixed` | Static, built-in peer list. | `[topology.fixed]`. |
| `rotating_id_fixed` | Static peer list whose IDs rotate on an interval (built-in). | `[topology.rotating_id_fixed]`. |
| `composite` | Merges peers from one or more topology sources (built-in). | `[topology.composite]`. |
| `consul` | Dynamic service discovery (plugin). | Configured via `[plugins.consul]`. See [Plugin backends](#plugin-backends). |

When `[topology]` is omitted entirely, the server runs in single-node mode, the same as `provider = "none"`.

### This server's address

`[topology] self_address` names the internal address this server is reached at by its peers, so that a topology can leave the server out of its own peer list. The `fixed` and `consul` topologies require it, also as a source of a `composite` topology: without it the server stops at startup with a `PluginConfigError` that names `[topology] self_address`. Every server in a group can then share one topology configuration and set only its own `self_address`, for example through `LORE__TOPOLOGY__SELF_ADDRESS`.

It is always `address:port`. The address is an IPv4 address, an IPv6 address in brackets, or a host name, and the port is a number from 1 to 65535: `10.0.0.5:41340`, `[fd00::1]:41340`, `lore-0.lore-headless:41340`. A value without a port, with an invalid port or with an IPv6 address outside brackets stops the server at startup with a `PluginConfigError` that names `[topology] self_address` and the value. Host names compare without regard to case, and IP addresses compare by value.

```toml
[topology]
provider = "fixed"
self_address = "lore-0.lore-headless:41340"
```

| `provider` | Use of `self_address` |
| --- | --- |
| `fixed` | Required. Leaves out the peer whose `address` and `port` equal it. A peer at the same address on another port stays. |
| `consul` | Required. Leaves out the discovered service instance whose address and port equal it. The address matched is the service address, or the Consul node address when the service registers none. |
| `composite` | Required when a source is `fixed` or `consul`. Passes the value to each of its sources. A `self_address` set inside a source is ignored, with a warning. |
| `rotating_id_fixed` | Not used: its entries are endpoints such as other regions' load balancers, never this server. |

### Fixed topology

`[topology.fixed]` holds a static `peers` array. Each peer is a table with `address`, `port`, and `locality` — all three are required.

```toml
[topology]
provider = "fixed"
self_address = "192.168.1.11:41340"

[topology.fixed]
peers = [{ address = "192.168.1.10", port = 41340, locality = "SameRegion" }]
```

| Field | Description |
| --- | --- |
| `address` | Peer hostname or IP address. |
| `port` | Peer port. |
| `locality` | Peer locality relative to this server: either `SameRegion` or `OtherRegion`. |

Set [`[topology] self_address`](#this-servers-address) to the server's own address and port so that every server in a group can share one `peers` list without replicating to itself. As a scalar it can come from the environment, for example `LORE__TOPOLOGY__SELF_ADDRESS`, which lets each server name itself while the list stays in a shared file.

```toml
[topology]
provider = "fixed"
self_address = "lore-0.lore-headless:41340"

[topology.fixed]
peers = [
    { address = "lore-0.lore-headless", port = 41340, locality = "SameRegion" },
    { address = "lore-1.lore-headless", port = 41340, locality = "SameRegion" },
]
```

### Rotating-ID fixed topology

`[topology.rotating_id_fixed]` is `fixed` with periodically rotating peer IDs. It takes the same `peers` array plus a required `rotation_interval_seconds`.

```toml
[topology]
provider = "rotating_id_fixed"

[topology.rotating_id_fixed]
rotation_interval_seconds = 300
peers = [{ address = "192.168.1.10", port = 41340, locality = "SameRegion" }]
```

### Composite topology

`[topology.composite]` combines peers from several topologies. Its `sources` array holds nested topology configs, each with its own `provider` and settings.

```toml
[topology]
provider = "composite"
self_address = "192.168.1.11:41340"

[[topology.composite.sources]]
provider = "fixed"
fixed = { peers = [{ address = "192.168.1.10", port = 41340, locality = "SameRegion" }] }

[[topology.composite.sources]]
provider = "consul"
```

## Plugin backends

Backends beyond the built-in store modes and topology providers documented above are supplied by **plugins**, selected with the same `mode` / `provider` fields.

> [!IMPORTANT]
> Plugins are compiled into the server binary, not loaded at runtime. The stock `loreserver` registers the `aws` store and `consul` topology plugins.

### How plugin selection works

Five kinds of backend can be supplied by a plugin, each chosen by a different field:

| Plugin kind | Selector | Built-in alternatives |
| --- | --- | --- |
| Immutable store | `immutable_store.mode` | `local`, `composite`, `replicated`, `remote` |
| Mutable store | `mutable_store.mode` | `local`, `remote` |
| Lock store | `lock_store.mode` | `local`, `none` |
| Topology | `topology.provider` | `none`, `fixed`, `rotating_id_fixed`, `composite` |
| Notification | `notification.mode` | `local` |

When a selector names a plugin rather than a built-in, the server hands that plugin its `[plugins.<name>]` table as raw configuration and lets the plugin parse it. The field names and defaults of `[plugins.<name>]` are therefore owned by the plugin — and by the binary that compiles it in — not by `loreserver`. If no plugin of that name is registered, startup fails with `PluginNotFound`; a malformed plugin table fails with `PluginConfigError`; and a plugin that starts but cannot reach its backend fails with `PluginInitError`.

### Reference plugins

- **`lore-aws`** backs the immutable store with Amazon S3 and DynamoDB, and the mutable and lock stores with DynamoDB. Each client takes its region from its region setting, `AWS_REGION` or `AWS_DEFAULT_REGION`, and otherwise from the EC2 instance metadata service, unless `AWS_EC2_METADATA_DISABLED` is `true`. A store that finds no region fails to start.
- **`lore-hashicorp`** provides a Consul topology that discovers peers from a service catalog. It only *reads* the catalog — each server must be registered in Consul externally (by your orchestrator or a Consul agent) — returns only passing or healthy nodes, and re-polls on a fixed interval. It leaves this server out of the peers it discovers by [`[topology] self_address`](#this-servers-address), which it requires.

### Store credentials

By default, every AWS store client uses the server's default AWS credentials. You can select static credentials for an individual client by naming a profile from `~/.aws/credentials` (or the file `AWS_SHARED_CREDENTIALS_FILE` names). Secret keys don't go in the server config.

#### Separate credentials for object storage

To store fragments in an S3-compatible service with its own keys while DynamoDB uses an AWS IAM role, add a profile to `~/.aws/credentials`:

```ini
[object-storage]
aws_access_key_id = <access-key-id>
aws_secret_access_key = <secret-access-key>
```

Select that profile on the immutable store's S3 client:

```toml
[plugins.aws.immutable_store]
s3_endpoint_url = "https://s3.example.com"
s3_region = "us-east-1"
s3_profile = "object-storage"
```

The S3 client signs requests with `[object-storage]`. Every DynamoDB client leaves `dynamodb_profile` unset and continues using the server's default credential chain. To read profiles from a different file, set `AWS_SHARED_CREDENTIALS_FILE` in the server environment.

#### Available profile settings

| Setting | Table | Applies to |
| --- | --- | --- |
| `s3_profile` | `[plugins.aws.immutable_store]` | S3 object storage |
| `dynamodb_profile` | `[plugins.aws.immutable_store]` | Fragment index and state tables |
| `dynamodb_profile` | `[plugins.aws.mutable_store]` | Mutable store table |
| `dynamodb_profile` | `[plugins.aws.lock_store]` | Lock and causal lock tables |

Setting `dynamodb_profile` in `[plugins.aws]` applies that profile to every DynamoDB store unless a store's own table overrides it.

#### Credential resolution

When a client has a profile setting, it uses only that profile's static keys from the shared credentials file. If the file is unreadable, the profile is missing, or either key is empty, the store fails to start instead of falling back to another identity.

When a client has no profile setting, Lore tries these sources in order:

1. `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`.
2. Container credentials (ECS and EKS Pod Identity).
3. Web identity (`AWS_WEB_IDENTITY_TOKEN_FILE` with `AWS_ROLE_ARN`, as EKS IRSA sets them).
4. The EC2 instance metadata service.
5. Static keys from the shared credentials file for the profile `AWS_PROFILE` names (`default` when unset).

Lore doesn't read `~/.aws/config` or resolve profiles through `role_arn`, SSO, or `credential_process`.

## Hook system config

Hooks run custom logic at points in the server lifecycle. Each hook is configured in its own `[hooks.<name>]` table. Every hook table has an `enabled` flag (default `false`) plus fields specific to that hook.

Hooks fire at these points:

- **`BranchPush`** — a push to a branch.
- **`BranchCreate`** — the creation of a branch.
- **`BranchDelete`** — the deletion of a branch.
- **`RepositoryCreate`** — the creation of a repository.
- **`Obliterate`** — the obliteration of content.
- **`Lock`** — an acquisition that grants a branch new locks, through either lock service. Post-handlers only. See [Lock hook point](#lock-hook-point).
- **`StorageUsage`** — a report of one user's storage traffic in one repository. Post-handlers only. See [StorageUsage hook point](#storageusage-hook-point).

A hook's pre-handler runs before the operation, and the operation waits for it. A pre-handler still running after 1 second, or after the timeout the hook sets for itself, is cancelled and the operation fails with `UNAVAILABLE`, so the client can retry. A hook's post-handler runs after the operation succeeds, in its own task: the client doesn't wait for it, and its result doesn't reach the client. At `Lock`, it also runs for an acquisition that fails after it took new locks (see [Lock hook point](#lock-hook-point)). On the v1 `BranchPush`, `BranchCreate`, and `BranchDelete` RPCs, a hook sees the branch name and whether the caller is a service account.

Every hook context carries the client's user agent, the name and version the client sends, exactly as the client sent it, when it is 1 to 256 bytes of printable ASCII. Any other value is treated as absent and never fails a request. On a `lore-storage/0.4` connection, over QUIC or a [container socket](#container-sockets), the user agent comes from the client's `ClientIdentify` message, and a later one replaces it. On gRPC it comes from the request's `user-agent` header, which the server reads only when a hook is registered for the request's hook point, or when it forwards a `BranchCreate`, `BranchDelete`, `RepositoryCreate` or `Lock` request to a peer. A forwarded request carries the client's user agent to the peer in its `on-behalf-of-user-agent` header, so the peer's hooks see the user agent the client sent, never the forwarding server's own. A request forwarded by a peer running an earlier release reaches the hooks without a user agent. The client chooses the value, so a hook can read it as the client's claim but not as an identity. Metric labels keep their normalized user agent.

The post-handler of a `BranchPush` also sees what the push changed: the `previous_latest` and `new_latest` metadata keys hold the hash of the branch's latest revision before and after the push. The previous latest is all zeros for a push that created the branch. The new latest is the pushed revision after a plain push, and the merge revision after a fast-forward merge, so it differs from the context's revision when the server merged the push, or wrote the pushed revision again with a corrected revision number.

#### Lock hook point

`Lock` post-handlers run once per acquisition for each branch it newly granted locks. They run on the server whose lock store acquired the locks. An acquisition is one of:

- A successful `Lock` or `AdminLock` call on the original lock service.
- A lock transaction on the [causal lock service](#causal-lock-service): an `Acquire` stream that confirms. `lore lock acquire` runs one for each repository that owns a file it locks, and several for a repository where it locks more than `max_acquire_entries` files.

Locks the branch already held don't count, and neither do locks a transaction moved from another branch (`lore lock acquire --from`). An acquisition that grants no new locks runs no hook, and neither does a stream that ends without confirming. Renewing or releasing a lock runs none, by force included, nor does a lock whose lease runs out.

A transaction's confirm can fail part way, when the lock store fails after it took some of the locks. The call fails, and the branch keeps those locks, so the hook runs for the new ones among them. When the server can't read which new locks the transaction took, it runs no hook.

The context's user is the user the locks are held for. The context carries the repository, the holder branch, the user agent, the correlation ID, and the metadata keys below. The repository is the one the request names. Through the causal lock service, a client asks the repository that owns a file for its lock, also where it reaches the file through a link, so the context names that repository and its branch.

| Key | Value |
| --- | --- |
| `lock_count` | The number of locks newly granted, in decimal. |
| `caller` | The user ID of the caller who made the request, as `{user}` renders a caller. It differs from the user when an administrator locks on behalf of another user, with `AdminLock` or with `lore lock acquire --owner`. |

The context carries no lock keys or paths, and no revision.

#### StorageUsage hook point

`StorageUsage` post-handlers receive the storage traffic of a *usage window*: one authorization on a `lore-storage/0.4` connection, from its `Authorize` to the one that stops it or to the end of the connection, or one `lore.storage.v1` streaming call (`Get`, `GetResolved`, `Put`, `PutResolved`, or `Copy`). A window reports the totals it counted since its previous report once every [`server.storage_usage_report_interval_seconds`](#server-and-endpoint-settings), an hour by default, while it stays open, and once more after it ends and all its operations have finished. It sends no report that would count nothing, so a hook sums the reports of a user and repository to get their totals. The context carries the window's repository, user, correlation ID and user agent, the user agent the connection held when the window started, and no branch or revision. While no hook is registered for `StorageUsage`, the server keeps no totals.

Each total is a metadata key holding a decimal number, and counts successful operations only. A leaf fragment is one without the `PayloadFragmented` flag, so its payload is data rather than a list of other fragments.

| Key | Value |
| --- | --- |
| `storage_protocol` | `lore-storage/0.4` for an authorization on a QUIC or container socket connection, `lore.storage.v1` for a gRPC streaming call. |
| `get_count` | Fragments served by a get or a resolved get. A get of a fragment's metadata alone counts nothing. |
| `get_payload_bytes` | The payload size of each fragment served: the bytes the server sent the client. |
| `get_leaf_content_bytes` | The content size of each leaf fragment served. |
| `put_count` | Fragments stored by a put or a resolved put. |
| `put_payload_bytes` | The payload size of each put: the bytes the client sent. |
| `put_leaf_content_bytes` | The content size of each leaf fragment put. |
| `leaf_put_count` | Leaf fragments put. |
| `copy_count` | Fragments copied. A copy adds to no byte total. |

Content bytes count leaves only, because a fragment list's content size spans all the content below it. Replication between servers, the `urc/0.2` QUIC protocol, and the `urc.rpc` storage service report no storage usage. A server that stops abruptly loses what each open window counted since its last report.

A hook can veto an operation by returning an error, log or audit it, or trigger an external notification. The example below sketches a compliance hook that denies pushes to protected branch patterns and posts to a webhook on failure. It is illustrative — `deny_patterns`, `allowed_users`, and `webhook_url` are fields a *custom* compliance hook would define; the stock `loreserver` ships no such hook (see note below):

```toml
# Illustrative only — requires a custom "compliance" hook compiled in.
[hooks.compliance]
enabled = true
deny_patterns = ["^release/.*$", "^protected/.*$"]
allowed_users = ["admin", "release-bot"]
webhook_url = "https://compliance.example.com/notify"
```

| Field | Description |
| --- | --- |
| `enabled` | Whether the hook is active. Defaults to `false`. |
| Hook-specific fields | Each hook defines its own fields — for example `deny_patterns`, `allowed_users`, and `webhook_url` for a compliance hook, or per-event webhook URLs for a notification hook. |

> [!NOTE]
> The stock `loreserver` binary registers one hook, [`command`](#command-hook). Other hooks must be compiled into the binary. A `[hooks.<name>]` table is matched by name against hooks compiled into the binary: a *disabled* table for an unknown hook is ignored, but an **enabled** table naming a hook that isn't compiled in aborts server startup. Custom hooks implement the `Hook` and `HookFactory` traits in Rust and are wired in by `build.rs` at compile time (the registry is populated at startup).

<!-- -->

> [!IMPORTANT]
> Set a hook's fields in a settings file. An environment variable's value reaches the hook as text: the server reads a hook's `enabled` flag only as a Boolean, so `LORE__HOOKS__COMMAND__ENABLED=true` leaves the hook disabled, and a number field such as `LORE__HOOKS__COMMAND__MAX_CONCURRENT=8` stops server startup.

### Command hook

The `command` hook runs an external program at the hook points you choose, with the operation's inputs as the program's arguments. It's configured in `[hooks.command]`, and each program it runs in a `[[hooks.command.run]]` entry. While the table is absent or disabled, the hook isn't created, its settings aren't checked, and no hook point runs anything for it.

To set it up step by step, see [Run a program at Lore Server hook points](../how-to/run-a-program-at-lore-server-hook-points.md).

#### Command hook settings

`[hooks.command]`:

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `enabled` | Boolean | `false` | Whether the hook is active. |
| `max_concurrent` | integer, `1` to `1024` | `32` | Programs running at once, across every entry, pre-handlers and post-handlers together. See [Command hook timeouts and concurrency](#command-hook-timeouts-and-concurrency). |
| `run` | array of tables | none | The programs to run, one `[[hooks.command.run]]` table each. Required, with at least one entry. |

`[[hooks.command.run]]`:

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `hook_points` | array of strings | none | The hook points the entry runs at, by the names in [Hook system config](#hook-system-config): `BranchPush`, `BranchCreate`, `BranchDelete`, `RepositoryCreate`, `Obliterate`, `Lock`, `StorageUsage`. Required, with at least one name. |
| `handler` | string | none | `"pre"` to run before the operation and decide whether it proceeds, or `"post"` to run after it succeeds. Required. |
| `program` | string | none | Absolute path of the program to run. Required. |
| `args` | array of strings | `[]` | The program's arguments, one string each, with [placeholders](#command-hook-placeholders). |
| `timeout_ms` | integer, `1` to `30000` | `5000` | Milliseconds the run may take, waiting for a free slot included. |
| `refuse_status` | string | `"PERMISSION_DENIED"` | The gRPC status the client receives when the program refuses the operation: `PERMISSION_DENIED`, `FAILED_PRECONDITION`, `RESOURCE_EXHAUSTED`, `INVALID_ARGUMENT`, `ABORTED`, `INTERNAL`, or `UNAVAILABLE`. Pre entries only. `lore` retries a `RESOURCE_EXHAUSTED` refusal for several minutes, and reads `UNAVAILABLE` as a lost connection: it reconnects and retries a few times, then reports `Disconnected from server` without the program's output. Each retry runs the program again. |

An enabled table that breaks one of these rules stops server startup with a configuration error:

- A field the hook doesn't define, in either table.
- A value outside its range, or a missing required field.
- An unknown hook point name, an entry that names a hook point twice, or an unknown status name.
- `refuse_status` on a `post` entry.
- A `pre` entry that names `Lock` or `StorageUsage`, which run no pre-handler.
- Two entries with the same hook point and handler.
- A `program` path that isn't absolute, doesn't exist, or isn't a file. On Linux and macOS, also one the server's user can't execute. On Windows, also a `.bat` or `.cmd` file, in any letter case and with any trailing dots or spaces in its name, because Windows runs those through `cmd.exe`, which parses the arguments again.
- An unknown placeholder, an empty metadata key, or an unmatched brace in `args`.
- A NUL byte in `program` or in an argument of `args`.

Each hook point runs at most one pre entry and one post entry. The server calls the hook's pre-handler and post-handler at every point that has an entry of either kind, and a handler without an entry at that point does nothing.

#### Command hook placeholders

A placeholder in an argument is replaced by an input of the operation. An argument can hold text and several placeholders, such as `branch={metadata:branch_name}`. Write `{{` and `}}` for literal braces. An input the operation doesn't provide renders as an empty string, and the argument stays in its place.

| Placeholder | Renders as | Empty at |
| --- | --- | --- |
| `{hook_point}` | The hook point's name, such as `BranchPush`. | Never |
| `{correlation_id}` | The correlation ID the client sent with the request. | A request without one |
| `{repository}` | The repository ID, in lowercase hexadecimal. | Never |
| `{user}` | The caller's identity from its token, or `<unknown>` for a caller without a token. A server without `[server.auth]` or `server.trust_unsigned_identity` reads no token. At `Lock`, the user the locks are held for. At `StorageUsage`, the user of the usage window. | Never |
| `{user_agent}` | The user agent the client sent, as described in [Hook system config](#hook-system-config). | A client that sent no valid user agent, and a request forwarded from a peer running an earlier release |
| `{branch}` | The branch ID, in lowercase hexadecimal. At `Lock`, the branch that holds the locks. | `RepositoryCreate`, `Obliterate`, `StorageUsage` |
| `{revision}` | The hash signature of the revision the push request names, in lowercase hexadecimal. | Every point but `BranchPush` |
| `{revision_number}` | The revision number of the branch's latest revision after the push, in decimal. | Every point but `BranchPush`, and a `BranchPush` pre-handler |
| `{metadata:<key>}` | The value of the context metadata key `<key>`. | A key the operation doesn't set |

The server sets these metadata keys:

| Key | Set at | Value |
| --- | --- | --- |
| `branch_name` | `BranchPush`, `BranchCreate`, and `BranchDelete` on the v1 RPCs (`lore.revision.v1.RevisionService`) | The branch's name: the name requested at `BranchCreate`, the name before deletion at `BranchDelete`, and the name in the branch's metadata at `BranchPush`. |
| `is_service_account` | The same v1 RPCs | `true` when the caller's token marks it as a service account, `false` otherwise. |
| `client_ip` | `BranchPush`, on both the v1 and the `urc.rpc` RPCs | The last address in the request's `x-forwarded-for` header when it parses as an IP address, or else the address of the connection. Unset when neither is known. |
| `previous_latest` | `BranchPush` post-handler, on both the v1 and the `urc.rpc` RPCs | The hash signature of the branch's latest revision before the push, in lowercase hexadecimal, all zeros when the push created the branch. |
| `new_latest` | The same post-handlers | The hash signature of the branch's latest revision after the push, in lowercase hexadecimal. |
| `lock_count`, `caller` | `Lock` | See [Lock hook point](#lock-hook-point). |
| `storage_protocol`, `get_count`, `get_payload_bytes`, `get_leaf_content_bytes`, `put_count`, `put_payload_bytes`, `put_leaf_content_bytes`, `leaf_put_count`, `copy_count` | `StorageUsage` | See [StorageUsage hook point](#storageusage-hook-point). |

The `urc.rpc` RPCs set no `branch_name` or `is_service_account`, so an entry that relies on them sees empty arguments for clients that call those RPCs.

When the server merges the pushed revision (`lore push --fast-forward-merge`) or writes it again, the branch's latest revision after the push has another hash signature than `{revision}`: `{metadata:new_latest}`. `{revision_number}` is the number of that latest revision.

#### Command hook program execution

The server starts `program` directly, without a shell, so it doesn't expand variables, wildcards, or quotes. Each string in `args` reaches the program as exactly one argument, empty strings included. An argument that renders with a NUL byte fails the run.

The program inherits the server's environment, every variable included, and reads its standard input from the null device.

The server keeps the first 1 KiB of a pre-handler's standard output and discards the rest, reading it to the end so the program never blocks on a full pipe. A post-handler's standard output goes to the null device. From either handler, the server keeps the first 1 KiB of standard error and logs it on any refusal, failure, or timeout. Standard error never reaches the client.

#### Command hook results

A pre-handler's program decides with its exit status:

| Outcome | What the client receives | `result` label |
| --- | --- | --- |
| Exit status `0` | The operation proceeds. | `allowed` |
| Any other exit status | The entry's `refuse_status`, with the program's standard output as the message: its first 1 KiB, as UTF-8 with invalid bytes replaced, without surrounding whitespace. With no output, a fixed message that names `hooks.command` and the exit status. | `refused` |
| Ended by a signal, not started, or an argument that renders with a NUL byte | `INTERNAL` | `failed` |
| Still running at `timeout_ms` | `UNAVAILABLE`, so the client can retry | `timeout` |

The hook fails closed: no setting makes an operation proceed when its pre-handler's program fails or times out. Any exit status other than `0` refuses, including one the program returns when it can't do its own work, such as the status `1` of a Python script that stops on an uncaught exception.

A post-handler runs the same way and is counted under the same labels. Its failures, refusals, and timeouts are logged, and nothing reaches the client.

#### Command hook timeouts and concurrency

`timeout_ms` bounds each run: waiting for a free slot, starting the program, and its run until it exits and its output ends. The hook's own pre-handler timeout is the longest `timeout_ms` of its pre entries plus 100 milliseconds, so the 1-second default doesn't apply to it, and each run ends at its own `timeout_ms`.

A post entry's `timeout_ms` can't outlast the server's 30-second limit on a post-handler. With the maximum of `30000`, the server can stop the post-handler before the hook counts and logs the run. The program is killed either way.

On Linux and macOS, the program starts as the leader of its own process group. When a run hasn't ended at its timeout, because the program is still running or a process it started still holds its output open, or when the server stops waiting for it, the server sends `SIGKILL` to the whole group, so the processes the program started in its group stop with it. A process that moves itself to another process group or session isn't stopped.

On Windows, only the program itself is stopped. Processes it started keep running.

`max_concurrent` limits the programs running at once across every entry. A run at the limit waits for a free slot within its own `timeout_ms`, and a pre-handler that times out waiting refuses with `UNAVAILABLE`. Post-handlers take slots too, so many post-handler runs at once can delay pre-handlers.

#### Command hook metrics and logs

The counter `lore.hooks.command.runs` counts each run, with the labels:

- **`hook_point`:** The hook point's name.
- **`handler`:** `pre` or `post`.
- **`result`:** `allowed`, `refused`, `failed`, or `timeout`, as in [Command hook results](#command-hook-results).

Each refusal, failure, and timeout is logged at `warn` with `correlation_id`, `hook_point`, `handler`, `program`, `result`, `exit_status` (the exit code), `signal` (on Unix, the signal that ended the program), `duration_ms`, and the excerpt of standard error read until the run ended. Each successful run is logged at `debug`. The arguments are never logged.

#### Client-controlled values

Clients choose some of the values the placeholders render: the branch name, the correlation ID, the user agent, the `x-forwarded-for` header behind `client_ip` unless a proxy in front of the server sets it, and, with [`server.trust_unsigned_identity`](#unsigned-identity), the user.

> [!WARNING]
> A value that starts with `-` can read as an option to the program. Put such values inside a `name=value` argument, such as `branch={metadata:branch_name}`, or after `--` for a program that ends its options there. When `program` is a script, quote its arguments wherever it uses them, so a shell in the script doesn't parse them. On Windows, don't run a batch file through `cmd.exe` as `program`: `cmd.exe` parses the values again as commands.

Other users of the host can read a program's arguments in the process list, and the program reads every variable in the server's environment. Keep secrets out of `args`: put them in a file only the server's user can read, and have the program read them from it.

#### Command hook example

These entries protect branches and keep an audit log of branch creation, with two Python 3 scripts that the server runs directly. Each script starts with a `#!/usr/bin/env python3` line, is executable by the server's user, and splits each argument at its first `=`, so a value that starts with `-` or holds `=` stays a value.

- `protect-branches.py` refuses a push to `main` or a `release/*` branch, and the creation or deletion of such a branch, by a user who isn't on its list of allowed users. The entry runs it at `BranchCreate` as well as `BranchPush`, because a client can create a branch at a revision the server already holds, which needs no push. It prints the reason, which becomes the refusal message, and exits with status `1`. It also refuses a request whose branch name is empty, as from a client that sends the `urc.rpc` requests, so the protection fails closed. Otherwise it exits with status `0`.
- `audit-branch-create.py` appends one line to the file its `log=` argument names for each branch created: the UTC time, the user, the repository ID, the branch name and the branch ID.

The scripts, and the steps to run them, are in [Run a program at Lore Server hook points](../how-to/run-a-program-at-lore-server-hook-points.md).

```toml
[hooks.command]
enabled = true

# Refuse a push to a protected branch, or its creation or deletion, by a user
# who isn't on the script's list.
[[hooks.command.run]]
hook_points = ["BranchPush", "BranchCreate", "BranchDelete"]
handler = "pre"
program = "/opt/lore/hooks/protect-branches.py"
args = ["branch={metadata:branch_name}", "user={user}"]
timeout_ms = 5000

# Record each branch created. The client doesn't wait for it.
[[hooks.command.run]]
hook_points = ["BranchCreate"]
handler = "post"
program = "/opt/lore/hooks/audit-branch-create.py"
args = [
    "log=/var/log/lore/branches-created.log",
    "user={user}",
    "repository={repository}",
    "branch={metadata:branch_name}",
    "branch_id={branch}",
]
```

`{user}` names the caller only on a server that verifies tokens with [`[server.auth]`](#authentication). Without it, every caller is `<unknown>`, or the identity an unsigned token claims with [`server.trust_unsigned_identity`](#unsigned-identity), so a list of allowed users can't tell callers apart.

On Windows, the server can't start a script file as `program`. Set `program` to the Python interpreter, and pass the script's path as the first string in `args`. TOML reads a backslash as itself only in a literal string, in single quotes:

```toml
program = 'C:\Program Files\Python313\python.exe'
args = ['C:\lore\hooks\protect-branches.py', "branch={metadata:branch_name}", "user={user}"]
```

## Telemetry settings

`[telemetry.logger]` configures log output. `[telemetry.exporter]` configures the OpenTelemetry (OTLP) exporter. `[telemetry.metrics]` and `[telemetry.traces]` tune metric collection intervals and trace sampling.

| Field | Default | Description |
| --- | --- | --- |
| `telemetry.logger.format` | `json` (shipped default) | Log line format. One of `ansi`, `json`, or `text`. |
| `telemetry.logger.output` | `stdout` | Log destination. One of `stdout`, `stderr`, or a `{ file = "<path>" }` table. |
| `telemetry.logger.enable_otlp` | `false` | Forward logs over OTLP in addition to the local output. |
| `telemetry.exporter.endpoint` | none | OTLP collector endpoint, for example `http://collector:4317`. |
| `telemetry.exporter.queue_size` | none | Export queue size. |
| `telemetry.exporter.timeout` | none | Export timeout in milliseconds. |
| `telemetry.additional_labels` | none | Extra key-value labels attached to exported telemetry. |

> [!NOTE]
> `[telemetry.exporter]` is optional as a whole, but when the table is present all three fields (`endpoint`, `queue_size`, `timeout`) are required — they have no individual defaults. Logs, metrics, and traces are exported over OTLP only when `[telemetry.exporter]` is configured; `telemetry.logger.enable_otlp` forwards logs only in that case.

### Metrics and traces

`[telemetry.metrics]` and `[telemetry.traces]` ship in `default.toml` with the defaults below.

`[telemetry.metrics]`:

| Field | Default | Description |
| --- | --- | --- |
| `export_interval_millis` | `30000` | Interval in milliseconds between samples of the async (Tokio) runtime metrics. |
| `sample_interval_millis` | `10000` | Interval in milliseconds at which the OTLP reader exports metrics to the collector; also paces local-store memory-stats reporting. |

`[telemetry.traces]`:

| Field | Default | Description |
| --- | --- | --- |
| `sample_rate` | `0.05` | Fraction of traces sampled. |
| `sample_rate_low_tier` | `0.001` | Sampling fraction applied to low-tier (high-volume) traces. |
| `service_name` | none | Service name reported on exported traces. Falls back to `lore` when unset. |

> [!NOTE]
> Both sample rates must fall within `[0.0, 1.0]` inclusive, or the server refuses to start with a configuration error.

## Notification settings

`[notification]` selects the notification backend.

| Field | Default | Description |
| --- | --- | --- |
| `notification.mode` | `local` | Notification backend. `local` uses in-process broadcast channels, so each server announces only to its own subscribers: servers that share their stores need a notification plugin for every announcement to reach the subscribers of each. Any other value names a notification plugin. |

## Examples

### Run with zero config

```bash
loreserver
```

Starts a single-node server from the built-in defaults: an ephemeral self-signed certificate, a store under `<temp>/lore-server`, and the presigned URL feature disabled. Everything is local — the certificate is regenerated on each start, and the store lives in the OS temp directory, which a reboot can clear. For trying Lore out, not for keeping data.

### Persistent single-node server with a local overlay

Create a config directory with a `local.toml` that pins the stores to a fixed path and references real certificates:

```toml
# ./config/local.toml
[server.quic.certificate]
cert_file = "./cert.pem"
pkey_file = "./key.pem"

[immutable_store.local]
path = "/var/lib/lore/store"
flush_delay_seconds = 10

[mutable_store.local]
path = "/var/lib/lore/store"
flush_delay_seconds = 10

[topology]
provider = "none"
```

```bash
loreserver --config ./config
```

The `local.toml` overlay overrides the defaults, so the stores persist at `/var/lib/lore/store` across restarts.

### Select a non-default environment

```bash
loreserver --config /etc/lore/config --env dev
```

Layers `/etc/lore/config/dev.toml` over the built-in defaults, then `/etc/lore/config/local.toml`. A missing `dev.toml` is skipped, so this is safe even when only `local.toml` exists. The same selection works through environment variables: `LORE_ENV=dev LORE_CONFIG_PATH=/etc/lore/config loreserver`.

## See also

- [Deploy a local Lore Server](../how-to/deploy-local-lore-server.md) — stand up a persistent single-host server step by step.
- [Run a program at Lore Server hook points](../how-to/run-a-program-at-lore-server-hook-points.md) — set up the `command` hook to protect branches with a Python script, to log each branch created, and to notify a service of each push with `curl`.
- [Lore CLI configuration reference](lore-cli-config.md) — the client-side `config.toml` and `cli.toml`, distinct from the server settings on this page.
- [Quickstart](../tutorials/quickstart.md) — clone, stage, commit, and push your first revision.
