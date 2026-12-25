// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-FileCopyrightText: 2026 yuhina0515
// SPDX-License-Identifier: MIT
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use clap::Args;
use clap::Subcommand;
use lore::auth::LoreAuthClearArgs;
use lore::auth::LoreAuthListArgs;
use lore::auth::LoreAuthLocalUserInfoArgs;
use lore::auth::LoreAuthLogoutArgs;
use lore::auth::LoreAuthUserInfoArgs;
use lore::call_delegation::run_command;
use lore::interface::LoreArray;
use lore::interface::LoreAuthLoginInteractiveArgs;
use lore::interface::LoreAuthLoginWithTokenArgs;
use lore::interface::LoreEvent;
use lore::interface::LoreEventCallback;
use lore::interface::LoreGlobalArgs;
use lore::interface::LoreString;
use parking_lot::Mutex;

#[derive(Clone)]
struct CollectedIdentity {
    auth_url: String,
    resource: String,
    user_id: String,
    authorized_domains: String,
    expires: u64,
    token: String,
}

use crate::cli::EventCallbackExt;
use crate::cli::EventCallbackFn;
use crate::cli::output_formatter;
use crate::cli::secret_from_flag_or_env;
use crate::println;
use crate::styling::CommonStyles;
use crate::util;

#[derive(Args)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub command: AuthCommands,
}

#[derive(Args)]
pub struct AuthLoginArgs {
    /// Token type for non-interactive login (e.g. "api-key", "eg1", "lore")
    #[clap(long = "token-type")]
    token_type: Option<String>,
    /// Token value for non-interactive login (requires --token-type). Read from
    /// `LORE_TOKEN` when omitted. Unsafe: a value given here is visible to other users
    /// in the process table and is kept in the shell history
    #[clap(long = "token")]
    token: Option<String>,
    /// Log in as this confidential client registered with the identity provider,
    /// authenticating with its client secret
    #[clap(
        long = "client-id",
        value_parser = clap::builder::NonEmptyStringValueParser::new(),
        conflicts_with_all = ["token_type", "token"]
    )]
    client_id: Option<String>,
    /// Client secret for --client-id. Read from `LORE_CLIENT_SECRET` when omitted.
    /// Unsafe: a value given here is visible to other users in the process table and
    /// is kept in the shell history
    #[clap(long = "client-secret", requires = "client_id")]
    client_secret: Option<String>,
    /// Auth service URL with scheme (e.g. `ucs-auth://auth.example.com`).
    /// Required when logging in with `--token` outside a repository without a remote-url.
    #[clap(long = "auth-url")]
    auth_url: Option<String>,
    /// Server URL
    #[clap(value_name = "remote-url")]
    remote_url: Option<String>,
    /// Avoid opening a browser to login
    #[clap(long = "no-browser")]
    no_browser: bool,
    /// Keep the stored login instead of logging in again while its session is valid
    #[clap(long = "reuse-session", conflicts_with_all = ["token_type", "token", "client_id"])]
    reuse_session: bool,
}

#[derive(Args)]
pub struct AuthLogoutCliArgs {
    /// Auth service URL (omit to use current repository's auth URL)
    #[clap(long = "auth-url", value_name = "auth-url")]
    auth_url: Option<String>,
    /// Resource ID to remove a specific authorization (e.g. "urc-{id}")
    #[clap(long, value_name = "resource")]
    resource: Option<String>,
    /// User ID to remove (omit to remove all identities)
    #[clap(long, value_name = "user-id")]
    user_id: Option<String>,
}

#[derive(Args)]
pub struct AuthListArgs {
    /// Include cached tokens in the output
    #[clap(long = "with-token")]
    with_token: bool,
}

#[derive(Args)]
pub struct AuthInfoCliArgs {
    /// User IDs to resolve (omit for current user)
    #[clap(value_name = "user-id")]
    user_ids: Vec<String>,
    /// Include cached identity tokens in the output
    #[clap(long = "with-identity-token", alias = "with-token")]
    with_identity_token: bool,
    /// Include the current repository's access token in the output
    #[clap(long = "with-access-token")]
    with_access_token: bool,
    /// Include the claims of the current repository's access token in the output
    #[clap(long = "with-claims")]
    with_claims: bool,
}

#[derive(Subcommand)]
pub enum AuthCommands {
    /// Authenticate the CLI
    Login(AuthLoginArgs),

    /// Display identity information for the current user or specified user IDs
    Info(AuthInfoCliArgs),

    /// List all stored authentication identities
    List(AuthListArgs),

    /// Remove stored authentication and authorization tokens
    Logout(AuthLogoutCliArgs),

    /// Clear all stored authentication data
    Clear,
}

