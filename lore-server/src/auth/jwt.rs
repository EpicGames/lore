// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::DecodingKey;
use jsonwebtoken::Validation;
use jsonwebtoken::decode;
use jsonwebtoken::decode_header;
use serde::Deserialize;
use serde::Serialize;
use serde_with::OneOrMany;
use serde_with::formats::PreferMany;
use serde_with::serde_as;
use thiserror::Error;
use tracing::debug;
use tracing::warn;

use super::jwk::JWKServiceError;
use crate::auth::jwk::JWKService;
use crate::auth::jwk::JWKServiceSettings;
use crate::auth::jwk::JwkServiceImpl;
use crate::authnz::repository_authorizer::Action;
use crate::settings::AuthSettings;

/// From Lore protos, but cannot derive deserialize on external type
#[derive(Debug, Deserialize, Clone, Serialize, PartialEq)]
pub struct ResourcePermission {
    pub resource_id: String,
    pub permission: Vec<String>,
}

impl ResourcePermission {
    pub fn is_wildcard_resource(&self, wildcard: &str) -> bool {
        self.resource_id == wildcard
    }

    pub fn matches_resource(&self, resource_id: &str, wildcard: &str) -> bool {
        self.resource_id == resource_id || self.is_wildcard_resource(wildcard)
    }
}

/// The legacy `UrcAuthApi` resource shape: the default for the
/// `resource_id_template` setting and for the fixed matcher the legacy
/// readers use.
pub const DEFAULT_RESOURCE_ID_TEMPLATE: &str = "urc-{id}";
/// The legacy wildcard, the `resource_wildcard` setting's default.
pub const DEFAULT_RESOURCE_WILDCARD: &str = "urc-*";
/// The claim an issuer puts the user identity in when `sub` is not it.
pub const IDENTITY_CLAIM: &str = "identity";
/// The namespaced alias of [`IDENTITY_CLAIM`], for providers that require
/// namespaced custom claims.
pub const IDENTITY_CLAIM_NAMESPACED: &str = "https://lore.org/claims/identity";

/// Renders repository ids into resource names and matches grant entries
/// against them. The defaults reproduce the legacy `UrcAuthApi` shape for
/// backwards compatibility.
#[derive(Clone, Debug)]
pub struct ResourceMatcher {
    resource_id_template: String,
    resource_wildcard: String,
}

impl Default for ResourceMatcher {
    fn default() -> Self {
        Self::new(
            DEFAULT_RESOURCE_ID_TEMPLATE.to_string(),
            DEFAULT_RESOURCE_WILDCARD.to_string(),
        )
    }
}

impl ResourceMatcher {
    pub fn new(resource_id_template: String, resource_wildcard: String) -> Self {
        Self {
            resource_id_template,
            resource_wildcard,
        }
    }

    /// The resource name `repository` renders to under the template.
    pub fn resource_for(&self, repository: lore_base::types::RepositoryId) -> String {
        self.resource_id_template
            .replace("{id}", &repository.to_string())
    }

    /// Whether any entry matches `repository`, wildcard included.
    pub fn any_match(
        &self,
        resources: &[ResourcePermission],
        repository: lore_base::types::RepositoryId,
    ) -> bool {
        let resource_id = self.resource_for(repository);
        resources
            .iter()
            .any(|entry| entry.matches_resource(&resource_id, &self.resource_wildcard))
    }

    /// Whether some entry matching `repository` grants `action`. Any matching
    /// entry grants `read`. The per-question form of
    /// [`merged_permissions`](Self::merged_permissions): it visits the entries
    /// in place rather than building the merged set.
    pub fn permits(
        &self,
        resources: &[ResourcePermission],
        repository: lore_base::types::RepositoryId,
        action: Action,
    ) -> bool {
        let resource_id = self.resource_for(repository);
        resources
            .iter()
            .filter(|entry| entry.matches_resource(&resource_id, &self.resource_wildcard))
            .any(|entry| {
                action == crate::authnz::repository_authorizer::Action::Read
                    || entry
                        .permission
                        .iter()
                        .any(|granted| granted == action.as_str())
            })
    }

