// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::env;
use std::fmt::Write as _;
use std::num::NonZeroU8;
use std::num::NonZeroU64;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use config::Config;
use config::ValueKind;
use lore_base::runtime::TokioSettings;
use lore_base::types::FRAGMENT_SIZE_THRESHOLD;
use lore_base::version::LORE_LIBRARY_VERSION;
use lore_revision::branch::CachedRevisionItem;
use lore_revision::branch::CachedRevisionListHeader;
use lore_revision::branch::DEFAULT_HISTORY_STEP_SIZE;
use lore_revision::environment::EnvironmentConfig;
use lore_revision::store::composite::ReadReplicaSelection;
use lore_revision::util::time::RetrySettings;
use lore_storage::hash;
use lore_storage::hash::StringHash;
use lore_telemetry::TelemetryConfig;
use lore_telemetry::TraceConfigError;
use lore_transport::quic::client::CongestionAlgorithm;
use serde::Deserialize;

use crate::auth::jwk::JWKServiceSettings;
use crate::auth::jwk::is_issuer_url;
use crate::authnz::repository_authorizer::AuthorizerSelection;
use crate::authnz::repository_authorizer::select_repository_authorizer;
use crate::authnz::repository_catalog::select_repository_catalog;
use crate::grpc::server::FeatureSettings;
use crate::grpc::server::GrpcPublicServicesSettings;
use crate::hooks::HookSettings;
use crate::lock::sweep::DEFAULT_REAP_INTERVAL_MS;
use crate::lock::sweep::DEFAULT_SAMPLE_INTERVAL_MS;
use crate::quic::client_monitor::default_quic_client_monitor_interval_secs;
use crate::quic::initial_cwnd::DEFAULT_PEER_INITIAL_CWND_BYTES;
use crate::quic::initial_cwnd::InitialCwndBytes;
use crate::quic::initial_cwnd::default_peer_initial_cwnd_bytes;
use crate::quic::stream_handler::DEFAULT_AUTHORIZED_STREAM_HELD;
use crate::quic::stream_handler::DEFAULT_UNAUTHORIZED_STREAM_HELD;
use crate::store::replica_factory::ReplicaFactorySettings;
use crate::tls::CertificateSettings;
use crate::topology::TopologySettings;

#[derive(Clone, Deserialize)]
//#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "'de: 'static"))]
pub struct Settings {
    pub environment: Option<EnvironmentConfig>,
    pub immutable_store: ImmutableStoreSettings,
    pub mutable_store: MutableStoreSettings,
    pub lock_store: Option<LockStoreSettings>,
    pub telemetry: Option<TelemetryConfig>,
    pub server: ServerSettings,
    pub feature: Option<FeatureSettings>,
    pub tokio: Option<TokioSettings>,
    pub notification: Option<NotificationSettings>,
    pub topology: Option<TopologySettings>,
    #[serde(default)]
    pub plugins: HashMap<String, toml::Value>,
    #[serde(default)]
    pub hooks: HashMap<String, HookSettings>,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Avoid printing the plugins and hooks in case they contain api keys
        // or other sensitive information, and will print all since they are
        // just toml bags of key-value pairs
        f.debug_struct("Settings")
            .field("environment", &self.environment)
            .field("immutable_store", &self.immutable_store)
            .field("mutable_store", &self.mutable_store)
            .field("lock_store", &self.lock_store)
            .field("telemetry", &self.telemetry)
            .field("server", &self.server)
            .field("feature", &self.feature)
            .field("tokio", &self.tokio)
            .field("notification", &self.notification)
            .field("topology", &self.topology)
            .field(
                "plugins",
                &self
                    .plugins
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
            )
            .field(
                "hooks",
                &self
                    .hooks
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
            )
            .finish()
    }
}

/// The built-in default configuration, baked into the binary at compile time.
///
/// This is the contents of `config/default.toml` and serves as the base layer
/// for every server invocation, so a stand alone server binary with no external
/// config starts with sensible defaults and needs no configuration files on disk.
const DEFAULT_CONFIG_TOML: &str = include_str!("../config/default.toml");

/// The on-disk config directory used when no `config_path` is supplied (via
/// `--config` / `LORE_CONFIG_PATH`). Files in it are optional, so a missing
/// directory just leaves the server running on its built-in defaults.
const DEFAULT_CONFIG_DIR: &str = "lore-server/config";

impl Settings {
    /// Load settings, layering optional on-disk overrides over the built-in
    /// defaults baked into the binary.
    ///
    /// Layering order (later sources win):
    /// 1. The built-in [`DEFAULT_CONFIG_TOML`] (always present).
    /// 2. The optional on-disk `default.toml` from the config directory.
    ///    When present it lets operators tune the compiled-in defaults without
    ///    requiring a rebuild.
    /// 3. The optional files `<environment>.toml`,
    ///    `<environment>_<region>.toml`, and `local.toml` from the config
    ///    directory. The directory comes from `config_path` (via `--config` /
    ///    `LORE_CONFIG_PATH`) when supplied, otherwise it falls back to
    ///    [`DEFAULT_CONFIG_DIR`].
    /// 4. Environment variables prefixed with `LORE__`.
    ///
    /// Every on-disk file is optional, so the server still starts from the
    /// built-in defaults (and environment variables) even when the config
    /// directory is absent.
    ///
    /// The returned hash fingerprints the merged configuration as written, before
    /// deserialization. It includes unknown keys and the `RUST_LOG` log filter. Equal
    /// configurations produce the same hash on every load.
    pub fn load(
        config_path: Option<&str>,
        environment: Option<&str>,
    ) -> Result<(Self, StringHash), config::ConfigError> {
        println!("Server version: {}", LORE_LIBRARY_VERSION.as_str());

        let environment = environment.unwrap_or("local");
        println!("Using environment: {environment}");

        // Start from the defaults baked into the binary so the server can run
        // with no configuration files present at all.
        let mut settings_builder = Config::builder().add_source(config::File::from_str(
            DEFAULT_CONFIG_TOML,
            config::FileFormat::Toml,
        ));

        // Resolve the config directory: use the path supplied on the command
        // line (or via LORE_CONFIG_PATH) when present, otherwise fall back to
        // the default `lore-server/config` directory. Every on-disk file below
        // is optional: missing files (or a missing directory) are silently skipped.
        let config_path = config_path.unwrap_or(DEFAULT_CONFIG_DIR);
        println!("Using config path: {config_path}");

        // Layer an optional on-disk default.toml for env/region agnostic settings
        // extending the built-in defaults
        settings_builder = settings_builder
            .add_source(config::File::with_name(&format!("{config_path}/default")).required(false));
        settings_builder = settings_builder.add_source(
            config::File::with_name(&format!("{config_path}/{environment}")).required(false),
        );
        if let Ok(instance_region) = env::var("LORE_PLATFORM_REGION") {
            settings_builder = settings_builder.add_source(
                config::File::with_name(&format!("{config_path}/{environment}_{instance_region}"))
                    .required(false),
            );
        }
        settings_builder = settings_builder
            .add_source(config::File::with_name(&format!("{config_path}/local")).required(false));

        settings_builder =
            settings_builder.add_source(config::Environment::with_prefix("lore").separator("__"));

        let settings = settings_builder.build()?;
        let mut canonical = String::new();
        // The log filter comes from outside the configuration, but it changes what the server does.
        let log_filter = env::var("RUST_LOG").unwrap_or_default();
        write_canonical(&settings.cache, &mut canonical)
            .and_then(|()| write!(canonical, "RUST_LOG={log_filter:?}"))
            .expect("writing to a String cannot fail");
        // Settings are case-sensitive, so their hash is too.
        let settings_hash = hash::hash_string_bytes(canonical.as_bytes());
        let settings: Settings = settings.try_deserialize()?;
        validate_trace_config(&settings)?;
        validate_feature_config(&settings)?;
        validate_server_config(&settings.server)?;
        validate_auth_config(&settings)?;

        // Logger isn't configured yet.
        println!("Loaded config: {settings:?}");

        Ok((settings, settings_hash))
    }
}