pub const TOKEN_VAR: &str = "LORE_TOKEN";
pub const CLIENT_SECRET_VAR: &str = "LORE_CLIENT_SECRET";

pub fn handle_login_command(globals: LoreGlobalArgs, args: &AuthLoginArgs) -> u8 {
    let remote_url = LoreString::from(&args.remote_url);

    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::AuthUrl(data) => {
                println!(
                    "Login at: {}{}{}",
                    CommonStyles::LINK,
                    data.url.as_str(),
                    anstyle::Reset
                );
                if !data.user_code.as_str().is_empty() {
                    println!("Code: {}", data.user_code.as_str());
                }
            }
            LoreEvent::Complete(data) if data.status == 0 => {
                println!(
                    "{}Authentication successful{}",
                    CommonStyles::SUCCESS,
                    anstyle::Reset
                );
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    if let Some(client_id) = args.client_id.as_deref() {
        let Some(client_secret) = secret_from_flag_or_env(
            "--client-secret",
            args.client_secret.as_deref(),
            CLIENT_SECRET_VAR,
        ) else {
            crate::eprintln!(
                "--client-id requires a client secret: set {CLIENT_SECRET_VAR}, or pass --client-secret"
            );
            return 1;
        };
        let args = LoreAuthLoginWithTokenArgs {
            remote_url,
            token: LoreString::default(),
            token_type: LoreString::default(),
            auth_url: args.auth_url.as_deref().into(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
        };
        run_command(globals, args.into(), callback) as u8
    } else if let Some(token_type) = args.token_type.as_deref()
        && let Some(token) = secret_from_flag_or_env("--token", args.token.as_deref(), TOKEN_VAR)
    {
        let args = LoreAuthLoginWithTokenArgs {
            remote_url,
            token: token.into(),
            token_type: LoreString::from(token_type),
            auth_url: args.auth_url.as_deref().into(),
            client_id: LoreString::default(),
            client_secret: LoreString::default(),
        };
        run_command(globals, args.into(), callback) as u8
    } else if args.token_type.is_some() || args.token.is_some() {
        crate::eprintln!(
            "Both --token-type and --token (or {TOKEN_VAR}) are required for non-interactive login"
        );
        1
    } else {
        let args = LoreAuthLoginInteractiveArgs {
            remote_url,
            no_browser: if args.no_browser { 1 } else { 0 },
            reuse_session: args.reuse_session.into(),
        };
        run_command(globals, args.into(), callback) as u8
    }
}

/// Resolves user IDs to display names via the auth identity info API.
///
/// Groups identities by auth endpoint, batches user IDs per endpoint, and
/// resolves them in a single call per endpoint. Returns a map from `user_id`
/// to display name.
fn resolve_identity_names(
    globals: &LoreGlobalArgs,
    identities: &[CollectedIdentity],
) -> HashMap<String, String> {
    let mut names: HashMap<String, String> = HashMap::new();

    // Group unique user IDs by auth endpoint
    let mut endpoint_ids: HashMap<String, Vec<String>> = HashMap::new();
    for identity in identities {
        endpoint_ids
            .entry(identity.auth_url.clone())
            .or_default()
            .push(identity.user_id.clone());
    }

    // Deduplicate user IDs per endpoint
    for ids in endpoint_ids.values_mut() {
        ids.sort();
        ids.dedup();
    }

    for (endpoint, ids) in &endpoint_ids {
        let names_store: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
        let names_cb = names_store.clone();

        // Sub-operation callback; safe to ignore error events.
        let callback: lore::interface::LoreEventCallback =
            Some(Box::new(move |event: &LoreEvent| {
                if let LoreEvent::AuthUserInfo(data) = event {
                    names_cb
                        .lock()
                        .insert(data.id.to_string(), data.name.to_string());
                }
            }));

        let args = LoreAuthLocalUserInfoArgs {
            auth_endpoint: LoreString::from(endpoint.as_str()),
            user_ids: LoreArray::from_vec(
                ids.iter().map(|s| LoreString::from(s.as_str())).collect(),
            ),
            with_identity_token: 0,
            with_access_token: 0,
            with_claims: 0,
        };

        run_command(globals.clone(), args.into(), callback);

        if let Ok(resolved) = Arc::try_unwrap(names_store) {
            for (id, name) in resolved.into_inner() {
                names.insert(id, name);
            }
        }
    }

    names
}

pub fn handle_list_command(globals: LoreGlobalArgs, cli_args: &AuthListArgs) -> u8 {
    let with_token = cli_args.with_token;

    // In JSON mode, stream events directly
    if let Some(callback) = output_formatter() {
        let args = LoreAuthListArgs {
            with_token: u8::from(with_token),
        };
        return run_command(globals, args.into(), callback) as u8;
    }

    // Collect identity events first so we can resolve names before printing
    let collected: Arc<Mutex<Vec<CollectedIdentity>>> = Arc::new(Mutex::new(vec![]));
    let collected_clone = collected.clone();

    let callback: lore::interface::LoreEventCallback = Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::AuthIdentity(data) => {
                collected_clone.lock().push(CollectedIdentity {
                    auth_url: data.auth_url.to_string(),
                    resource: data.resource.to_string(),
                    user_id: data.user_id.to_string(),
                    authorized_domains: data.authorized_domains.to_string(),
                    expires: data.expires,
                    token: data.token.to_string(),
                });
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    );

    let args = LoreAuthListArgs {
        with_token: u8::from(with_token),
    };
    let status = run_command(globals.clone(), args.into(), callback) as u8;

    let identities = collected.lock().clone();
    let names = resolve_identity_names(&globals, &identities);

    for data in &identities {
        println!(
            "{}Auth URL:{} {}",
            CommonStyles::HEADERS,
            anstyle::Reset,
            data.auth_url.as_str()
        );
        if !data.resource.is_empty() {
            println!(
                "  {}Resource:{} {}",
                CommonStyles::HEADERS,
                anstyle::Reset,
                data.resource.as_str()
            );
        }
        let user_id = &data.user_id;
        if let Some(name) = names.get(user_id) {
            println!(
                "  {}User:{} {} ({})",
                CommonStyles::HEADERS,
                anstyle::Reset,
                name,
                user_id
            );
        } else {
            println!(
                "  {}User ID:{} {}",
                CommonStyles::HEADERS,
                anstyle::Reset,
                user_id
            );
        }
        if !data.authorized_domains.is_empty() {
            println!(
                "  {}Domains:{} {}",
                CommonStyles::HEADERS,
                anstyle::Reset,
                data.authorized_domains.as_str()
            );
        }
        if data.expires > 0
            && let Some(time) = util::rfc2822_display(data.expires)
        {
            println!(
                "  {}Expires:{} {time}",
                CommonStyles::HEADERS,
                anstyle::Reset
            );
        }
        if !data.token.is_empty() {
            println!(
                "  {}Token:{} {}",
                CommonStyles::HEADERS,
                anstyle::Reset,
                data.token.as_str()
            );
        }
    }

    status
}

pub fn handle_logout_command(globals: LoreGlobalArgs, args: &AuthLogoutCliArgs) -> u8 {
    let dry_run = globals.dry_run();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::Complete(data) if data.status == 0 => {
                println!(
                    "{}{}{}",
                    CommonStyles::SUCCESS,
                    if dry_run {
                        "Would log out"
                    } else {
                        "Logged out"
                    },
                    anstyle::Reset
                );
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let api_args = LoreAuthLogoutArgs {
        auth_url: LoreString::from(&args.auth_url),
        resource: args.resource.clone().into(),
        user_id: LoreString::from(&args.user_id),
    };

    run_command(globals, api_args.into(), callback) as u8
}

pub fn handle_clear_command(globals: LoreGlobalArgs) -> u8 {
    let dry_run = globals.dry_run();
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::Complete(data) if data.status == 0 => {
                println!(
                    "{}{}{}",
                    CommonStyles::SUCCESS,
                    if dry_run {
                        "Would clear the auth store"
                    } else {
                        "Auth store cleared"
                    },
                    anstyle::Reset
                );
            }
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let args = LoreAuthClearArgs::default();

    run_command(globals, args.into(), callback) as u8
}

pub fn handle_info_command(globals: LoreGlobalArgs, args: &AuthInfoCliArgs) -> u8 {
    let token_ids = Mutex::new(HashSet::new());
    let callback = output_formatter().unwrap_or(Some(
        (Box::new(move |event: &LoreEvent| match event {
            LoreEvent::AuthUserInfo(data) => {
                if token_ids.lock().contains(data.id.as_str()) {
                    return;
                }
                println!(
                    "{}ID:{} {}",
                    CommonStyles::HEADERS,
                    anstyle::Reset,
                    data.id.as_str()
                );
                println!(
                    "{}Name:{} {}",
                    CommonStyles::HEADERS,
                    anstyle::Reset,
                    data.name.as_str()
                );
            }
            LoreEvent::AuthUserToken(user_token) => {
                token_ids.lock().insert(user_token.id.to_string());
                println!(
                    "{}ID:{} {}",
                    CommonStyles::HEADERS,
                    anstyle::Reset,
                    user_token.id.as_str()
                );
                println!(
                    "{}Name:{} {}",
                    CommonStyles::HEADERS,
                    anstyle::Reset,
                    user_token.name.as_str()
                );
                println!(
                    "{}Username:{} {}",
                    CommonStyles::HEADERS,
                    anstyle::Reset,
                    user_token.preferred_username.as_str()
                );
                if user_token.flag_service_account != 0 {
                    println!("Service account");
                }
                if user_token.expires > 0
                    && let Some(time) = util::rfc2822_display(user_token.expires)
                {
                    println!("{}Expires:{} {time}", CommonStyles::HEADERS, anstyle::Reset);
                }
                if user_token.refresh_expires > 0
                    && let Some(time) = util::rfc2822_display(user_token.refresh_expires)
                {
                    println!(
                        "{}Refreshable until:{} {time}",
                        CommonStyles::HEADERS,
                        anstyle::Reset
                    );
                } else if user_token.refreshable != 0 {
                    println!("Refreshable");
                }
                if !user_token.token.is_empty() {
                    println!(
                        "{}Token:{} {}",
                        CommonStyles::HEADERS,
                        anstyle::Reset,
                        user_token.token.as_str()
                    );
                }
            }
            LoreEvent::AuthIdentity(data) => {
                if !data.token.is_empty() {
                    println!(
                        "{}Access Token:{} {}",
                        CommonStyles::HEADERS,
                        anstyle::Reset,
                        data.token.as_str()
                    );
                }
                if !data.claims.is_empty() {
                    println!(
                        "{}Access Token Claims:{}\n{}",
                        CommonStyles::HEADERS,
                        anstyle::Reset,
                        pretty_json(data.claims.as_str())
                    );
                }
            }
            LoreEvent::Complete(_) => {}
            LoreEvent::Maintenance(data) => {
                util::handle_maintenance_event(data);
            }
            _ => (),
        }) as EventCallbackFn)
            .with_defaults(),
    ));

    let api_args = LoreAuthLocalUserInfoArgs {
        auth_endpoint: LoreString::default(),
        user_ids: LoreArray::from_vec(
            args.user_ids
                .iter()
                .map(|s| LoreString::from(s.as_str()))
                .collect(),
        ),
        with_identity_token: u8::from(args.with_identity_token),
        with_access_token: u8::from(args.with_access_token),
        with_claims: u8::from(args.with_claims),
    };

    run_command(globals, api_args.into(), callback) as u8
}

/// `json` indented for reading, or as given when it does not parse.
fn pretty_json(json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(json)
        .and_then(|value| serde_json::to_string_pretty(&value))
        .unwrap_or_else(|_| json.to_string())
}

pub fn handle_auth_commands(cmd: &AuthCommands, globals: LoreGlobalArgs) -> u8 {
    match cmd {
        AuthCommands::Login(args) => handle_login_command(globals, args),
        AuthCommands::Info(args) => handle_info_command(globals, args),
        AuthCommands::List(args) => handle_list_command(globals, args),
        AuthCommands::Logout(args) => handle_logout_command(globals, args),
        AuthCommands::Clear => handle_clear_command(globals),
    }
}

/// Looks up the names of `user_ids`, keyed by user id. The map is empty when `user_ids` is empty.
/// A failed lookup returns the names resolved before it failed.
pub fn resolve_user_ids(
    globals: LoreGlobalArgs,
    user_ids: Vec<LoreString>,
) -> HashMap<String, String> {
    resolve_user_ids_with(globals, user_ids, |globals, args, callback| {
        run_command(globals, args.into(), callback)
    })
}

#[lore_macro::test_pub]
fn resolve_user_ids_with(
    globals: LoreGlobalArgs,
    user_ids: Vec<LoreString>,
    run: impl FnOnce(LoreGlobalArgs, LoreAuthUserInfoArgs, LoreEventCallback) -> i32,
) -> HashMap<String, String> {
    // The library reads an empty list as a request for the current user.
    if user_ids.is_empty() {
        return HashMap::default();
    }
    let auth_args = LoreAuthUserInfoArgs {
        user_ids: LoreArray::from_vec(user_ids),
    };

    let auth_data: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::default()));

    let auth_data_clone = auth_data.clone();
    // Sub-operation callback, private so that its events stay out of the command's output,
    // including `--json`. Safe to ignore error events.
    let callback: LoreEventCallback = Some(Box::new(move |event: &LoreEvent| match event {
        LoreEvent::AuthUserInfo(data) => {
            auth_data_clone
                .lock()
                .insert(data.id.to_string(), data.name.to_string());
        }
        LoreEvent::Maintenance(data) => {
            util::handle_maintenance_event(data);
        }
        _ => (),
    }));

    // A failed lookup still keeps the names the library resolved before it failed.
    run(globals, auth_args, callback);

    match Arc::try_unwrap(auth_data) {
        Ok(auth_data) => auth_data.into_inner(),
        Err(_) => HashMap::default(),
    }
}