    /// The actions granted on `repository`, merged across every matching
    /// entry, wildcard included.
    pub fn merged_permissions(
        &self,
        resources: &[ResourcePermission],
        repository: lore_base::types::RepositoryId,
    ) -> Vec<String> {
        let resource_id = self.resource_for(repository);
        resources
            .iter()
            .filter(|entry| entry.matches_resource(&resource_id, &self.resource_wildcard))
            .flat_map(|entry| entry.permission.iter().cloned())
            .collect()
    }
}

/// The required set is `iss`, `sub`, `aud`, `exp`, `iat`.
#[serde_as]
#[derive(Debug, Deserialize, Clone, Serialize, PartialEq, Default)]
pub struct AuthorizationToken {
    #[serde(rename = "sub")]
    pub user_id: String,
    #[serde(rename = "iss")]
    pub issuer: String,
    #[serde(rename = "iat")]
    pub issued_at: u64,
    #[serde(rename = "exp")]
    pub expires: u64,
    #[serde_as(as = "OneOrMany<_, PreferMany>")]
    #[serde(rename = "aud")]
    pub audience: Vec<String>,
    pub env: Option<String>,
    pub name: Option<String>,
    pub preferred_username: Option<String>,
    pub client_id: Option<String>,
    pub resources: Option<Vec<ResourcePermission>>,
    pub groups: Option<Vec<String>>,
    pub is_service_account: Option<bool>,
    pub idp: Option<String>,
    /// Every claim the named fields do not consume, kept so configurable
    /// claim paths (`permission_claim = "realm_access.roles"`) can reach
    /// claims this struct does not name.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
    /// The caller's identity when the token carries it in the `identity`
    /// claim or its namespaced alias; `None` when `sub` is the identity.
    /// Resolved by the verifier, never decoded.
    #[serde(skip)]
    pub identity: Option<String>,
}

impl AuthorizationToken {
    /// The identity the caller is recorded and compared as: the `identity`
    /// claim where the token carries one, `sub` otherwise.
    pub fn identity(&self) -> &str {
        self.identity.as_deref().unwrap_or(&self.user_id)
    }

    /// Resolve a dotted claim path (`realm_access.roles`) against the named
    /// fields first and then [`extra`](Self::extra). The value is returned by
    /// clone: named fields are not stored as JSON values, so a borrowed
    /// return cannot cover them.
    pub fn claim_at(&self, dotted_path: &str) -> Option<serde_json::Value> {
        let mut segments = dotted_path.split('.');
        let root = self.root_claim(segments.next()?)?;
        segments.try_fold(root, |value, segment| value.get(segment).cloned())
    }

    /// The value of a single top-level claim. Named fields shadow `extra`,
    /// which mirrors decoding: a claim a named field consumes never lands in
    /// `extra`, so the named field is the only truth for it.
    fn root_claim(&self, claim: &str) -> Option<serde_json::Value> {
        use serde_json::json;

        match claim {
            "sub" => Some(json!(self.user_id)),
            "iss" => Some(json!(self.issuer)),
            "iat" => Some(json!(self.issued_at)),
            "exp" => Some(json!(self.expires)),
            "aud" => Some(json!(self.audience)),
            "env" => self.env.as_ref().map(|v| json!(v)),
            "name" => self.name.as_ref().map(|v| json!(v)),
            "preferred_username" => self.preferred_username.as_ref().map(|v| json!(v)),
            "client_id" => self.client_id.as_ref().map(|v| json!(v)),
            "resources" => self.resources.as_ref().map(|v| json!(v)),
            "groups" => self.groups.as_ref().map(|v| json!(v)),
            "is_service_account" => self.is_service_account.map(|v| json!(v)),
            "idp" => self.idp.as_ref().map(|v| json!(v)),
            other => self.extra.get(other).cloned(),
        }
    }
}