/// Writes `value` to `out` with every table's keys in sorted order, so the text depends on the
/// configuration alone and not on the order its tables iterate in.
fn write_canonical(value: &config::Value, out: &mut String) -> std::fmt::Result {
    match &value.kind {
        ValueKind::Nil => out.write_str("nil"),
        ValueKind::Boolean(value) => write!(out, "{value}"),
        ValueKind::I64(value) => write!(out, "{value}"),
        ValueKind::I128(value) => write!(out, "{value}"),
        ValueKind::U64(value) => write!(out, "{value}"),
        ValueKind::U128(value) => write!(out, "{value}"),
        ValueKind::Float(value) => write!(out, "{value:?}"),
        ValueKind::String(value) => write!(out, "{value:?}"),
        ValueKind::Array(items) => {
            out.write_char('[')?;
            for item in items {
                write_canonical(item, out)?;
                out.write_char(',')?;
            }
            out.write_char(']')
        }
        ValueKind::Table(table) => {
            let mut entries: Vec<_> = table.iter().collect();
            entries.sort_unstable_by_key(|(key, _)| key.as_str());
            out.write_char('{')?;
            for (key, value) in entries {
                write!(out, "{key:?}=")?;
                write_canonical(value, out)?;
                out.write_char(',')?;
            }
            out.write_char('}')
        }
    }
}

/// Missing `jwt_issuer` / `jwt_audience` under `[server.auth]` fails
/// deserialization. Calls repository authorizer selection logic to verify
/// that the configuration combination is valid for authorization.
#[lore_macro::test_pub]
fn validate_auth_config(settings: &Settings) -> Result<(), config::ConfigError> {
    let auth = settings.server.auth.as_ref();
    let auth_url = settings
        .environment
        .as_ref()
        .and_then(|environment| environment.endpoint.as_ref())
        .and_then(|endpoint| endpoint.auth_url.as_deref());
    let user_url = settings
        .environment
        .as_ref()
        .and_then(|environment| environment.endpoint.as_ref())
        .and_then(|endpoint| endpoint.user_url.as_deref());
    // Run the authorizer and catalog selection at load, so a refused pairing
    // bails here, before any initialization, instead of at server startup.
    let authorizer = select_repository_authorizer(auth, auth_url)
        .map_err(|err| config::ConfigError::Message(err.to_string()))?;
    select_repository_catalog(auth, auth_url, user_url)
        .map_err(|err| config::ConfigError::Message(err.to_string()))?;
    let Some(auth) = auth else {
        return Ok(());
    };
    if settings.server.trust_unsigned_identity {
        return Err(config::ConfigError::Message(
            "server.trust_unsigned_identity applies only to a server without [server.auth]"
                .to_string(),
        ));
    }
    if auth.jwt_issuer.is_empty() {
        return Err(config::ConfigError::Message(
            "server.auth.jwt_issuer must not be empty".to_string(),
        ));
    }
    if auth.jwt_audience.is_empty() {
        return Err(config::ConfigError::Message(
            "server.auth.jwt_audience must not be empty".to_string(),
        ));
    }
    if let Some(accepted) = auth.jwt_typ.as_ref() {
        if accepted.is_empty() {
            return Err(config::ConfigError::Message(
                "server.auth.jwt_typ must name at least one type. Omit it to skip the check."
                    .to_string(),
            ));
        }
        if accepted
            .iter()
            .any(|typ| typ.is_empty() || typ.chars().any(char::is_whitespace))
        {
            return Err(config::ConfigError::Message(
                "server.auth.jwt_typ entries must be media types: not empty, no whitespace"
                    .to_string(),
            ));
        }
    }
    if !auth.resource_id_template.contains(PARTITION_PLACEHOLDER) {
        return Err(config::ConfigError::Message(format!(
            "server.auth.resource_id_template must contain {PARTITION_PLACEHOLDER}, which stands \
             for the partition ID"
        )));
    }
    validate_oidc_config(auth, authorizer)
}

/// Where a partition template puts the partition ID.
const PARTITION_PLACEHOLDER: &str = "{id}";

/// Tier 1 and Tier 2 have no login path besides OIDC, so they require
/// `[server.auth.oidc]`. If grpc auth service is configured, it is optional.
fn validate_oidc_config(
    auth: &AuthSettings,
    selection: AuthorizerSelection,
) -> Result<(), config::ConfigError> {
    let error = |message: &str| Err(config::ConfigError::Message(message.to_string()));
    let Some(oidc) = auth.oidc.as_ref() else {
        return match selection {
            AuthorizerSelection::GlobalGrants | AuthorizerSelection::ResourceGrants => error(
                "[server.auth] without [environment.endpoint] auth_url authorizes OIDC tokens, \
                 so clients need [server.auth.oidc] to log in.",
            ),
            AuthorizerSelection::AllowAll | AuthorizerSelection::AuthClient => Ok(()),
        };
    };
    if !auth
        .jwt_issuer
        .first()
        .is_some_and(|issuer| is_issuer_url(issuer))
    {
        return error(
            "server.auth.oidc requires the first server.auth.jwt_issuer entry to be the \
             provider's issuer URL",
        );
    }
    if oidc.client_id.is_empty() {
        return error("server.auth.oidc.client_id must not be empty");
    }
    let is_set = |value: &Option<String>| value.as_ref().is_some_and(|value| !value.is_empty());
    let has_template = match (
        is_set(&oidc.resource_template),
        is_set(&oidc.scope_template),
    ) {
        (true, true) => {
            return error(
                "server.auth.oidc.resource_template and server.auth.oidc.scope_template are \
                 both set. Set one",
            );
        }
        (resource, scope) => resource || scope,
    };
    for (setting, template) in [
        (
            "server.auth.oidc.resource_template",
            &oidc.resource_template,
        ),
        ("server.auth.oidc.scope_template", &oidc.scope_template),
    ] {
        if is_set(template)
            && !template
                .as_deref()
                .is_some_and(|template| template.contains(PARTITION_PLACEHOLDER))
        {
            return error(&format!(
                "{setting} must contain {PARTITION_PLACEHOLDER}, which stands for the partition ID"
            ));
        }
    }
    if oidc
        .token_exchange_issuer
        .as_deref()
        .filter(|issuer| !issuer.is_empty())
        .is_some_and(|issuer| !is_issuer_url(issuer))
    {
        return error("server.auth.oidc.token_exchange_issuer must be an http or https issuer URL");
    }
    if is_set(&oidc.token_exchange_issuer) && !has_template {
        return error(
            "server.auth.oidc.token_exchange_issuer is set without \
             server.auth.oidc.resource_template or server.auth.oidc.scope_template",
        );
    }
    match (selection, has_template) {
        (AuthorizerSelection::ResourceGrants, false) => error(
            "server.auth.resource_claim authorizes per partition, but neither \
             server.auth.oidc.resource_template nor server.auth.oidc.scope_template is set, so \
             clients never ask for partition-scoped tokens. Set one, or remove resource_claim",
        ),
        (AuthorizerSelection::GlobalGrants, true) => error(
            "server.auth.oidc.resource_template or server.auth.oidc.scope_template is set, but \
             without server.auth.resource_claim the server never reads partition-scoped tokens. \
             Set resource_claim, or remove the template",
        ),
        _ => Ok(()),
    }
}

