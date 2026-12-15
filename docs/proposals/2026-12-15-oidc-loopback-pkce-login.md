---
lep: 2026-12-15-oidc-loopback-pkce-login
title: OIDC interactive login with Authorization Code Flow, PKCE, and loopback redirect
authors:
  - Hannes Muurinen
status: Accepted
created: 2026-12-15
updated: 2026-12-15
---

# OIDC interactive login with Authorization Code Flow, PKCE, and loopback redirect

## Summary

Lore's OpenID Connect interactive login uses only the OAuth 2.0 Device Authorization Grant ([RFC 8628](https://www.rfc-editor.org/rfc/rfc8628)), even when the Lore CLI and the authorizing browser run on the same workstation. This proposal makes the OAuth 2.0 Authorization Code Flow with PKCE (`S256`, [RFC 7636](https://www.rfc-editor.org/rfc/rfc7636)) and a loopback interface redirect ([RFC 8252 §7.3](https://www.rfc-editor.org/rfc/rfc8252#section-7.3)) the default interactive OIDC login flow. The Lore CLI keeps the Device Authorization Grant for `--no-browser` logins in headless and remote environments, and Lore Server gains a configuration setting so deployments whose provider can't support dynamic loopback redirects can force the device grant.

## Motivation

Today, interactive OIDC login (`lore auth login`) always runs the Device Authorization Grant ([`lore-transport/src/auth/oidc/device.rs`](../../lore-transport/src/auth/oidc/device.rs), [`lore-transport/src/auth/oidc/mod.rs`](../../lore-transport/src/auth/oidc/mod.rs#L308-L327)). That choice covered both local and headless environments with one grant in [LEP 2026-08-20](2026-08-20-oidc-oauth2-authentication.md), but it carries three problems for everyday workstation logins:

- **Phishing exposure requires extra consent friction.** In the device authorization grant, the CLI process that starts a login has no cryptographic or network binding to the browser that approves it. An attacker can start a CLI login on another machine and send the `verification_uri_complete` URL to a victim in a phishing message ([RFC 8628 §5.4](https://www.rfc-editor.org/rfc/rfc8628#section-5.4)). To counter this, identity providers show an explicit user-code confirmation or Allow/Cancel consent page on every login, and Lore must print the user code even when it opens the browser ([`lore-revision/src/auth/login.rs`](../../lore-revision/src/auth/login.rs#L389-L398)). That extra step is necessary when the browser and CLI sit on different machines, but avoidable when both run on the same host.
- **Polling adds latency and repeated requests.** After opening the browser, the client polls the provider's token endpoint on a fixed interval — 5 seconds by default ([`DEFAULT_INTERVAL`](../../lore-transport/src/auth/oidc/device.rs#L28)) — until the user finishes signing in. The user waits up to a full polling interval after approving the login, and the provider handles repeated `authorization_pending` requests for every login.
- **Standard native-app guidance favors Authorization Code Flow with PKCE.** [RFC 8252](https://www.rfc-editor.org/rfc/rfc8252) recommends Authorization Code Flow with PKCE and a loopback redirect for native and CLI clients running alongside a local browser. Some organizations disable or restrict the device grant because of its phishing surface, while remote and headless environments (SSH sessions, VMs, containers, sandboxes) still require the device grant because no local browser can reach the CLI's loopback address.

## Goals / Non-Goals

### Goals

1. **G1 — Loopback PKCE by default for local browser login.** Use Authorization Code Flow with PKCE (`S256`, [RFC 7636](https://www.rfc-editor.org/rfc/rfc7636)) and an ephemeral-port loopback redirect ([RFC 8252 §7.3](https://www.rfc-editor.org/rfc/rfc8252#section-7.3)) as the default interactive OIDC login flow when `--no-browser` is absent.
2. **G2 — Preserve device grant for `--no-browser` logins.** Keep the Device Authorization Grant ([RFC 8628](https://www.rfc-editor.org/rfc/rfc8628)) for `lore auth login --no-browser` (and `no_browser` in `lore-capi`) so SSH, VM, container, and sandbox logins continue to work.
3. **G3 — Server-side fallback configuration.** Provide a `[server.auth.oidc]` setting so an operator can force the device grant for all interactive OIDC logins when their provider or rollout state can't serve dynamic-port loopback redirects.
4. **G4 — Verified support across `contrib/oidc/` providers.** Ensure the redirect URI format, PKCE method, and configuration work with the open-source OIDC providers in [`contrib/oidc/`](../../contrib/oidc/README.md) (Keycloak, authentik, ZITADEL, and Dex), accounting for any provider-specific limitations.
5. **G5 — Preserve Lore's token and transport security invariants.** Keep OIDC discovery validation, the anti-exfiltration domain check, encrypted token storage, and refresh-token handling unchanged.

### Non-Goals

- **Changing the legacy `UrcAuthApi` gRPC login flow.** Lore is retiring the custom gRPC auth path under [LEP 2026-08-20](2026-08-20-oidc-oauth2-authentication.md); this proposal applies only to the OIDC authentication path.
- **Private-use URI schemes ([RFC 8252 §7.1](https://www.rfc-editor.org/rfc/rfc8252#section-7.1)).** Registering a custom OS URI scheme (such as `lore-auth://`) requires installer-managed OS registration that a standalone CLI binary doesn't assume.
- **Per-installation device trust or CLI-browser pairing UUIDs.** Persisting a per-installation identifier server-side so an issuer can recognize trusted CLI and browser pairs is a separate design with its own privacy and storage model.
- **Non-interactive grants or sender-constrained tokens.** Client credentials (`--client-id`), token exchange (`--token-type` / `--token`), DPoP, and mTLS token binding are out of scope.

## Proposed Design

### Interactive flow selection

When an interactive login runs on the OIDC path (`lore auth login` or `lore_auth_login_interactive`), the client selects between Authorization Code Flow with PKCE and Device Authorization Grant using these rules in order (G1, G2, G3):

1. **Explicit `--no-browser`:** Always use the Device Authorization Grant. If the provider's discovery document advertises no `device_authorization_endpoint`, fail with `NotSupported`.
2. **Server forces device grant:** If the server's advertised OIDC configuration sets `login_flow = "device_code"`, use the Device Authorization Grant even without `--no-browser`.
3. **Loopback PKCE available:** Otherwise (`login_flow = "auto"`, the default), inspect the provider's OIDC discovery document (`<issuer>/.well-known/openid-configuration`). If it advertises `authorization_endpoint` and lists `"S256"` in `code_challenge_methods_supported` ([RFC 8414 §2](https://www.rfc-editor.org/rfc/rfc8414#section-2)), use Authorization Code Flow with PKCE (`S256`) and loopback redirect.
4. **Discovery fallback:** If `authorization_endpoint` is absent, or `code_challenge_methods_supported` is omitted or excludes `"S256"` (per [RFC 8414 §2](https://www.rfc-editor.org/rfc/rfc8414#section-2), omitting the field means the server doesn't support PKCE), fall back to the Device Authorization Grant when the provider advertises `device_authorization_endpoint`. Otherwise fail with `NotSupported`. The client never downgrades PKCE to `plain`.

This updates the P2 capability profile from [LEP 2026-08-20](2026-08-20-oidc-oauth2-authentication.md): an OIDC provider supporting local browser logins offers Authorization Code Flow with PKCE (`S256`) and dynamic-port loopback redirect URIs; supporting `--no-browser` logins (or `login_flow = "device_code"`) also requires the Device Authorization Grant.

### Authorization Code Flow with PKCE and loopback redirect

```mermaid
sequenceDiagram
    autonumber
    participant C as Lore CLI
    participant L as Local loopback listener (127.0.0.1:ephemeral)
    participant B as System browser
    participant P as OIDC provider

    C->>L: Bind 127.0.0.1:0
    C->>C: Generate PKCE code_verifier, S256 code_challenge, and state
    C->>B: Open authorization_endpoint with redirect_uri, code_challenge, state
    B->>P: User authenticates at provider
    P-->>B: 302 redirect to http://127.0.0.1:<port>/callback?code=...&state=...
    B->>L: GET /callback?code=...&state=...
    L-->>C: Deliver code after verifying state
    C->>P: POST token_endpoint (authorization_code, code, redirect_uri, code_verifier)
    P-->>C: Access token (+ refresh token)
    L-->>B: 200 HTML completion page (close tab) and shut down listener
```

The flow guarantees the following properties (G1, G5):

- **Loopback listener and redirect URI.** The client binds a temporary HTTP/1.1 listener to the IPv4 loopback literal `127.0.0.1` on an OS-assigned ephemeral port (`127.0.0.1:0`), using the fixed path `/callback`. The redirect URI sent to the provider is `http://127.0.0.1:<port>/callback`. Using the literal `127.0.0.1` follows [RFC 8252 §8.3](https://www.rfc-editor.org/rfc/rfc8252#section-8.3), which advises against `localhost` to avoid DNS resolution issues, `/etc/hosts` overrides, and IPv4/IPv6 dual-stack mismatches. Fixing the path to `/callback` matches providers that enforce exact path comparison while permitting any ephemeral port.
- **PKCE (`S256`).** For each login attempt, the client generates a fresh cryptographically random `code_verifier` (at least 32 random bytes, base64url-encoded without padding, per [RFC 7636 §4.1](https://www.rfc-editor.org/rfc/rfc7636#section-4.1)) and derives `code_challenge = BASE64URL(SHA256(ASCII(code_verifier)))` with `code_challenge_method=S256`.
- **CSRF protection (`state`).** For each login attempt, the client generates a fresh cryptographically random `state` value ([RFC 6749 §10.12](https://www.rfc-editor.org/rfc/rfc6749#section-10.12)) and checks it in constant time when a callback arrives. A request with a missing or mismatched `state` receives an HTTP 400 response and leaves the listener running, so a stray or forged local request can't abort an active login.
- **Authorization request, scopes, and browser launch.** The client validates `authorization_endpoint` under the same URL policy discovery already applies to `token_endpoint` and `jwks_uri`: `https` only, or loopback `http` only when the issuer itself is loopback `http` ([`lore-transport/src/auth/oidc/discovery.rs`](../../lore-transport/src/auth/oidc/discovery.rs#L301-L322)). The request carries `response_type=code`, `client_id`, `redirect_uri`, `scope` (the server's advertised `scopes` plus `offline_access`, matching [`device::scope`](../../lore-transport/src/auth/oidc/device.rs#L42-L48)), `state`, `code_challenge`, and `code_challenge_method=S256`. If launching the system browser fails (matching [`lore-revision/src/auth/login.rs`](../../lore-revision/src/auth/login.rs#L386-L388)), the client closes the listener immediately and fails the login with an error advising `--no-browser`, rather than waiting for the timeout.
- **Callback validation and browser response.** The listener accepts only `GET` requests to `/callback`, caps the request line and headers in size and read time, and ignores favicon or unrelated requests with HTTP 404. On a valid callback with matching `state`:
  - If the provider's discovery document sets `authorization_response_iss_parameter_supported: true` ([RFC 9207](https://www.rfc-editor.org/rfc/rfc9207)), the client verifies that the callback's `iss` parameter matches the configured issuer; on a missing or mismatched `iss`, the listener returns a static HTML error page with `Cache-Control: no-store`, shuts down, and fails the login.
  - If the provider returns an `error` parameter (such as `access_denied`), the listener returns a static HTML error page with `Cache-Control: no-store` (never reflecting untrusted query strings into HTML), shuts down, and fails the login (`NotAuthenticated` for `access_denied`, or an error naming the provider's error code).
  - If the provider returns a non-empty `code`, the client exchanges it at `token_endpoint` with `grant_type=authorization_code`, `client_id`, `code`, `redirect_uri` (the exact URI including the ephemeral port), and `code_verifier`, then verifies the returned token against the remote's domain (`verify_jwt_usage_for_remote` in [`lore-revision/src/auth/login.rs`](../../lore-revision/src/auth/login.rs#L412-L414)). If both succeed, the listener returns a static HTML completion page with `Cache-Control: no-store` telling the user they can close the tab, and shuts down. If the token exchange or domain check fails, the listener returns a static HTML error page with `Cache-Control: no-store`, shuts down, and fails the login.
  - If the callback carries neither `error` nor a non-empty `code`, the listener returns a static HTML error page with `Cache-Control: no-store`, shuts down, and fails the login.
- **Progress events, timeout, and failure cleanup.** While waiting for the browser callback, the client periodically emits `LoreEvent::AuthPending` (reporting elapsed time, wait interval, and remaining time until timeout), keeping progress reporting consistent with the device grant. The listener enforces a 5-minute timeout for the user to complete login, leaving room for providers that still require an interactive approval step. On timeout, cancellation, or error, the client closes the listener socket and discards `code_verifier` and `state`. The client never writes `code`, `code_verifier`, `state`, or the full authorization URL to logs.
- **Token storage.** After token verification succeeds, the client writes the tokens to the encrypted token store without changes (G5).

### Server configuration and environment advertisement

Lore Server adds an optional `login_flow` field to `[server.auth.oidc]` (G3):

```toml
[server.auth.oidc]
client_id = "lore-cli"
scopes = ["openid", "offline_access"]
login_flow = "auto" # "auto" (default) or "device_code"
```

- `auto` (default): clients select Authorization Code Flow with PKCE and loopback redirect for browser logins, and Device Authorization Grant for `--no-browser`.
- `device_code`: clients use Device Authorization Grant for all interactive OIDC logins, even without `--no-browser`.
- Any other value is a server startup configuration error.

The server advertises `login_flow` in `lore.environment.v1.Oidc` ([`lore-proto/proto/lore/environment/v1/environment.proto`](../../lore-proto/proto/lore/environment/v1/environment.proto#L66-L91)) as a new proto3 enum field whose zero value represents `auto`.

### Compatibility with `contrib/oidc/` providers

We audited all four open-source OIDC providers in [`contrib/oidc/`](../../contrib/oidc/README.md) against [RFC 8252 §7.3](https://www.rfc-editor.org/rfc/rfc8252#section-7.3) dynamic-port loopback redirects and [RFC 7636](https://www.rfc-editor.org/rfc/rfc7636) PKCE `S256` (G4):

| Provider | PKCE `S256` | Dynamic-port `127.0.0.1` loopback | Coexists with device grant on one public client? | Required client config change in `contrib/oidc/` |
| --- | --- | --- | --- | --- |
| [Keycloak](https://www.keycloak.org/docs/latest/securing_apps/#_redirect_uris) | Native; enforceable per client (`S256`) | Native: register `http://127.0.0.1/callback` without a port | **Yes** | In [`contrib/oidc/keycloak/realm.json`](../../contrib/oidc/keycloak/realm.json), set `standardFlowEnabled: true`, add `"http://127.0.0.1/callback"` to `redirectUris`, and set `"pkce.code.challenge.method": "S256"`. |
| [authentik](https://docs.goauthentik.io/docs/providers/oauth2/) | Native for public clients | Via regex redirect URI (`matching_mode: regex`, required since [CVE-2024-52289](https://github.com/goauthentik/authentik/security/advisories/GHSA-3q5w-6m3x-64gj)) | **Yes** | In [`contrib/oidc/authentik/blueprint.yaml`](../../contrib/oidc/authentik/blueprint.yaml), add `authorization_code` to `grant_types` and add `{ matching_mode: regex, url: "^http://127\\.0\\.0\\.1:[0-9]+/callback$" }` to `redirect_uris`. |
| [ZITADEL](https://zitadel.com/docs/guides/manage/console/applications) | Native and enforced on `Native` apps (`OIDC_AUTH_METHOD_TYPE_NONE`) | Native on `OIDC_APP_TYPE_NATIVE`: register `http://127.0.0.1/callback` without a port | **Yes** | In [`contrib/oidc/zitadel/setup.js`](../../contrib/oidc/zitadel/setup.js), add `OIDC_GRANT_TYPE_AUTHORIZATION_CODE` to `grantTypes` and `redirectUris: ["http://127.0.0.1/callback"]`. |
| [Dex](https://dexidp.io/docs/configuration/custom-scopes-claims-clients/) | Native (`code_challenge_methods_supported` includes `S256`) | Only when a `public: true` client omits `redirectURIs` (and Dex documents this for `http://localhost`, not `http://127.0.0.1`) | **No** (single-client limitation) | Dex's device grant requires `redirectURIs: ["/dex/device/callback"]` ([`contrib/oidc/dex/config.yaml`](../../contrib/oidc/dex/config.yaml#L27)). Per [Dex's public-client documentation](https://dexidp.io/docs/configuration/custom-scopes-claims-clients/) and `validateRedirectURI` in [`server/oauth2.go`](https://github.com/dexidp/dex/blob/master/server/oauth2.go), specifying any `redirectURIs` enforces exact matching and disables dynamic-port loopback fallback. |

Keycloak, authentik, and ZITADEL all support both flows simultaneously on the existing `lore-cli` public client. On Dex, registering `/dex/device/callback` for the device grant disables dynamic-port loopback fallback (and Dex documents its public-client fallback for `http://localhost` rather than `http://127.0.0.1`), so a Dex deployment sets `login_flow = "device_code"` in `[server.auth.oidc]` to keep both normal and `--no-browser` logins working through the device grant.

This concrete provider limitation directly motivates G3 (`login_flow = "device_code"`).

### Requirements for a custom OIDC issuer

Deployments running a custom OIDC issuer — such as an existing `UrcAuthApi`-backed authentication service extended with standard endpoints as described in [LEP 2026-08-20](2026-08-20-oidc-oauth2-authentication.md) — add three capabilities to support loopback login:

1. **Discovery metadata:** Advertise `authorization_endpoint` and include `"S256"` in `code_challenge_methods_supported` in `<issuer>/.well-known/openid-configuration`.
2. **Authorization endpoint ([RFC 8252 §7.3](https://www.rfc-editor.org/rfc/rfc8252#section-7.3), [RFC 7636](https://www.rfc-editor.org/rfc/rfc7636)):** Accept `response_type=code`, `client_id`, `scope`, `state`, `code_challenge`, `code_challenge_method=S256`, and loopback `redirect_uri` values matching `http://127.0.0.1:<port>/callback` for any ephemeral port.
3. **Token endpoint:** Accept `grant_type=authorization_code` with `code`, exact-matching `redirect_uri` (including the ephemeral port), and `code_verifier`, verifying `BASE64URL(SHA256(ASCII(code_verifier))) == code_challenge`.

Because a loopback redirect delivers the authorization code only to a listener on the same machine as the browser, the custom issuer can skip the Allow/Cancel anti-phishing confirmation step in loopback mode while keeping it on the device-grant verification page (addressing the Motivation friction problem).

## Compatibility

- **Wire format** — N/A. Lore's QUIC storage wire format and local service IPC schema don't change (`LoreAuthLoginInteractiveArgs` already carries `no_browser` in [`lore/src/auth.rs`](../../lore/src/auth.rs#L374-L381)).
- **Client/server protocols** —
  - `lore.environment.v1.Oidc` ([`environment.proto`](../../lore-proto/proto/lore/environment/v1/environment.proto#L66-L91)) adds an optional proto3 enum field `LoginFlow login_flow = 10` (`LOGIN_FLOW_UNSPECIFIED = 0` for `auto`, `LOGIN_FLOW_DEVICE_CODE = 1` for `device_code`).
  - **Old client, new server:** Older clients ignore field 10 and continue using the Device Authorization Grant.
  - **New client, old server:** Field 10 decodes as `0` (`auto`). If the server's OIDC provider advertises `authorization_endpoint` and `S256` (which most OIDC providers do by default), the new client attempts loopback PKCE login. If the provider's `lore-cli` client doesn't yet have `http://127.0.0.1/callback` registered and Authorization Code Flow enabled, the provider rejects the browser authorization request until the operator either updates the provider client or upgrades the server and sets `login_flow = "device_code"`. *Migration Plan* covers this transition.
- **On-disk format** — N/A. The encrypted token store format and stored token entries don't change.
- **CLI and public API** —
  - `lore auth login` gains no new required flags. Without `--no-browser`, OIDC logins default to loopback PKCE instead of device grant; with `--no-browser`, they keep the device grant.
  - `lore-capi` keeps the existing `lore_auth_login_interactive` and `lore_auth_login_interactive_async` signatures and `lore_auth_login_interactive_args_t` layout unchanged ([`lore-capi/lore.h`](../../lore-capi/lore.h#L5102-L5109)).
  - Event behavior stays compatible with existing `lore-capi` consumers ([`lore-capi/lore.h`](../../lore-capi/lore.h#L7875-L7876)): `LoreEvent::AuthPending` continues to fire periodically while awaiting the browser callback (reporting elapsed time, wait interval, and remaining time until timeout), and `LoreEvent::AuthUrl` keeps its documented contract (Lore emits it when the caller sets `no_browser` or when the login session carries a `user_code`).
- **Server configuration** — `[server.auth.oidc]` ([server configuration reference](../reference/lore-server-config.md#authentication)) adds the optional string field `login_flow`, accepting `"auto"` (default) or `"device_code"`. Existing configurations remain valid without edits.

## Non-Functional Considerations

- **Concurrency** — Multiple concurrent `lore auth login` invocations on one machine (including relayed through a single Lore service process) each bind their own OS-assigned ephemeral port on `127.0.0.1:0` and hold independent `state` and `code_verifier` values, so they don't collide.
- **Memory** — Preserved. Each active login holds one short-lived TCP listener, small PKCE and state strings, and a capped HTTP request buffer.
- **Statelessness** — Preserved. The loopback listener, `state`, and `code_verifier` exist only for the duration of one login call and leave no process-level or library-level state behind after completion, failure, or cancellation.
- **Determinism** — Preserved for all repository operations and history. Interactive login itself uses cryptographic randomness for `state` and `code_verifier` and an OS-assigned ephemeral port, and stores the same token representation as before.
- **Latency** — Improves interactive login completion time by removing the device grant's polling interval (5 seconds by default), exchanging the authorization code as soon as the browser redirects.

## Migration Plan

Because a new client talking to an un-updated OIDC provider that advertises `authorization_endpoint` and `S256` defaults to loopback PKCE, deployments moving to this release follow a two-phase rollout:

### Phase 1 — Prepare provider or pin device grant

Before distributing clients that include loopback PKCE:

- **Deployments adopting loopback PKCE:** Enable Authorization Code Flow with PKCE (`S256`) and register `http://127.0.0.1/callback` on the provider's `lore-cli` public client while keeping Device Authorization Grant enabled for `--no-browser` and older clients.
- **Deployments staying on device grant** (for example, Dex with a single public client, or custom issuers not yet implementing RFC 8252 / RFC 7636): Upgrade Lore Server and set `login_flow = "device_code"` under `[server.auth.oidc]`.

| Client version | Server version | Provider state | Interactive login (default) | Interactive login (`--no-browser`) |
| --- | --- | --- | --- | --- |
| Old | Old or New | Device grant only | Device grant | Device grant |
| Old | Old or New | Loopback + device grant | Device grant | Device grant |
| New | New (`login_flow = "device_code"`) | Device grant only | Device grant | Device grant |
| New | Old or New (`login_flow = "auto"`) | Loopback + device grant | Loopback PKCE | Device grant |
| New | Old or New (`login_flow = "auto"`) | Device grant only, omits `authorization_endpoint` or `S256` | Device grant (discovery fallback) | Device grant |
| New | Old or New (`login_flow = "auto"`) | Device grant only, advertises `authorization_endpoint` and `S256` | **Fails at provider** (`invalid_redirect_uri` / `unauthorized_client`) | Device grant |

### Phase 2 — Roll out new clients

Distribute the upgraded Lore CLI and Lore library. Users on workstations immediately receive loopback PKCE logins; users in SSH, VM, or container sessions continue passing `--no-browser`.

### Rollback

- **Observable trigger:** Elevated login failures at the OIDC provider's authorization endpoint (`invalid_redirect_uri`, `unauthorized_client`, or PKCE rejection) or user reports of local loopback callbacks failing to reach the CLI.
- **Action:** Set `login_flow = "device_code"` in `[server.auth.oidc]` and restart Lore Server. Clients read the updated environment config on their next `lore auth login` and return to Device Authorization Grant without a client downgrade. Individual users can also pass `--no-browser` immediately.
- **Recoverable state:** No on-disk state or stored tokens require migration or cleanup; existing stored tokens and refresh tokens remain valid across both flows.

## Security Considerations

- **Improved trust model against phishing.** Loopback redirection delivers the authorization code to an HTTP listener on the same host as the browser. A remote attacker can no longer trick a victim into approving a login session started on the attacker's machine, which is the primary phishing vector of the Device Authorization Grant ([RFC 8628 §5.4](https://www.rfc-editor.org/rfc/rfc8628#section-5.4)).
- **Mitigation of local authorization code interception.** On a shared or multi-process machine, another local process can't bind the same occupied port, and even if a malicious local agent intercepts the authorization code in transit, it can't redeem the code at `token_endpoint` without the `code_verifier` held only in the Lore CLI's memory ([RFC 7636](https://www.rfc-editor.org/rfc/rfc7636), [RFC 8252 §8.1](https://www.rfc-editor.org/rfc/rfc8252#section-8.1)). Requiring `S256` and refusing `plain` ensures the challenge doesn't leak the verifier.
- **CSRF and login-injection defense.** Verifying a fresh random `state` parameter in constant time prevents another local process or malicious web page from injecting a crafted authorization code into the listener ([RFC 6749 §10.12](https://www.rfc-editor.org/rfc/rfc6749#section-10.12)). Rejecting invalid `state` with HTTP 400 without terminating the listener prevents trivial local denial of service against an in-flight login.
- **Plaintext loopback HTTP.** Using `http://127.0.0.1:<port>/callback` without TLS follows [RFC 8252 §8.3](https://www.rfc-editor.org/rfc/rfc8252#section-8.3): loopback traffic doesn't traverse the network, and issuing a trusted TLS certificate for `127.0.0.1` isn't practical for a CLI. The listener binds strictly to `127.0.0.1`, never to `0.0.0.0` or any external interface.
- **Listener hardening.** The temporary listener accepts only `GET /callback`, caps request size and read timeouts, returns static HTML with `Cache-Control: no-store` without reflecting any query parameters (preventing reflected XSS on `127.0.0.1`), and shuts down immediately after handling one valid callback or timing out.
- **Credential confidentiality.** The client never logs `code`, `code_verifier`, `state`, or the full authorization URL. The client still enforces its anti-exfiltration domain check (`verify_jwt_usage_for_remote`) and encrypted token storage before persisting or sending any token.
- **Authorization response issuer verification ([RFC 9207](https://www.rfc-editor.org/rfc/rfc9207)).** When the provider's discovery document sets `authorization_response_iss_parameter_supported: true`, the client verifies that the callback's `iss` parameter matches the configured issuer, defending against authorization-server mix-up attacks.
- **No downgrade on `--no-browser` or custom issuers.** In device grant mode, the provider keeps its user-code confirmation or Allow/Cancel consent screen.

## Privacy Considerations

This proposal introduces no new user identifiers, telemetry fields, file paths, or server-side metadata. The user's local browser history records the authorization request URL and the `http://127.0.0.1:<port>/callback` redirect URL, which carry single-use, short-lived `code` and `state` values; `code_verifier` and access/refresh tokens never enter the browser. Setting `Cache-Control: no-store` on the callback response minimizes local browser caching. Token deletion, revocation, and expiration (`lore auth logout`, `lore auth clear`) are unchanged.

## Risks and Assumptions

**Assumptions**

- **Assumption:** Most OIDC providers used with Lore support RFC 8252 dynamic-port loopback redirects on `http://127.0.0.1:<port>/callback` and RFC 7636 PKCE `S256`. — *invalidated if:* a target enterprise or open-source provider rejects dynamic ports on `127.0.0.1` even with regex or native-app configuration (in which case operators must fall back to `login_flow = "device_code"`).
- **Assumption:** On workstations where users run `lore auth login` without `--no-browser`, the system browser runs on the same network namespace as the Lore CLI and can reach `127.0.0.1`. — *invalidated if:* users commonly run `lore` inside a container, WSL instance with isolated networking, or remote SSH session without passing `--no-browser` and expect automatic browser forwarding to fail over cleanly.

**Risks**

- **Risk:** Upgrading Lore CLI before updating an existing OIDC provider's client registration breaks default `lore auth login` because the provider advertises `authorization_endpoint` and `S256` but rejects `http://127.0.0.1:<port>/callback`. — *mitigation:* Document the two-phase rollout in *Migration Plan*, provide `login_flow = "device_code"` for servers whose provider isn't ready, and keep `--no-browser` as an immediate client-side fallback.
- **Risk:** Host firewalls or endpoint security software on Windows or macOS prompt or block a CLI process binding a local TCP listener. — *mitigation:* Bind strictly to the loopback interface (`127.0.0.1`), which standard OS firewalls permit without inbound network prompts; if binding fails, surface a clear error advising `--no-browser`.
- **Risk:** Browser-to-CLI logins inside a sandboxed or remote environment without `--no-browser` hang waiting for a callback that can't reach `127.0.0.1`. — *mitigation:* Enforce a bounded listener timeout and print a clear error pointing users to `--no-browser`.

## Drawbacks

- Running a local HTTP listener during login adds a network-binding failure mode (port or firewall restrictions) that the purely outbound device grant didn't have.
- Existing OIDC deployments must update their `lore-cli` client registration (or set `login_flow = "device_code"`) before upgrading clients.
- Dex deployments can't use both dynamic-port loopback login and `--no-browser` device grant on a single `lore-cli` public client because registering `/dex/device/callback` disables Dex's dynamic-port loopback fallback ([Dex public-client documentation](https://dexidp.io/docs/configuration/custom-scopes-claims-clients/)).

## Alternatives Considered

### Keep Device Authorization Grant for all interactive logins (status quo)

Continue using [RFC 8628](https://www.rfc-editor.org/rfc/rfc8628) for both local and `--no-browser` logins.

*Rejected because:* It leaves workstation logins exposed to device-code phishing unless providers force an extra confirmation step on every login, imposes a multi-second polling delay after approval, and doesn't follow [RFC 8252](https://www.rfc-editor.org/rfc/rfc8252) for native applications.

### Private-use URI scheme redirect (`lore-auth://callback`)

Register a custom OS URI scheme per [RFC 8252 §7.1](https://www.rfc-editor.org/rfc/rfc8252#section-7.1) so the browser hands the authorization code back to Lore through the OS URL handler instead of a local HTTP server.

*Rejected because:* Custom URI schemes require platform-specific OS registration (Windows Registry, macOS `Info.plist`, Linux `.desktop` files) that breaks standalone binary installs, portable installations, and multiple side-by-side versions of `lore`, and any local application can claim the same scheme on desktop OSes.

### Fixed loopback port (for example `127.0.0.1:41345`)

Bind a single hardcoded port (or small fixed range) so providers without dynamic-port matching — including Dex with `/dex/device/callback` registered — can match exact redirect URIs.

*Rejected because:* A fixed port collides whenever another local process or a concurrent `lore auth login` holds it, violates [RFC 8252 §7.3](https://www.rfc-editor.org/rfc/rfc8252#section-7.3)'s recommendation for ephemeral ports, and still requires registering every port in the range across every provider.

### Use `http://localhost:<port>/callback` instead of `http://127.0.0.1:<port>/callback`

Use the `localhost` hostname in the loopback redirect URI rather than the IPv4 literal `127.0.0.1`.

*Rejected because:* [RFC 8252 §8.3](https://www.rfc-editor.org/rfc/rfc8252#section-8.3) explicitly advises against `localhost` due to DNS resolution overhead, `/etc/hosts` overrides, and IPv4/IPv6 dual-stack mismatches where a browser resolves `localhost` to `::1` while the listener binds `127.0.0.1`. Even on Dex (whose public-client fallback documents `http://localhost`), registering `/dex/device/callback` for `--no-browser` still disables dynamic-port fallback, so `localhost` wouldn't remove the need for `login_flow = "device_code"`.

## Prior Art

Major developer CLIs follow this exact two-flow pattern:

- **[Azure CLI (`az login`)](https://learn.microsoft.com/en-us/cli/azure/authenticate-azure-cli-interactively)** and **[Google Cloud CLI (`gcloud auth login`)](https://cloud.google.com/sdk/gcloud/reference/auth/login)** open the system browser with a loopback redirect listener on `127.0.0.1` / `localhost` by default, and switch to a device-code or copy-paste flow when the user passes `--use-device-code` or `--no-browser` in headless and remote environments.
- **[Git Credential Manager (GCM)](https://github.com/git-ecosystem/git-credential-manager/blob/main/docs/oauth.md)** uses Authorization Code Flow with PKCE and a loopback HTTP listener on desktop hosts, and falls back to the OAuth 2.0 Device Authorization Grant when no browser is available.
- **RFC 8252 ([OAuth 2.0 for Native Apps](https://www.rfc-editor.org/rfc/rfc8252))** codifies this architecture — system browser + loopback IP literal + ephemeral port + PKCE `S256` — as the current best practice for desktop and CLI OAuth 2.0 clients.

## Unresolved Questions

None. All four questions raised during drafting are resolved:

- **No silent fallback to device grant:** When launching the browser fails, loopback login closes the listener and fails with an error advising `--no-browser` rather than silently downgrading to the device grant.
- **IPv4 loopback only (`127.0.0.1`):** IPv6 `[::1]` fallback is left out of scope for now and can be added later if needed.
- **Listener timeout:** 5 minutes, accommodating OIDC providers that still prompt for interactive approval.
- **No extra client-side flow flag:** `--no-browser` and server-side `login_flow = "device_code"` suffice for now; a dedicated client-side override can be added later if needed.