#[derive(Debug, Error)]
pub enum JwtVerifierError {
    #[error("JWT header does not contain a kid")]
    HeaderKIDMissing,
    #[error("JWT header could not be parsed")]
    KeyNotFound(#[from] JWKServiceError),
    #[error("JWT validation failed")]
    ValidationFailed(#[from] jsonwebtoken::errors::Error),
    #[error("JWT carries an empty or non-string value at the identity claim `{claim}`")]
    IdentityClaimMissing { claim: String },
    #[error("JWT header `typ` is absent or not an accepted type")]
    TypNotAccepted,
}

#[derive(Clone)]
pub struct JwtVerifier {
    /// The login issuer's keys, which verify every token that doesn't name the exchange
    /// issuer as `iss`.
    pub jwk_service: Arc<dyn JWKService>,
    /// The `iss` values the `jwk_service` keys may sign for. Two entries during an issuer's
    /// cutover, one otherwise (see [`AuthSettings::jwt_issuer`](crate::settings::AuthSettings)).
    pub jwt_issuer: Option<Vec<String>>,
    pub jwt_audience: Option<Vec<String>>,
    /// Accepted `typ` header values.
    /// `None` skips the check (see [`AuthSettings::jwt_typ`](crate::settings::AuthSettings)).
    pub jwt_typ: Option<Vec<String>>,
    /// A separate token exchange issuer, whose tokens only its own keys verify.
    pub exchange_issuer: Option<ExchangeIssuer>,
}

/// A token exchange issuer apart from the login issuer, which signs the partition-scoped
/// tokens with keys of its own. A token naming `issuer` as `iss` is verified against
/// `jwk_service` alone, and every other token against the login issuer's keys alone, so
/// neither signer can issue tokens in the other's name.
#[derive(Clone)]
pub struct ExchangeIssuer {
    pub issuer: String,
    pub jwk_service: Arc<dyn JWKService>,
}

impl ExchangeIssuer {
    /// The keys `issuer`'s discovery document names, fetched. `[server.auth.jwk].endpoint`
    /// names the login issuer's keys and never these: serving the login issuer's keys here
    /// would let it sign tokens in the exchange issuer's name.
    pub async fn discover(issuer: &str) -> Result<Self, JWKServiceError> {
        let issuer = issuer.to_string();
        let jwk_service = JwkServiceImpl::with_issuers(
            JWKServiceSettings::default(),
            Some(std::slice::from_ref(&issuer)),
        )?;
        jwk_service.fetch_new_keys(None).await?;
        Ok(ExchangeIssuer {
            issuer,
            jwk_service: Arc::new(jwk_service),
        })
    }
}

/// The keys a token is verified against and the `iss` values they may sign for.
#[derive(Clone, Copy)]
struct Signer<'a> {
    jwk_service: &'a dyn JWKService,
    issuers: Option<&'a [String]>,
}

/// The comparison form of a `typ` header value. RFC 7515 §4.1.9 makes the
/// value a media type, so it is case-insensitive and may omit the
/// `application/` prefix: `at+jwt`, `application/at+jwt` and `AT+JWT` are
/// all the same type. Nothing else is forgiven: surrounding whitespace is
/// not part of a media type, so ` at+jwt ` is not `at+jwt`.
fn normalize_typ(typ: &str) -> String {
    let typ = typ.to_ascii_lowercase();
    typ.strip_prefix("application/").unwrap_or(&typ).to_string()
}

/// Whether a verification failure could be the signing key's fault rather than the token's.
///
/// A key rotated under an unchanged key id presents exactly this way, and it is the only
/// failure worth re-fetching keys for: a token that has expired, or that names another
/// audience or issuer, fails identically against every key that could ever be served. That
/// distinction is what keeps an invalid token from being a way to ask for network work.
fn key_may_be_stale(error: &JwtVerifierError) -> bool {
    matches!(error, JwtVerifierError::ValidationFailed(inner) if matches!(
        inner.kind(),
        jsonwebtoken::errors::ErrorKind::InvalidSignature
            | jsonwebtoken::errors::ErrorKind::InvalidAlgorithm
    ))
}

/// Fetch `jwk_service`'s keys again each time they are older than `max_age`, until `shutdown`
/// is set. A fetch in flight at shutdown is dropped, which leaves the cache as it was.
/// `issuer` names the key set in the warning of a failed fetch.
async fn refresh_until_shutdown(
    jwk_service: &dyn JWKService,
    issuer: Option<&str>,
    max_age: Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            _ = shutdown.wait_for(|&stop| stop) => return,
            result = jwk_service.refresh_when_older_than(max_age) => {
                if let Err(error) = result {
                    warn!(
                        issuer,
                        ?error,
                        "Failed to refresh the key set. The cached keys stay accepted"
                    );
                }
            }
        }
    }
}