fn validate_trace_config(settings: &Settings) -> Result<(), config::ConfigError> {
    if let Some(traces) = settings.telemetry.as_ref().and_then(|t| t.traces.as_ref()) {
        traces.validate().map_err(trace_config_error_to_config)?;
    }
    Ok(())
}

/// Checks the bounds of the `[server]` settings that their types cannot express, those of the
/// causal lock service's `Acquire` streams among them.
#[lore_macro::test_pub]
fn validate_server_config(server: &ServerSettings) -> Result<(), config::ConfigError> {
    if server.storage_usage_report_interval_seconds == 0 {
        return Err(config::ConfigError::Message(
            "server.storage_usage_report_interval_seconds must be at least 1".to_string(),
        ));
    }
    let causal_lock = &server.grpc_public_services.causal_lock_service;
    if causal_lock
        .max_acquire_streams
        .is_some_and(|streams| streams.get() > tokio::sync::Semaphore::MAX_PERMITS)
    {
        return Err(config::ConfigError::Message(format!(
            "server.grpc_public_services.causal_lock_service.max_acquire_streams must be at most {}",
            tokio::sync::Semaphore::MAX_PERMITS,
        )));
    }
    let max_idle = crate::grpc::causal_lock::MAX_ACQUIRE_IDLE_TIMEOUT.as_secs();
    if causal_lock
        .acquire_idle_timeout_seconds
        .is_some_and(|seconds| seconds.get() > max_idle)
    {
        return Err(config::ConfigError::Message(format!(
            "server.grpc_public_services.causal_lock_service.acquire_idle_timeout_seconds must be at most {max_idle}",
        )));
    }
    Ok(())
}

/// Checks the bounds of the `[feature]` settings that their types cannot express.
#[lore_macro::test_pub]
fn validate_feature_config(settings: &Settings) -> Result<(), config::ConfigError> {
    let share_window = settings
        .feature
        .as_ref()
        .map(crate::grpc::server::FeatureSettings::branch_list_share_window);
    let max_share_window = crate::grpc::revision::v1::branch_list::MAX_BRANCH_LIST_SHARE_WINDOW;
    if share_window.is_some_and(|window| window > max_share_window) {
        return Err(config::ConfigError::Message(format!(
            "feature.branch_list_share_window_millis must be at most {}",
            max_share_window.as_millis(),
        )));
    }
    let lookups_in_flight = settings
        .feature
        .as_ref()
        .and_then(|f| f.branch_push_max_fragment_lookups_in_flight);
    // Each push's limit becomes a semaphore's permits, and a semaphore holds no more.
    if lookups_in_flight.is_some_and(|limit| limit.get() > tokio::sync::Semaphore::MAX_PERMITS) {
        return Err(config::ConfigError::Message(format!(
            "feature.branch_push_max_fragment_lookups_in_flight must be at most {}",
            tokio::sync::Semaphore::MAX_PERMITS,
        )));
    }
    // A cached revision-list blob is one header followed by `history_step_size` packed items,
    // written to the immutable store as one fragment. A blob that does not fit strictly under the
    // fragment threshold is never stored, so pushes would silently stop filling the cache.
    let history_step_size = settings
        .feature
        .as_ref()
        .and_then(|f| f.history_step_size)
        .unwrap_or(DEFAULT_HISTORY_STEP_SIZE);
    let header_size = std::mem::size_of::<CachedRevisionListHeader>();
    let item_size = std::mem::size_of::<CachedRevisionItem>();
    let blob_size =
        header_size.saturating_add((history_step_size as usize).saturating_mul(item_size));
    if blob_size >= FRAGMENT_SIZE_THRESHOLD {
        return Err(config::ConfigError::Message(format!(
            "feature.history_step_size ({history_step_size}) × CachedRevisionItem size \
             ({item_size}) + header ({header_size}) = {blob_size} bytes does not fit under the \
             fragment threshold ({FRAGMENT_SIZE_THRESHOLD}); reduce history_step_size",
        )));
    }
    Ok(())
}

fn trace_config_error_to_config(err: TraceConfigError) -> config::ConfigError {
    match err {
        TraceConfigError::OutOfRange { field, value } => config::ConfigError::Message(format!(
            "telemetry.traces.{field} value {value} is outside [0.0, 1.0]"
        )),
    }
}

///
/// Server-related settings
///

#[serde_with::serde_as]
#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
pub struct AuthSettings {
    /// Optional JWK settings. Verification is enabled by `[server.auth]`.
    /// If this or its `endpoint` is absent, the JWKS endpoint is
    /// resolved through OIDC discovery against `jwt_issuer`.
    pub jwk: Option<JWKServiceSettings>,
    /// The accepted `aud` values.
    pub jwt_audience: Vec<String>,
    /// The accepted `iss` values. A bare string still parses, so existing
    /// configs need no edit. Two entries is for the length of an issuer's
    /// cutover — accepting tokens minted under both the old and the new `iss`
    /// while they are both in flight — and one entry otherwise. The list is not
    /// for discovering several providers: discovery resolves against the first
    /// entry, and two entries with different discovery documents is a
    /// configuration error.
    #[serde_as(as = "serde_with::OneOrMany<_, serde_with::formats::PreferMany>")]
    pub jwt_issuer: Vec<String>,
    /// The accepted `typ` header values, as a bare string or a list. Absent,
    /// the header is not checked, which every token the legacy auth service
    /// issues needs. `"at+jwt"` is the RFC 9068 §4 rule. Values compare as
    /// media types: case-insensitively, and with or without the
    /// `application/` prefix.
    #[serde_as(as = "Option<serde_with::OneOrMany<_, serde_with::formats::PreferMany>>")]
    #[serde(default)]
    pub jwt_typ: Option<Vec<String>>,
    /// Dotted path of the JWT claim carrying the caller's allowed actions.
    pub permission_claim: Option<String>,
    /// Tier 1 only: the actions every token holder gets, added to whatever
    /// `permission_claim` carries and to `read`, which any token implies.
    /// Absent means `["write"]`. Read
    /// through [`AuthSettings::implicit_actions`]; `None` is kept distinct so
    /// startup can refuse an explicit value that would do nothing.
    pub implicit_actions: Option<Vec<crate::authnz::repository_authorizer::Action>>,
    /// Dotted path of the claim carrying per-repository resource grants.
    /// If this is set, enables the granular `ResourceGrantsAuthorizer`.
    pub resource_claim: Option<String>,
    /// The field inside each resource entry naming the resource, for
    /// providers whose entry shape cannot be changed (Keycloak's UMA
    /// `permissions` entries carry `rsname`, for example).
    #[serde(default = "AuthSettings::default_resource_id_claim")]
    pub resource_id_claim: String,
    /// Template that renders a repository id into the corresponding resource
    /// name.
    #[serde(default = "AuthSettings::default_resource_id_template")]
    pub resource_id_template: String,
    /// The resource name that matches every repository.
    #[serde(default = "AuthSettings::default_resource_wildcard")]
    pub resource_wildcard: String,
    /// What the repository listing answers for an authenticated caller with
    /// no explicit grant. Gates listing of the IDs only, never grants
    /// access to the contents. Consulted by the `baseline` catalog only.
    #[serde(default)]
    pub baseline_access: BaselineAccess,
    /// Which catalog answers the repository listing. Absent: `user_service`
    /// when `[environment.endpoint] user_url` is set, else `auth_service`
    /// when `auth_url` is set, `baseline` otherwise.
    pub repository_catalog: Option<RepositoryCatalogMode>,
    /// The `UrcAuthApi` endpoint the `auth_service` catalog asks. Absent:
    /// `[environment.endpoint] auth_url`.
    pub repository_catalog_url: Option<String>,
    /// OIDC provider settings advertised for clients.
    pub oidc: Option<OidcSettings>,
}

/// What the environment service advertises about the OIDC provider,
/// beyond what the server reads from `jwt_issuer`'s discovery document and the
/// rest of `[server.auth]`.
#[derive(Clone, Debug, Deserialize)]
pub struct OidcSettings {
    /// The public client ID clients present to the provider.
    pub client_id: String,
    /// Default scopes clients request at an interactive (device) login.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Scopes clients request with the client credentials grant, for a provider that adds
    /// the claims Lore reads only for a requested scope. Empty requests none.
    #[serde(default)]
    pub client_credentials_scopes: Vec<String>,
    /// Whether a client should default to OIDC login or use gRPC auth at
    /// at `[environment.endpoint] auth_url`.
    #[serde(default)]
    pub preferred: bool,
    /// Template string for mapping a partition as an RFC 8707 resource, with
    /// `{id}` standing for the partition ID. Tier 2.
    pub resource_template: Option<String>,
    /// Template string for mapping a partition as a scope value, with
    /// `{id}` standing for the partition ID. Tier 2.
    pub scope_template: Option<String>,
    /// The issuer of the RFC 8693 token-exchange endpoint, if using a separate
    /// token service. If not set, uses the first `jwt_issuer` entry. Tier 2.
    pub token_exchange_issuer: Option<String>,
}

impl AuthSettings {
    /// The `[server.auth.oidc]` `token_exchange_issuer` when it names an issuer `jwt_issuer`
    /// doesn't: a separate token service, whose tokens are verified against its own keys.
    pub fn separate_exchange_issuer(&self) -> Option<&str> {
        let issuer = self
            .oidc
            .as_ref()?
            .token_exchange_issuer
            .as_deref()
            .filter(|issuer| !issuer.is_empty())?;
        (!self.jwt_issuer.iter().any(|accepted| accepted == issuer)).then_some(issuer)
    }

    pub fn implicit_actions(&self) -> Vec<crate::authnz::repository_authorizer::Action> {
        self.implicit_actions
            .clone()
            .unwrap_or_else(|| vec![crate::authnz::repository_authorizer::Action::Write])
    }

    fn default_resource_id_template() -> String {
        crate::auth::jwt::DEFAULT_RESOURCE_ID_TEMPLATE.to_string()
    }

    fn default_resource_id_claim() -> String {
        "resource_id".to_string()
    }

    fn default_resource_wildcard() -> String {
        crate::auth::jwt::DEFAULT_RESOURCE_WILDCARD.to_string()
    }
}

/// What `list_repositories` answers for an authenticated caller holding no
/// explicit grant.
#[derive(Copy, Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BaselineAccess {
    /// Every partition the server holds is listed. Opt-in: it discloses
    /// partition identifiers to every authenticated caller.
    Reachable,
    /// Nothing is listed without a grant. The default, so the disclosing
    /// option is an explicit choice.
    #[default]
    Denied,
}

/// Which catalog answers the repository listing.
#[derive(Copy, Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RepositoryCatalogMode {
    /// Answer per `baseline_access` from the server's own store.
    Baseline,
    /// Ask a `UrcAuthApi` service's `LookupUserPermissions`, forwarding the
    /// caller's token.
    AuthService,
    /// Ask `RepositoryList` on the `lore.user.v1.RepositoryRegistryService`
    /// at `[environment.endpoint] user_url`, forwarding the caller's token.
    UserService,
}

#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
pub struct GrpcSettings {
    /// Whether to start this gRPC endpoint. Defaults to `false`
    #[serde(default)]
    pub enabled: bool,
    pub certificate: Option<CertificateSettings>,
    pub host: String,
    pub port: i32,
    pub http2_keepalive_interval_seconds: Option<u64>,
    pub http2_keepalive_timeout_seconds: Option<u64>,
    /// Keep below the ALB timeout to ensure we gracefully observe stuck requests
    /// rather than clients receive a 504 response from the ALB
    pub request_handler_timeout_seconds: u64,
    /// Ceiling on the partition-access authorization check that precedes a
    /// handler, covering the online authorizer call it may make. Sized for
    /// reaching the authorizer rather than for a whole request, so it is well
    /// below `request_handler_timeout_seconds`.
    #[serde(default = "default_authorization_timeout_seconds")]
    pub authorization_timeout_seconds: u64,
    /// Require client certificates (mTLS): `true` demands a full mTLS triple,
    /// `false` accepts unverified clients.
    #[serde(default = "default_verify_client_certs")]
    pub verify_client_certs: bool,
}

fn default_verify_client_certs() -> bool {
    true
}

pub(crate) fn default_authorization_timeout_seconds() -> u64 {
    10
}

#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
pub struct HttpSettings {
    #[allow(dead_code)]
    pub certificate: Option<CertificateSettings>,
    pub enabled: bool,
    /// Serve only the health route, without repository HTTP endpoints.
    #[serde(default)]
    pub health_only: bool,
    pub host: String,
    pub max_file_size: u64,
    pub port: i32,
    pub request_timeout_seconds: u64,
    pub request_body_timeout_seconds: u64,
    pub available_interval_seconds: u64,
    pub available_timeout_seconds: u64,
    pub store_health_check: bool,
    pub presigned_url_hmac_key: Option<String>,
    #[serde(default = "HttpSettings::default_presigned_url_min_ttl_seconds")]
    pub presigned_url_min_ttl_seconds: u64,
    #[serde(default = "HttpSettings::default_presigned_url_default_ttl_seconds")]
    pub presigned_url_default_ttl_seconds: u64,
    #[serde(default = "HttpSettings::default_presigned_url_max_ttl_seconds")]
    pub presigned_url_max_ttl_seconds: u64,
    /// Added to the built-in set of `Content-Type` values redeemed content may be
    /// served with. Browser-executable types are refused at startup.
    #[serde(default)]
    pub presigned_url_extra_content_types: Vec<String>,
    /// Removed from that set, after the extra types.
    #[serde(default)]
    pub presigned_url_denied_content_types: Vec<String>,
}