impl JwtVerifier {
    /// The verifier `auth` describes, with the login issuer's keys and those of a separate
    /// token exchange issuer fetched. Fails when either key set can't be resolved or fetched.
    pub async fn from_settings(auth: &AuthSettings) -> anyhow::Result<Self> {
        let jwk_service = JwkServiceImpl::with_issuers(
            auth.jwk.clone().unwrap_or_default(),
            Some(&auth.jwt_issuer),
        )?;
        jwk_service
            .fetch_new_keys(None)
            .await
            .context("fetching the keys of [server.auth] jwt_issuer")?;
        let exchange_issuer = match auth.separate_exchange_issuer() {
            Some(issuer) => Some(ExchangeIssuer::discover(issuer).await.with_context(|| {
                format!("fetching the keys of [server.auth.oidc] token_exchange_issuer {issuer}")
            })?),
            None => None,
        };
        Ok(JwtVerifier {
            jwk_service: Arc::new(jwk_service),
            jwt_issuer: Some(auth.jwt_issuer.clone()),
            jwt_audience: Some(auth.jwt_audience.clone()),
            jwt_typ: auth.jwt_typ.clone(),
            exchange_issuer,
        })
    }

    /// Fetch the key sets of the login issuer and of a separate token exchange issuer again
    /// each time they are older than `max_age`, until `shutdown` is set, so a key an issuer
    /// withdraws stops verifying tokens within `max_age`, or within 10 seconds when `max_age`
    /// is shorter. A failed fetch keeps the cached keys. Returns `Ok` at shutdown, and never
    /// earlier.
    pub async fn refresh_keys(
        self,
        max_age: Duration,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        let exchange = async {
            if let Some(exchange) = self.exchange_issuer.as_ref() {
                refresh_until_shutdown(
                    exchange.jwk_service.as_ref(),
                    Some(&exchange.issuer),
                    max_age,
                    shutdown.clone(),
                )
                .await;
            }
        };
        tokio::join!(
            refresh_until_shutdown(
                self.jwk_service.as_ref(),
                self.jwt_issuer
                    .as_deref()
                    .and_then(<[String]>::first)
                    .map(String::as_str),
                max_age,
                shutdown.clone()
            ),
            exchange
        );
        Ok(())
    }

    /// Verify a token, re-fetching the signing key once if the cached one looks stale.
    ///
    /// The retry is what makes a key rotated under an unchanged key id recoverable. Without
    /// it the cache holds a key for the id, every lookup is satisfied by it, and every token
    /// signed with the new material fails until the process restarts.
    pub async fn verify_token(&self, token: &str) -> Result<AuthorizationToken, JwtVerifierError> {
        let header = decode_header(token).map_err(JwtVerifierError::ValidationFailed)?;
        self.check_typ(&header)?;
        let kid = header.kid.ok_or(JwtVerifierError::HeaderKIDMissing)?;
        let signer = self.signer_for(token);

        let (key, alg) = signer
            .jwk_service
            .get_key(&kid)
            .await
            .map_err(JwtVerifierError::KeyNotFound)?;

        let stale_failure = match self.verify_token_internal(signer, token, &key, &alg) {
            Err(failure) if key_may_be_stale(&failure) => failure,
            result => return result,
        };

        // `None` covers both unchanged material and a declined fetch, so the original failure
        // stands rather than being re-derived from the same key.
        let Some((key, alg)) = signer
            .jwk_service
            .refresh_key(&kid)
            .await
            .map_err(JwtVerifierError::KeyNotFound)?
        else {
            return Err(stale_failure);
        };

        self.verify_token_internal(signer, token, &key, &alg)
    }