impl HttpSettings {
    fn default_presigned_url_min_ttl_seconds() -> u64 {
        1
    }

    fn default_presigned_url_default_ttl_seconds() -> u64 {
        3600
    }

    fn default_presigned_url_max_ttl_seconds() -> u64 {
        86400
    }
}

#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
pub struct QuicSettings {
    /// Whether to start this QUIC endpoint. Defaults to `false`
    #[serde(default)]
    pub enabled: bool,
    pub certificate: Option<CertificateSettings>,
    /// Require client certificates (mTLS): `true` demands a full mTLS triple,
    /// `false` accepts unverified clients.
    #[serde(default = "default_verify_client_certs")]
    pub verify_client_certs: bool,
    pub host: String,
    pub idle_timeout: Option<u64>,
    pub keep_alive: Option<u64>,
    pub max_bidi_streams: Option<u64>,
    /// Accept tasks per socket; see
    /// [`QuinnConfigBuilder::num_listeners`](crate::quic::quinn::QuinnConfigBuilder::num_listeners).
    pub num_listeners: Option<NonZeroU8>,
    /// UDP sockets bound to `port`, used on Linux and Android only; see
    /// [`QuinnConfigBuilder::num_sockets`](crate::quic::quinn::QuinnConfigBuilder::num_sockets).
    pub num_sockets: Option<NonZeroUsize>,
    pub port: i32,
    pub transport_bits_per_second: Option<usize>,
    pub transport_rtt: Option<usize>,
    /// Congestion window each accepted connection starts with: how much the server sends before
    /// the peer's first acknowledgements arrive. When unset, the internal endpoint uses 1 MiB and
    /// the public endpoint its congestion controller's own default.
    pub initial_cwnd_bytes: Option<InitialCwndBytes>,
    /// Congestion controller a connection runs when the endpoint accepts it, which paces what the
    /// server sends on it: `bbr` or `cubic`. When unset, the public endpoint uses BBR and the
    /// internal endpoint Cubic.
    pub congestion_algorithm: Option<CongestionAlgorithm>,
    /// Keep below a threshold for whatever Load Balancer sits in front of the server
    /// or is expecting responses. If request handlers exceed this reasonable threshold
    /// then assume something has gone wrong and return a timeout response so we can get metrics
    /// and clients don't hang forever
    pub handler_timeout_seconds: Option<u64>,
    /// How many inflight messages are allowed per QUIC stream. With `max_bidi_streams` streams
    /// this is the per-connection parallelism, so a value of 500 over 8 streams allows 4000
    /// commands in flight per connection.
    pub stream_message_limit: Option<usize>,
    /// Hard ceiling on requests in handling per connection, counted across all its streams and
    /// including those still waiting for a stream permit. Over it, the server answers `SlowDown`
    /// immediately rather than waiting. Defaults to `stream_message_limit * max_bidi_streams`.
    pub connection_inflight_limit: Option<usize>,
    /// How long a request may wait for one of the `stream_message_limit` permits before the
    /// server answers `SlowDown`. Defaults to roughly one round trip, 100ms.
    pub permit_timeout_ms: Option<u64>,
    /// How long a response may wait for its stream's writer, or take to write, before the server
    /// logs it as slow. Unset, no response is logged. The log is rate limited; the response metrics
    /// record every response either way.
    pub slow_send_threshold_ms: Option<u64>,
    /// Bytes a stream may hold that are not yet framed into messages while its connection is not
    /// authorized. The server closes the connection of a stream over it. At least one whole
    /// message. Read for the public endpoint only.
    #[serde(default = "default_unauthorized_stream_held_bytes_limit")]
    pub unauthorized_stream_held_bytes_limit: u64,
    /// As `unauthorized_stream_held_bytes_limit`, once the connection is authorized.
    #[serde(default = "default_authorized_stream_held_bytes_limit")]
    pub authorized_stream_held_bytes_limit: u64,
    /// Chunks a stream may hold that are not yet framed into messages while its connection is not
    /// authorized. The server closes the connection of a stream over it. At least one whole
    /// message in chunks of 1024 bytes. Read for the public endpoint only.
    #[serde(default = "default_unauthorized_stream_held_chunks_limit")]
    pub unauthorized_stream_held_chunks_limit: u64,
    /// As `unauthorized_stream_held_chunks_limit`, once the connection is authorized.
    #[serde(default = "default_authorized_stream_held_chunks_limit")]
    pub authorized_stream_held_chunks_limit: u64,
}

fn default_unauthorized_stream_held_bytes_limit() -> u64 {
    DEFAULT_UNAUTHORIZED_STREAM_HELD.bytes
}

fn default_authorized_stream_held_bytes_limit() -> u64 {
    DEFAULT_AUTHORIZED_STREAM_HELD.bytes
}

fn default_unauthorized_stream_held_chunks_limit() -> u64 {
    DEFAULT_UNAUTHORIZED_STREAM_HELD.chunks
}

fn default_authorized_stream_held_chunks_limit() -> u64 {
    DEFAULT_AUTHORIZED_STREAM_HELD.chunks
}

/// Only Lore servers connect to the internal endpoint, so its connections start with the window
/// known to suit the path between peers rather than the controller's default. Unless configured,
/// they run Cubic, which shrinks the window only on packet loss, so a peer that goes quiet between
/// replication bursts doesn't come back to a window BBR has drained and stall the next large get.
/// What a peer sends here, such as the content it replicates, follows the controller its
/// replicated store's `congestion_algorithm` names.
fn deserialize_quic_internal<'de, D>(deserializer: D) -> Result<Option<QuicSettings>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut settings = Option::<QuicSettings>::deserialize(deserializer)?;
    if let Some(settings) = settings.as_mut() {
        settings
            .initial_cwnd_bytes
            .get_or_insert(DEFAULT_PEER_INITIAL_CWND_BYTES);
        settings
            .congestion_algorithm
            .get_or_insert(CongestionAlgorithm::Cubic);
    }
    Ok(settings)
}

#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
pub struct ServerSettings {
    pub auth: Option<AuthSettings>,
    /// Without `[server.auth]`, take the caller's identity from an unsigned
    /// bearer token. Anyone can claim any identity, so this only names
    /// callers; it grants nothing. Refused at load beside `[server.auth]`.
    #[serde(default)]
    pub trust_unsigned_identity: bool,
    pub grpc: Option<GrpcSettings>,
    /// One block per public gRPC service; an absent table enables every
    /// service.
    #[serde(default)]
    pub grpc_public_services: GrpcPublicServicesSettings,
    pub grpc_internal: Option<GrpcSettings>,
    pub http: Option<HttpSettings>,
    // the public facing QUIC server settings
    pub quic: Option<QuicSettings>,
    // the internal-only QUIC server settings
    #[serde(default, deserialize_with = "deserialize_quic_internal")]
    pub quic_internal: Option<QuicSettings>,
    /// Unix sockets for containers on this machine.
    pub uds: Option<UdsSettings>,
    /// Storage connections a `remote` store opens to its upstream, shared by every repository the
    /// store reaches there.
    #[serde(default = "default_upstream_connections")]
    pub upstream_connections: u32,
    /// Seconds to wait for existing connections to close gracefully after shutdown signal.
    #[serde(default = "default_connection_close_timeout")]
    pub connection_close_timeout_seconds: u16,
    /// Seconds to wait for async runtime to shut down after connections are closed.
    #[serde(
        default = "default_runtime_shutdown_timeout",
        alias = "shutdown_delay_seconds"
    )]
    pub runtime_shutdown_timeout_seconds: u16,
    #[serde(default)]
    pub user_agent: UserAgentSettings,
    /// Disk space monitoring for the local store paths.
    #[serde(default)]
    pub local_store_monitor: LocalStoreMonitorSettings,
    /// The channels to the services the environment's `auth_url` and
    /// `user_url` name.
    #[serde(default)]
    pub auth_service_client: AuthServiceClientSettings,
    /// Seconds between the reports an open usage window makes to the `StorageUsage` hooks. At
    /// least 1: startup refuses 0.
    #[serde(default = "default_storage_usage_report_interval_seconds")]
    pub storage_usage_report_interval_seconds: u64,
}

impl ServerSettings {
    /// How often an open usage window reports to the `StorageUsage` hooks.
    pub fn storage_usage_report_interval(&self) -> Duration {
        Duration::from_secs(self.storage_usage_report_interval_seconds)
    }
}

/// The machine server's Unix sockets, one per container, each carrying the storage protocol and
/// forwarded gRPC.
#[derive(Clone, Debug, Deserialize)]
pub struct UdsSettings {
    #[serde(default)]
    pub enabled: bool,
    /// Socket paths, one per container, each in a directory bind mounted into its container: the
    /// server binds a new socket file at each start. Each is claimed with a lock file beside it,
    /// `<socket>.lock`. On Windows the server refuses a socket directory another account could
    /// change, and creates a missing one that only the system, the administrators and its owner
    /// may change.
    #[serde(default)]
    pub sockets: Vec<PathBuf>,
    /// Permission bits of each socket file on Unix. On Windows a mode that lets others write a
    /// socket lets the machine's users connect to it, and the socket otherwise keeps what its
    /// directory grants.
    #[serde(default = "UdsSettings::default_socket_mode")]
    pub socket_mode: u32,
    /// Requests a storage connection may have in handling.
    #[serde(default = "UdsSettings::default_credits")]
    pub credits: u32,
    /// Request bodies in handling and unwritten responses a storage connection may hold. A read in
    /// handling holds the largest response.
    #[serde(default = "UdsSettings::default_credit_bytes")]
    pub credit_bytes: u32,
    /// Connections a socket holds at once, storage and forwarded gRPC connections alike; one
    /// container's processes share them. A closed connection counts until its requests in
    /// handling finish.
    #[serde(default = "UdsSettings::default_max_connections_per_socket")]
    pub max_connections_per_socket: usize,
    /// Request bodies of 4096 bytes or more in handling and unwritten responses all of a socket's
    /// storage connections may hold together. A read in handling holds the largest response.
    /// Smaller bodies count against their connection's limits only. The buffers of forwarded gRPC
    /// connections are not counted.
    #[serde(default = "UdsSettings::default_socket_bytes")]
    pub socket_bytes: usize,
    /// Ceiling on handling one request, as on QUIC: 1 to 65535. A request without one could hold
    /// its connection, and the reader waiting for its credit, for good. Clients learn it, so their
    /// deadline for a lost response stays past it.
    #[serde(default = "UdsSettings::default_handler_timeout_seconds")]
    pub handler_timeout_seconds: u64,
    /// Hosts gRPC is forwarded to, keyed by the host a client names, valued by the URL reached.
    #[serde(default)]
    pub forward: HashMap<String, String>,
    /// Bounds the storage hello and the HTTP/2 client preface, so a connection that stops partway
    /// through either does not hold its place. Not configurable.
    #[serde(skip, default = "UdsSettings::default_handshake_timeout")]
    pub(crate) handshake_timeout: Duration,
    /// How long a connection's peer may take none of its responses before it is dropped: QUIC's
    /// default idle timeout. A client reads whatever arrives, so only one that stopped running
    /// stalls this long. Not configurable.
    #[serde(skip, default = "UdsSettings::default_stall_timeout")]
    pub(crate) stall_timeout: Duration,
}

impl UdsSettings {
    /// These settings with a connection's handshake bounded by `handshake` and a peer that takes
    /// no responses dropped after `stall`.
    #[cfg(feature = "test-util")]
    pub fn timing_out(mut self, handshake: Duration, stall: Duration) -> Self {
        self.handshake_timeout = handshake;
        self.stall_timeout = stall;
        self
    }

    fn default_handshake_timeout() -> Duration {
        Duration::from_secs(5)
    }

    fn default_stall_timeout() -> Duration {
        Duration::from_millis(crate::quic::quinn::DEFAULT_IDLE_TIMEOUT_MILLIS)
    }

    fn default_socket_mode() -> u32 {
        0o666
    }

    fn default_credits() -> u32 {
        4000
    }

    fn default_credit_bytes() -> u32 {
        256 * 1024 * 1024
    }

    fn default_max_connections_per_socket() -> usize {
        64
    }

    fn default_socket_bytes() -> usize {
        1024 * 1024 * 1024
    }

    fn default_handler_timeout_seconds() -> u64 {
        50
    }
}

/// Periodic monitoring of the disk space available to the local store.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct LocalStoreMonitorSettings {
    /// Seconds between checks. Zero turns monitoring off.
    pub check_interval_seconds: u64,
    /// Available space, in bytes, below which a warning is logged.
    pub low_space_threshold_bytes: u64,
}

impl Default for LocalStoreMonitorSettings {
    fn default() -> Self {
        Self {
            check_interval_seconds: 10,
            low_space_threshold_bytes: 10 * 1024 * 1024 * 1024,
        }
    }
}

// For when this server acts as a client to another server's Internal port
#[derive(Clone, Debug, Deserialize)]
pub struct GrpcInternalClientSettings {
    pub url: String,
    pub certs: Option<CertificateSettings>,
    /// Ceiling on the TCP connect. Covers neither DNS nor the TLS handshake.
    #[serde(default = "GrpcInternalClientSettings::default_connect_timeout_seconds")]
    pub connect_timeout_seconds: u64,
    /// Deadline for each request on the channel. Keep below the
    /// `request_handler_timeout_seconds` of the endpoint whose handler issues it.
    #[serde(default = "GrpcInternalClientSettings::default_request_timeout_seconds")]
    pub request_timeout_seconds: u64,
    #[serde(default = "GrpcInternalClientSettings::default_tcp_keepalive_seconds")]
    pub tcp_keepalive_seconds: u64,
    /// HTTP/2 keep-alive PING interval, sent while the channel is idle. Keep below
    /// the idle timeout of anything on the path that reaps idle connections.
    #[serde(default = "GrpcInternalClientSettings::default_http2_keepalive_interval_seconds")]
    pub http2_keepalive_interval_seconds: u64,
    /// How long a keep-alive PING may go unanswered before the connection is
    /// dropped.
    #[serde(default = "GrpcInternalClientSettings::default_http2_keepalive_timeout_seconds")]
    pub http2_keepalive_timeout_seconds: u64,
}