    /// The signer whose keys verify `token`: the exchange issuer's when the token names it as
    /// `iss`, the login issuer's otherwise. The unverified `iss` chooses the only keys that may
    /// verify the token, so a token signed by the other party fails its signature check.
    fn signer_for(&self, token: &str) -> Signer<'_> {
        match self.exchange_issuer.as_ref() {
            Some(exchange) if names_issuer(token, &exchange.issuer) => Signer {
                jwk_service: exchange.jwk_service.as_ref(),
                issuers: Some(std::slice::from_ref(&exchange.issuer)),
            },
            _ => Signer {
                jwk_service: self.jwk_service.as_ref(),
                issuers: self.jwt_issuer.as_deref(),
            },
        }
    }

    /// Verify a token using only the JWK cache, without any `.await`. `Ok(Some(_))` on
    /// success; `Err` when the token itself is at fault; `Ok(None)` when the cache cannot
    /// answer and the caller must fall back to the async [`verify_token`].
    ///
    /// A signature that does not match the cached key is `Ok(None)`, not `Err`: the cached
    /// key may be a rotated-out one, and only the async path can replace it. Reporting it as
    /// a failure here is what left a rotated key broken until restart even though the
    /// refresh existed.
    pub fn try_verify_token_cached(
        &self,
        token: &str,
    ) -> Result<Option<AuthorizationToken>, JwtVerifierError> {
        let header = decode_header(token).map_err(JwtVerifierError::ValidationFailed)?;
        self.check_typ(&header)?;
        let kid = header.kid.ok_or(JwtVerifierError::HeaderKIDMissing)?;
        let signer = self.signer_for(token);

        let Some((key, alg)) = signer.jwk_service.get_cached_key(&kid) else {
            return Ok(None);
        };

        match self.verify_token_internal(signer, token, &key, &alg) {
            Err(failure) if key_may_be_stale(&failure) => Ok(None),
            result => result.map(Some),
        }
    }

    fn verify_token_internal(
        &self,
        signer: Signer<'_>,
        token: &str,
        key: &DecodingKey,
        alg: &jsonwebtoken::Algorithm,
    ) -> Result<AuthorizationToken, JwtVerifierError> {
        let mut validation = Validation::new(*alg);
        if let Some(iss) = signer.issuers {
            validation.set_issuer(iss);
        }
        if let Some(aud) = self.jwt_audience.as_ref() {
            validation.set_audience(aud);
        }

        validation.validate_exp = true;

        debug!("Decoding JWT token");

        let token_data =
            decode::<AuthorizationToken>(token, key, &validation).map_err(|error| {
                if matches!(
                    error.kind(),
                    jsonwebtoken::errors::ErrorKind::ExpiredSignature
                ) {
                    debug!(error = ?error, "Allowable error decoding JWT token");
                } else {
                    warn!(error = ?error, "Unexpected error decoding JWT token");
                }
                JwtVerifierError::ValidationFailed(error)
            })?;

        debug!("Decoded user info: {:?}", token_data.claims);
        let mut claims = token_data.claims;
        claims.identity = resolve_identity(&claims)?;
        Ok(claims)
    }

    fn check_typ(&self, header: &jsonwebtoken::Header) -> Result<(), JwtVerifierError> {
        let Some(accepted) = self.jwt_typ.as_ref() else {
            return Ok(());
        };
        let presented = header.typ.as_deref().map(normalize_typ);
        let is_accepted = presented.is_some_and(|presented| {
            accepted
                .iter()
                .any(|accepted| normalize_typ(accepted) == presented)
        });
        if is_accepted {
            return Ok(());
        }
        warn!("Rejecting token: the `typ` header is absent or not an accepted type");
        Err(JwtVerifierError::TypNotAccepted)
    }
}

/// How every transport treats a bearer token, chosen once from `[server.auth]` and
/// `server.trust_unsigned_identity`.
#[derive(Clone, Default)]
pub enum TokenVerification {
    /// No `[server.auth]`: a bearer token is not required, and one that is present is not
    /// read.
    #[default]
    Ignore,
    /// `server.trust_unsigned_identity`: a bearer token is not required. One that is present
    /// is decoded by [`decode_unsigned_identity`], and only its claims are kept, so the
    /// caller is named but holds no verified token.
    TrustUnsigned,
    Verify(JwtVerifier),
}