impl GrpcInternalClientSettings {
    fn default_connect_timeout_seconds() -> u64 {
        5
    }

    fn default_request_timeout_seconds() -> u64 {
        40
    }

    fn default_tcp_keepalive_seconds() -> u64 {
        30
    }

    fn default_http2_keepalive_interval_seconds() -> u64 {
        20
    }

    fn default_http2_keepalive_timeout_seconds() -> u64 {
        10
    }
}

/// Longest duration an auth service client setting takes. The HTTP/2 client
/// adds its durations to the current instant, which panics past the clock's
/// range, so a setting above this is refused when the settings are read.
const MAX_AUTH_SERVICE_CLIENT_SECONDS: u64 = 24 * 60 * 60;

fn bounded_seconds<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<NonZeroU64, D::Error> {
    let seconds = NonZeroU64::deserialize(deserializer)?;
    if seconds.get() > MAX_AUTH_SERVICE_CLIENT_SECONDS {
        return Err(serde::de::Error::custom(format!(
            "{seconds} seconds is more than the {MAX_AUTH_SERVICE_CLIENT_SECONDS} allowed"
        )));
    }
    Ok(seconds)
}

// For when this server acts as a client to the auth service, the repository
// catalog's service and the repository registry. Permission checks, the catalog
// and the registry each keep one channel that all of their calls share.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AuthServiceClientSettings {
    /// How long the TCP connect may take, split evenly across the service's
    /// addresses of each IP family, with the two families racing. It covers neither the name lookup nor
    /// the TLS handshake. Calls made while a channel redials wait on the
    /// connect, so it bounds how long an address that answers nothing holds
    /// them.
    #[serde(deserialize_with = "bounded_seconds")]
    pub connect_timeout_seconds: NonZeroU64,
    /// Idle time before TCP keep-alive probes start. Holds open any NAT or
    /// proxy flow state on the path while the channel is idle between calls.
    #[serde(deserialize_with = "bounded_seconds")]
    pub tcp_keepalive_seconds: NonZeroU64,
    /// HTTP/2 keep-alive PING interval. Keep below the idle timeout of
    /// anything on the path that reaps idle connections, and above the
    /// shortest PING interval the service allows.
    #[serde(deserialize_with = "bounded_seconds")]
    pub http2_keepalive_interval_seconds: NonZeroU64,
    /// How long a keep-alive PING may go unanswered before the connection is
    /// dropped and redialed.
    #[serde(deserialize_with = "bounded_seconds")]
    pub http2_keepalive_timeout_seconds: NonZeroU64,
    /// Also PING while no call is open. Off by default: a gRPC server may close
    /// a connection that PINGs often with no call open.
    pub http2_keepalive_while_idle: bool,
}

impl AuthServiceClientSettings {
    pub const DEFAULT: Self = Self {
        connect_timeout_seconds: NonZeroU64::new(5).unwrap(),
        tcp_keepalive_seconds: NonZeroU64::new(30).unwrap(),
        http2_keepalive_interval_seconds: NonZeroU64::new(20).unwrap(),
        http2_keepalive_timeout_seconds: NonZeroU64::new(10).unwrap(),
        http2_keepalive_while_idle: false,
    };
}

impl Default for AuthServiceClientSettings {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct UserAgentSettings {
    #[serde(default)]
    pub user_agent_patterns: Vec<String>,
    #[serde(default)]
    pub unknown_user_agent_sample_rate: f64,
}

fn default_storage_usage_report_interval_seconds() -> u64 {
    crate::hooks::dispatch::DEFAULT_STORAGE_USAGE_REPORT_INTERVAL.as_secs()
}

fn default_connection_close_timeout() -> u16 {
    5
}

fn default_upstream_connections() -> u32 {
    4
}

fn default_runtime_shutdown_timeout() -> u16 {
    25
}

///
/// Storage-related settings
///

#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "'de: 'static"))]
pub struct CompositeStoreSettings {
    pub durable: Option<CompositeSubStoreSettings>,
    pub local: CompositeSubStoreSettings,
    pub replica: Option<Vec<CompositeSubStoreSettings>>,
    pub replica_factory: Option<ReplicaFactorySettings>,
    pub cache_metadata: Option<bool>,
    pub cache_metadata_semaphore_size: Option<usize>,
    /// Whether a copy is recorded in the local store and at the write replicas as well as in the
    /// durable store. Absent enables it.
    pub record_copy_out_of_band: Option<bool>,
    pub durable_store_delay_ms: Option<u64>,
    /// Which read replicas a read that misses locally is sent to. Absent fans out to every one.
    pub read_replica_selection: Option<ReadReplicaSelection>,
    /// How many read replicas a round robin read tries, capped at the number of read replicas.
    /// Absent uses [`DEFAULT_ROUND_ROBIN_MAX_TRIES`](lore_revision::store::composite::DEFAULT_ROUND_ROBIN_MAX_TRIES).
    pub round_robin_max_tries: Option<NonZeroUsize>,
    /// How long a round robin read waits on one read replica before trying the next, in
    /// milliseconds, at least 1. Absent uses
    /// [`DEFAULT_ROUND_ROBIN_TRY_LIMIT`](lore_revision::store::composite::DEFAULT_ROUND_ROBIN_TRY_LIMIT).
    pub round_robin_try_limit_ms: Option<NonZeroU64>,
    /// Free space, in bytes, read at the local tier's path below which the composite store stops
    /// writing to the local tier what it reads, stores and copies. The reading is the one
    /// `[server.local_store_monitor]` takes. Absent writes whatever the free space.
    pub local_cache_min_free_bytes: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "'de: 'static"))]
pub struct CompositeSubStoreSettings {
    pub local: Option<LocalImmutableStoreSettings>,
    pub mode: String,
    pub remote: Option<RemoteStoreSettings>,
    pub replicated: Option<ReplicatedStoreSettings>,
    pub replication_mode: Option<ReplicationMode>,
}

#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "'de: 'static"))]
pub struct ImmutableStoreSettings {
    pub composite: Option<CompositeStoreSettings>,
    pub local: Option<LocalImmutableStoreSettings>,
    pub mode: String,
    pub remote: Option<RemoteStoreSettings>,
    pub replicated: Option<ReplicatedStoreSettings>,
}

/// The server's cap on a local store's delayed group flushes in flight, which keeps an operation
/// that touches every group from having all their index writes queue on the I/O pool at once.
pub const DEFAULT_MAX_PARALLEL_BACKGROUND_FLUSHES: usize = 16;