impl TokenVerification {
    pub fn new(
        verifier: Option<JwtVerifier>,
        trust_unsigned_identity: bool,
    ) -> anyhow::Result<Self> {
        match (verifier, trust_unsigned_identity) {
            (Some(_), true) => anyhow::bail!(
                "trust_unsigned_identity applies only to a server without [server.auth]"
            ),
            (Some(verifier), false) => Ok(Self::Verify(verifier)),
            (None, true) => Ok(Self::TrustUnsigned),
            (None, false) => Ok(Self::Ignore),
        }
    }

    pub fn verifier(&self) -> Option<&JwtVerifier> {
        match self {
            Self::Verify(verifier) => Some(verifier),
            Self::Ignore | Self::TrustUnsigned => None,
        }
    }

    /// The startup log's description of the mode.
    pub fn describe(&self) -> &'static str {
        match self {
            Self::Ignore => "disabled",
            Self::TrustUnsigned => "disabled, trusting unsigned identity",
            Self::Verify(_) => "enabled",
        }
    }
}

/// Decode `token` without checking its signature, issuer, audience or expiry,
/// for `server.trust_unsigned_identity`. The claims still have to parse as an
/// [`AuthorizationToken`] and name an identity.
pub fn decode_unsigned_identity(token: &str) -> Result<AuthorizationToken, JwtVerifierError> {
    let header = decode_header(token)?;
    let mut validation = Validation::new(header.alg);
    validation.insecure_disable_signature_validation();
    validation.validate_aud = false;
    validation.validate_exp = false;
    validation.required_spec_claims.clear();
    let mut claims =
        decode::<AuthorizationToken>(token, &DecodingKey::from_secret(&[]), &validation)?.claims;
    claims.identity = resolve_identity(&claims)?;
    Ok(claims)
}

/// Whether the `iss` claim of `token` is `issuer`, read without checking anything about the
/// token. A token whose claims don't decode names no issuer.
///
/// Decodes the claims once and reads `iss`, borrowing where it can, rather than going through
/// `jsonwebtoken::decode`, which parses the header and the claims again: this runs on every
/// request of a deployment with a separate token exchange issuer.
fn names_issuer(token: &str, issuer: &str) -> bool {
    #[derive(Deserialize)]
    struct Claims<'a> {
        #[serde(borrow)]
        iss: Option<Cow<'a, str>>,
    }
    let Some(encoded) = token.split('.').nth(1) else {
        return false;
    };
    let Ok(claims) = URL_SAFE_NO_PAD.decode(encoded) else {
        return false;
    };
    serde_json::from_slice::<Claims<'_>>(&claims)
        .ok()
        .and_then(|claims| claims.iss)
        .is_some_and(|iss| iss == issuer)
}

/// The identity `claims` name: the first of `identity`, its namespaced alias
/// and `sub` the token carries, and only that one. `None` stands for `sub`,
/// which `user_id` holds. An empty or non-string value at the claim that
/// decides is an error; the rule does not fall through to the next claim.
fn resolve_identity(claims: &AuthorizationToken) -> Result<Option<String>, JwtVerifierError> {
    let refused = |claim: &str| {
        warn!(
            claim,
            "Rejecting token: the identity claim is empty or not a string"
        );
        Err(JwtVerifierError::IdentityClaimMissing {
            claim: claim.to_string(),
        })
    };
    let Some((claim, value)) = [IDENTITY_CLAIM, IDENTITY_CLAIM_NAMESPACED]
        .into_iter()
        .find_map(|claim| claims.extra.get(claim).map(|value| (claim, value)))
    else {
        return if claims.user_id.is_empty() {
            refused("sub")
        } else {
            Ok(None)
        };
    };
    match value {
        serde_json::Value::String(identity) if !identity.is_empty() => Ok(Some(identity.clone())),
        _ => refused(claim),
    }
}