#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
pub struct LocalImmutableStoreSettings {
    pub compaction_delay: Option<usize>,
    pub eviction_delay: Option<usize>,
    pub flush_delay_seconds: u16,
    /// Filesystem location for the local store. When empty (the default), the
    /// server derives `<system temp dir>/lore-server` at startup so a stand
    /// alone server binary with no external config can run as-is.
    #[serde(default)]
    pub path: String,
    pub max_capacity: Option<usize>,
    pub max_size: Option<usize>,
    pub target_capacity_percentage: Option<usize>,
    pub target_size_percentage: Option<usize>,
    pub compaction_parallel_groups: Option<usize>,
    /// Most delayed group flushes of the store's index in flight at once, or `0` for no cap.
    /// Unset, the server caps them at [`DEFAULT_MAX_PARALLEL_BACKGROUND_FLUSHES`].
    pub max_parallel_background_flushes: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
pub struct LocalMutableStoreSettings {
    pub flush_delay_seconds: u16,
    /// Most delayed group flushes of the store's index in flight at once, or `0` for no cap.
    /// Unset, the server caps them at [`DEFAULT_MAX_PARALLEL_BACKGROUND_FLUSHES`].
    pub max_parallel_background_flushes: Option<usize>,
    /// Filesystem location for the local store. When empty (the default), the
    /// server derives `<system temp dir>/lore-server` at startup so a stand
    /// alone server binary with no external config can run as-is.
    #[serde(default)]
    pub path: String,
}

#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "'de: 'static"))]
pub struct MutableStoreSettings {
    pub local: Option<LocalMutableStoreSettings>,
    pub mode: String,
    pub remote: Option<RemoteStoreSettings>,
}

#[derive(Clone, Default, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
pub struct RemoteStoreSettings {
    pub auth_url: Option<String>,
    pub remote_url: String,
    /// Whether the immutable store checks each payload the upstream serves against its address.
    /// Off, it trusts the upstream and checks only a payload's sizes: clients check what they
    /// read, and a heal they ask for reaches the upstream.
    #[serde(default)]
    pub verify: bool,
    /// Congestion controller of the storage connections the store establishes to the upstream,
    /// which paces what the server sends there, such as the content it writes through: `bbr` or
    /// `cubic`. A connection to the upstream already established is reused as it is. Defaults to
    /// BBR.
    #[serde(default)]
    pub congestion_algorithm: CongestionAlgorithm,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ReplicatedStoreSettings {
    pub remote_url: String,
    pub certs: Option<CertificateSettings>,
    pub regenerate_retry: RetrySettings,
    /// The number of clients, each with its own connection to the remote. Every limit and
    /// transport setting below applies to each client separately.
    #[serde(default = "default_replicated_store_num_clients")]
    pub num_clients: NonZeroUsize,
    pub periodic_client_refresh_secs: NonZeroU64,
    #[serde(default = "default_quic_client_monitor_interval_secs")]
    pub client_metrics_interval_seconds: u64,
    /// how many inflight messages are allowed before we self-throttle
    pub client_message_limit: Option<usize>,
    pub client_max_reconnects: Option<u32>,
    pub max_bandwidth_bytes_per_second: Option<u64>,
    pub expected_rtt_ms: Option<u64>,
    /// Initial congestion window, in bytes, for a new connection to the remote's internal QUIC
    /// endpoint. This is also the minimum window carried over when a connection is periodically
    /// refreshed.
    #[serde(default = "default_peer_initial_cwnd_bytes")]
    pub initial_cwnd_bytes: InitialCwndBytes,
    /// Congestion controller of each connection a client establishes to the remote's internal QUIC
    /// endpoint, which paces what this server sends there, such as the content it replicates:
    /// `bbr` or `cubic`. Defaults to Cubic, which shrinks the window only on packet loss, so a
    /// connection that sits quiet between replication bursts keeps its window rather than having
    /// it drained.
    #[serde(default = "default_replicated_store_congestion_algorithm")]
    pub congestion_algorithm: CongestionAlgorithm,
    /// How long a response from the remote may take to start arriving after its request, which
    /// includes the remote's handling and the round trip, or to arrive once started, or a request
    /// may wait to be written, before the response is logged as slow. Unset, no response is
    /// logged. The log is rate limited; the response metrics record every response either way.
    pub slow_response_threshold_ms: Option<u64>,
}

fn default_replicated_store_congestion_algorithm() -> CongestionAlgorithm {
    CongestionAlgorithm::Cubic
}

fn default_replicated_store_num_clients() -> NonZeroUsize {
    NonZeroUsize::new(2).expect("2 is not zero")
}

#[derive(Copy, Clone, Default, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ReplicationMode {
    Read,
    Write,
    #[default]
    ReadWrite,
}

/// Lock-related settings
///
/// Settings for lock store configuration using dynamic plugin selection.
#[derive(Clone, Debug, Deserialize)]
//#[serde(deny_unknown_fields)]
pub struct LockStoreSettings {
    /// The lock store plugin mode (e.g., "dynamodb", "local")
    #[allow(dead_code)]
    pub mode: String,
    /// How often the causal lock store's reaper sweeps, in milliseconds.
    #[serde(
        default = "default_reap_interval_ms",
        deserialize_with = "bounded_interval_ms"
    )]
    pub reap_interval_ms: NonZeroU64,
    /// How often the causal lock store's item count is sampled into `latest.live_entries`, in
    /// milliseconds.
    #[serde(
        default = "default_sample_interval_ms",
        deserialize_with = "bounded_interval_ms"
    )]
    pub sample_interval_ms: NonZeroU64,
}

impl Default for LockStoreSettings {
    fn default() -> Self {
        Self {
            mode: String::new(),
            reap_interval_ms: DEFAULT_REAP_INTERVAL_MS,
            sample_interval_ms: DEFAULT_SAMPLE_INTERVAL_MS,
        }
    }
}

fn default_reap_interval_ms() -> NonZeroU64 {
    DEFAULT_REAP_INTERVAL_MS
}

fn default_sample_interval_ms() -> NonZeroU64 {
    DEFAULT_SAMPLE_INTERVAL_MS
}

/// Longest interval a lock store setting takes, in milliseconds: a day. A timer adds its
/// interval to the current instant, which panics past the clock's range, so a setting above this
/// is refused when the settings are read.
const MAX_LOCK_STORE_INTERVAL_MS: u64 = 24 * 60 * 60 * 1_000;

fn bounded_interval_ms<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<NonZeroU64, D::Error> {
    let interval = NonZeroU64::deserialize(deserializer)?;
    if interval.get() > MAX_LOCK_STORE_INTERVAL_MS {
        return Err(serde::de::Error::custom(format!(
            "{interval} milliseconds is more than the {MAX_LOCK_STORE_INTERVAL_MS} allowed"
        )));
    }
    Ok(interval)
}

/// Notification system configuration.
///
/// The `mode` field selects the notification backend:
/// - `"local"` (default) - In-process broadcast channels, no external dependencies
/// - Any other value - Looked up as a notification plugin in the `PluginRegistry`
///
/// Plugin-specific configuration is provided through the top-level `[plugins.<name>]`
/// section in the config file, not in this struct.
#[derive(Clone, Debug, Default, Deserialize)]
//#[serde(deny_unknown_fields)]
pub struct NotificationSettings {
    /// The notification backend mode. Defaults to "local" if not specified.
    #[serde(default = "default_notification_mode")]
    pub mode: String,
}

fn default_notification_mode() -> String {
    "local".to_string()
}
