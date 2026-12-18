// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The command hook's behaviour, with `/bin/sh` as the program it runs.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use lore_base::runtime::LORE_CONTEXT;
use lore_base::test_util::TempDir;
use lore_base::types::Hash;
use lore_revision::lore::BranchId;
use lore_revision::lore::RepositoryId;
use lore_server::hooks::Hook;
use lore_server::hooks::HookContext;
use lore_server::hooks::HookDispatcher;
use lore_server::hooks::HookError;
use lore_server::hooks::HookFactory;
use lore_server::hooks::HookPoint;
use lore_server::hooks::HookRegistry;
use lore_server::hooks::HookSettings;
use lore_server::hooks::StatusCode;
use lore_server::hooks::command::CommandHookFactory;
use lore_server::hooks::context::METADATA_BRANCH_NAME;
use lore_server::hooks::context::METADATA_IS_SERVICE_ACCOUNT;

const SH: &str = "/bin/sh";

/// A `sh -c` script that writes its arguments after the first, each ended by a
/// NUL byte, to the file its first argument names.
const RECORD_ARGS: &str = "printf '%s\\0' \"$@\" > \"$0\"";

/// A `sh -c` script that writes its own process ID and that of a child it
/// starts to the file its first argument names, one per line, and waits for
/// the child.
const RECORD_PIDS_AND_WAIT: &str = "echo $$ > \"$0\"; sleep 30 & echo $! >> \"$0\"; wait";

const CORRELATION_ID: &str = "corr-7f3a";
const USER: &str = "user@example.com";
const REPOSITORY: [u8; 16] = [
    0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x0f, 0x1e, 0x2d, 0x3c, 0x4b, 0x5a, 0x69, 0x78,
];
const BRANCH: [u8; 16] = [
    0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32, 0x10, 0x00, 0x0a, 0xa0, 0x05, 0x50, 0xff, 0x11, 0xee,
];
const REVISION: [u8; 32] = [
    0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6, 0x07, 0x18, 0x29, 0x3a, 0x4b, 0x5c, 0x6d, 0x7e, 0x8f, 0x90,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
];

/// A TOML basic string holding `text`.
fn toml_str(text: &str) -> String {
    toml::Value::String(text.to_owned()).to_string()
}

/// A TOML array of basic strings holding `items`.
fn toml_strs<S: AsRef<str>>(items: &[S]) -> String {
    let items: Vec<String> = items.iter().map(|item| toml_str(item.as_ref())).collect();
    format!("[{}]", items.join(", "))
}

/// A `[[run]]` entry that runs `/bin/sh` with `args` at `points`, with the
/// further fields in `extra`.
fn entry<S: AsRef<str>>(points: &[&str], handler: &str, args: &[S], extra: &str) -> String {
    format!(
        "[[run]]\nhook_points = {}\nhandler = {}\nprogram = {}\nargs = {}\n{extra}\n",
        toml_strs(points),
        toml_str(handler),
        toml_str(SH),
        toml_strs(args),
    )
}

/// The `/bin/sh` arguments that run `script`, with `rest` as `$0`, `$1`, ...
fn script_args(script: &str, rest: &[&str]) -> Vec<String> {
    ["-c", script]
        .iter()
        .chain(rest)
        .map(|arg| (*arg).to_owned())
        .collect()
}

/// The `/bin/sh` arguments that record `args` to `out`, as [`RECORD_ARGS`]
/// writes them.
fn record_args(out: &Path, args: &[&str]) -> Vec<String> {
    let out = out.to_str().expect("the scratch path is UTF-8");
    let mut rest = vec![out];
    rest.extend_from_slice(args);
    script_args(RECORD_ARGS, &rest)
}

/// The arguments [`RECORD_ARGS`] wrote to `out`.
fn recorded(out: &Path) -> Vec<String> {
    let bytes = std::fs::read(out).expect("the program recorded its arguments");
    let text = String::from_utf8(bytes).expect("the arguments are UTF-8");
    let mut args: Vec<String> = text.split('\0').map(str::to_owned).collect();
    assert_eq!(
        args.pop().as_deref(),
        Some(""),
        "each argument ends with NUL"
    );
    args
}

/// Creates the command hook from the `[hooks.command]` table `settings`,
/// without `enabled`.
fn create(settings: &str) -> Result<Box<dyn Hook>, HookError> {
    let value: toml::Value = toml::from_str(settings).expect("the test's settings are TOML");
    CommandHookFactory.create(&value)
}

fn create_ok(settings: &str) -> Box<dyn Hook> {
    match create(settings) {
        Ok(hook) => hook,
        Err(error) => panic!("the settings are valid: {error}\n{settings}"),
    }
}

/// Lowercase hexadecimal, two digits per byte.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The inputs a hook context carries, as an RPC of the server sets them.
#[derive(Clone, Copy)]
struct Inputs {
    point: HookPoint,
    /// The hook point's name, as the settings and `{hook_point}` write it.
    point_name: &'static str,
    user: Option<&'static str>,
    branch: bool,
    revision: bool,
    revision_number: Option<u64>,
    branch_name: Option<&'static str>,
    is_service_account: Option<&'static str>,
    client_ip: Option<&'static str>,
}

impl Inputs {
    const fn bare(point: HookPoint, point_name: &'static str) -> Self {
        Self {
            point,
            point_name,
            user: None,
            branch: false,
            revision: false,
            revision_number: None,
            branch_name: None,
            is_service_account: None,
            client_ip: None,
        }
    }

    fn context(&self) -> HookContext {
        let mut builder = HookContext::builder()
            .correlation_id(CORRELATION_ID)
            .hook_point(self.point)
            .repository(RepositoryId::from(REPOSITORY));
        if let Some(user) = self.user {
            builder = builder.user(user);
        }
        if self.branch {
            builder = builder.branch(BranchId::from(BRANCH));
        }
        if self.revision {
            builder = builder.revision(Hash::from(REVISION));
        }
        if let Some(number) = self.revision_number {
            builder = builder.revision_number(number);
        }
        for (key, value) in [
            (METADATA_BRANCH_NAME, self.branch_name),
            (METADATA_IS_SERVICE_ACCOUNT, self.is_service_account),
            ("client_ip", self.client_ip),
        ] {
            if let Some(value) = value {
                builder = builder.metadata(key, value);
            }
        }
        builder.build()
    }
}

/// An argument for every placeholder, placeholders inside text, literal braces,
/// an empty argument, and text with a space.
const EVERY_PLACEHOLDER: &[&str] = &[
    "{hook_point}",
    "{correlation_id}",
    "{repository}",
    "{user}",
    "{branch}",
    "{revision}",
    "{revision_number}",
    "{metadata:branch_name}",
    "{metadata:is_service_account}",
    "{metadata:client_ip}",
    "point={hook_point};branch={branch}/{metadata:branch_name}#{revision_number}",
    "{{user}}",
    "}}{{",
    "",
    "two words",
];

/// The arguments [`EVERY_PLACEHOLDER`] renders as for `inputs`.
fn expected_args(inputs: &Inputs) -> Vec<String> {
    let branch = if inputs.branch {
        hex(&BRANCH)
    } else {
        String::new()
    };
    let revision = if inputs.revision {
        hex(&REVISION)
    } else {
        String::new()
    };
    let number = inputs
        .revision_number
        .map_or_default(|number| number.to_string());
    let name = inputs.branch_name.unwrap_or_default();
    vec![
        inputs.point_name.to_owned(),
        CORRELATION_ID.to_owned(),
        hex(&REPOSITORY),
        inputs.user.unwrap_or_default().to_owned(),
        branch.clone(),
        revision,
        number.clone(),
        name.to_owned(),
        inputs.is_service_account.unwrap_or_default().to_owned(),
        inputs.client_ip.unwrap_or_default().to_owned(),
        format!(
            "point={};branch={branch}/{name}#{number}",
            inputs.point_name
        ),
        "{user}".to_owned(),
        "}{".to_owned(),
        String::new(),
        "two words".to_owned(),
    ]
}

/// The revision number a push's post-handler sees: the branch's latest after the push.
const PUSHED_REVISION_NUMBER: u64 = 1_234_567_890_123;

/// The pre-handler inputs of each RPC that dispatches hooks, as its handler in
/// `lore-server/src/grpc/` builds them, by name.
fn rpc_inputs() -> Vec<(&'static str, Inputs)> {
    let push = Inputs {
        user: Some(USER),
        branch: true,
        revision: true,
        client_ip: Some("10.1.2.3"),
        ..Inputs::bare(HookPoint::BranchPush, "BranchPush")
    };
    let create = Inputs {
        user: Some(USER),
        branch: true,
        ..Inputs::bare(HookPoint::BranchCreate, "BranchCreate")
    };
    let delete = Inputs {
        user: Some(USER),
        branch: true,
        ..Inputs::bare(HookPoint::BranchDelete, "BranchDelete")
    };
    let v1 = |inputs: Inputs, is_service_account| Inputs {
        branch_name: Some("feature/x"),
        is_service_account: Some(is_service_account),
        ..inputs
    };
    let repository_create = Inputs {
        user: Some(USER),
        ..Inputs::bare(HookPoint::RepositoryCreate, "RepositoryCreate")
    };
    let obliterate = Inputs {
        user: Some(USER),
        ..Inputs::bare(HookPoint::Obliterate, "Obliterate")
    };
    vec![
        ("v1 BranchPush", v1(push, "false")),
        ("urc.rpc BranchPush", push),
        ("v1 BranchCreate", v1(create, "true")),
        ("urc.rpc BranchCreate", create),
        ("v1 BranchDelete", v1(delete, "false")),
        ("urc.rpc BranchDelete", delete),
        ("RepositoryCreate", repository_create),
        ("Obliterate", obliterate),
    ]
}

/// The post-handler inputs for an RPC's pre-handler `inputs`: a push sets the
/// revision number of the branch's latest revision after it.
fn post_inputs(inputs: Inputs) -> Inputs {
    match inputs.point {
        HookPoint::BranchPush => Inputs {
            revision_number: Some(PUSHED_REVISION_NUMBER),
            ..inputs
        },
        _ => inputs,
    }
}

const ALL_POINTS: &[&str] = &[
    "BranchPush",
    "BranchCreate",
    "BranchDelete",
    "RepositoryCreate",
    "Obliterate",
];

#[tokio::test]
async fn program_receives_every_placeholder_at_each_point_and_handler() {
    let dir = TempDir::new("command-hook-placeholders-");
    let pre_out = dir.child("pre");
    let post_out = dir.child("post");
    let hook = create_ok(&format!(
        "{}{}",
        entry(
            ALL_POINTS,
            "pre",
            &record_args(&pre_out, EVERY_PLACEHOLDER),
            ""
        ),
        entry(
            ALL_POINTS,
            "post",
            &record_args(&post_out, EVERY_PLACEHOLDER),
            ""
        ),
    ));
    for (rpc, inputs) in rpc_inputs() {
        hook.pre_handler(&inputs.context())
            .await
            .unwrap_or_else(|error| panic!("{rpc}: the pre program exits 0: {error}"));
        assert_eq!(recorded(&pre_out), expected_args(&inputs), "{rpc} pre");

        let post = post_inputs(inputs);
        hook.post_handler(&post.context())
            .await
            .unwrap_or_else(|error| panic!("{rpc}: the post program exits 0: {error}"));
        assert_eq!(recorded(&post_out), expected_args(&post), "{rpc} post");
    }
}

#[tokio::test]
async fn absent_inputs_render_as_empty_arguments_in_place() {
    let dir = TempDir::new("command-hook-absent-");
    let out = dir.child("args");
    let args = [
        "first",
        "{user}",
        "{branch}",
        "{revision}",
        "{revision_number}",
        "{metadata:not_set}",
        "a{user}{branch}{revision}{revision_number}{metadata:not_set}b",
        "last",
    ];
    let hook = create_ok(&entry(
        &["BranchPush"],
        "pre",
        &record_args(&out, &args),
        "",
    ));
    let ctx = Inputs::bare(HookPoint::BranchPush, "BranchPush").context();
    hook.pre_handler(&ctx).await.expect("the program exits 0");
    assert_eq!(recorded(&out), ["first", "", "", "", "", "", "ab", "last"]);
}

#[tokio::test]
async fn value_with_shell_syntax_reaches_the_program_as_one_unchanged_argument() {
    const VALUE: &str = "-rf 'single' \"double\"; $(touch dollar) `touch tick` * ?\nsecond line";
    let dir = TempDir::new("command-hook-quoting-");
    let out = dir.child("args");
    let args = [
        "{user}",
        "{correlation_id}",
        "{metadata:branch_name}",
        "name={metadata:branch_name}",
    ];
    let hook = create_ok(&entry(
        &["BranchPush"],
        "pre",
        &record_args(&out, &args),
        "",
    ));
    let ctx = HookContext::builder()
        .correlation_id(VALUE)
        .hook_point(HookPoint::BranchPush)
        .repository(RepositoryId::from(REPOSITORY))
        .user(VALUE)
        .metadata(METADATA_BRANCH_NAME, VALUE)
        .build();
    hook.pre_handler(&ctx).await.expect("the program exits 0");
    assert_eq!(
        recorded(&out),
        [VALUE, VALUE, VALUE, &format!("name={VALUE}")]
    );
}

fn push_context() -> HookContext {
    Inputs {
        user: Some(USER),
        branch: true,
        revision: true,
        ..Inputs::bare(HookPoint::BranchPush, "BranchPush")
    }
    .context()
}

/// Runs `script` as a `BranchPush` pre entry with the further fields `extra`.
async fn pre_run(script: &str, extra: &str) -> Result<(), HookError> {
    let hook = create_ok(&entry(
        &["BranchPush"],
        "pre",
        &script_args(script, &[]),
        extra,
    ));
    hook.pre_handler(&push_context()).await
}

#[tokio::test]
async fn exit_status_zero_allows() {
    let result = pre_run("printf 'ignored output'; exit 0", "").await;
    assert!(result.is_ok(), "{result:?}");
}

#[tokio::test]
async fn nonzero_exit_refuses_with_trimmed_stdout_and_configured_status() {
    for status in [
        StatusCode::PermissionDenied,
        StatusCode::FailedPrecondition,
        StatusCode::ResourceExhausted,
        StatusCode::InvalidArgument,
        StatusCode::Aborted,
        StatusCode::Internal,
        StatusCode::Unavailable,
    ] {
        let result = pre_run(
            "printf ' \\n\\t not on this branch \\n '; printf 'stderr' >&2; exit 3",
            &format!("refuse_status = {}", toml_str(&status.to_string())),
        )
        .await;
        match result {
            Err(HookError::Rejected {
                message,
                status: refused,
                ..
            }) => {
                assert_eq!(message, "not on this branch");
                assert_eq!(refused, status);
            }
            other => panic!("{status}: expected a refusal, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn refusal_message_replaces_invalid_utf8() {
    match pre_run("printf 'ok\\377ok'; exit 1", "").await {
        Err(HookError::Rejected { message, .. }) => assert_eq!(message, "ok\u{FFFD}ok"),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn nonzero_exit_without_output_refuses_with_default_status() {
    for script in ["exit 4", "printf ' \\n '; exit 255"] {
        match pre_run(script, "").await {
            Err(HookError::Rejected { status, .. }) => {
                assert_eq!(status, StatusCode::PermissionDenied, "{script}");
            }
            other => panic!("{script}: expected a refusal, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn refusal_message_is_the_first_kib_of_a_large_output() {
    let started = Instant::now();
    let result = pre_run(
        "head -c 4194304 /dev/zero | tr '\\0' x; exit 7",
        "timeout_ms = 20000",
    )
    .await;
    match result {
        Err(HookError::Rejected { message, .. }) => assert_eq!(message, "x".repeat(1024)),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the run took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn program_ended_by_a_signal_fails() {
    let result = pre_run("printf 'output'; kill -9 $$", "").await;
    assert!(
        matches!(result, Err(HookError::ExecutionFailed { .. })),
        "{result:?}"
    );
}

#[tokio::test]
async fn post_entry_nonzero_exit_is_an_error() {
    let hook = create_ok(&format!(
        "{}{}",
        entry(&["BranchPush"], "post", &script_args("exit 9", &[]), ""),
        entry(&["BranchCreate"], "post", &script_args("exit 0", &[]), ""),
    ));
    let push = push_context();
    assert!(hook.post_handler(&push).await.is_err());
    let create = Inputs::bare(HookPoint::BranchCreate, "BranchCreate").context();
    assert!(hook.post_handler(&create).await.is_ok());
}

#[tokio::test]
async fn program_removed_after_startup_fails() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("command-hook-removed-");
    let program = dir.child("program");
    std::fs::write(&program, "#!/bin/sh\nexit 0\n").expect("write the program");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
        .expect("make the program executable");
    let settings = format!(
        "[[run]]\nhook_points = [\"BranchPush\"]\nhandler = \"pre\"\nprogram = {}\n",
        toml_str(program.to_str().expect("UTF-8 path"))
    );
    let hook = create_ok(&settings);
    std::fs::remove_file(&program).expect("remove the program");
    let result = hook.pre_handler(&push_context()).await;
    assert!(
        matches!(result, Err(HookError::ExecutionFailed { .. })),
        "{result:?}"
    );
}

#[tokio::test]
async fn argument_rendering_a_nul_byte_fails() {
    let dir = TempDir::new("command-hook-nul-");
    let out = dir.child("args");
    let hook = create_ok(&entry(
        &["BranchPush"],
        "pre",
        &record_args(&out, &["value={metadata:branch_name}"]),
        "",
    ));
    let ctx = HookContext::builder()
        .correlation_id(CORRELATION_ID)
        .hook_point(HookPoint::BranchPush)
        .repository(RepositoryId::from(REPOSITORY))
        .metadata(METADATA_BRANCH_NAME, "before\0after")
        .build();
    let result = hook.pre_handler(&ctx).await;
    assert!(
        matches!(result, Err(HookError::ExecutionFailed { .. })),
        "{result:?}"
    );
    assert!(!out.exists(), "the program did not run");
}

/// Waits up to five seconds for `condition`, checking every 10 ms.
async fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "{what} within 5 seconds");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The process IDs [`RECORD_PIDS_AND_WAIT`] or another script wrote to `file`, one per line.
fn pids(file: &Path) -> Vec<i32> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim().parse().expect("a process ID"))
        .collect()
}

/// Whether no process `pid` is running: `kill(pid, 0)` fails with `ESRCH`, or,
/// on Linux, the process has ended and waits to be reaped by a parent outside
/// the test.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_gone(pid: i32) -> bool {
    // SAFETY: `kill` takes no pointers.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    }
    is_zombie(pid)
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(") ")
            .is_some_and(|(_, rest)| rest.starts_with('Z'))
    })
}

#[cfg(target_os = "macos")]
fn is_zombie(_pid: i32) -> bool {
    false
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn assert_all_gone(pids: &[i32]) {
    for &pid in pids {
        wait_for(&format!("process {pid} ends"), || is_gone(pid)).await;
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn assert_times_out(run: impl Future<Output = Result<(), HookError>>, timeout: Duration) {
    let started = Instant::now();
    let result = run.await;
    let elapsed = started.elapsed();
    assert!(
        matches!(result, Err(HookError::Timeout { .. })),
        "{result:?}"
    );
    assert!(
        elapsed >= timeout && elapsed < timeout + Duration::from_secs(2),
        "the run ended after {elapsed:?}, with a timeout of {timeout:?}"
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn timeout_kills_the_program_and_its_child() {
    let dir = TempDir::new("command-hook-timeout-");
    let file = dir.child("pids");
    let path = file.to_str().expect("UTF-8 path");
    let hook = create_ok(&entry(
        &["BranchPush"],
        "pre",
        &script_args(RECORD_PIDS_AND_WAIT, &[path]),
        "timeout_ms = 500",
    ));
    assert_times_out(
        hook.pre_handler(&push_context()),
        Duration::from_millis(500),
    )
    .await;
    let pids = pids(&file);
    assert_eq!(pids.len(), 2, "the program and its child started");
    assert_all_gone(&pids).await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn timeout_kills_a_child_holding_the_output_after_the_program_exits() {
    let dir = TempDir::new("command-hook-held-output-");
    let file = dir.child("pids");
    let path = file.to_str().expect("UTF-8 path");
    let hook = create_ok(&entry(
        &["BranchPush"],
        "pre",
        &script_args("sleep 30 & echo $! > \"$0\"; exit 0", &[path]),
        "timeout_ms = 500",
    ));
    assert_times_out(
        hook.pre_handler(&push_context()),
        Duration::from_millis(500),
    )
    .await;
    let pids = pids(&file);
    assert_eq!(pids.len(), 1, "the child started");
    assert_all_gone(&pids).await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn dropping_the_run_kills_the_program_and_its_child() {
    let dir = TempDir::new("command-hook-dropped-");
    let file = dir.child("pids");
    let path = file.to_str().expect("UTF-8 path");
    let hook = create_ok(&entry(
        &["BranchPush"],
        "pre",
        &script_args(RECORD_PIDS_AND_WAIT, &[path]),
        "timeout_ms = 20000",
    ));
    let ctx = push_context();
    let mut run = hook.pre_handler(&ctx);
    let deadline = Instant::now() + Duration::from_secs(5);
    while pids(&file).len() < 2 {
        assert!(
            Instant::now() < deadline,
            "the program and its child start within 5 seconds"
        );
        tokio::select! {
            result = &mut run => panic!("the run ended before it was dropped: {result:?}"),
            () = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
    drop(run);
    assert_all_gone(&pids(&file)).await;
}

/// A valid entry with `fields` in place of its own `handler`, `timeout_ms`,
/// `refuse_status` and `args`.
fn entry_with(fields: &str) -> String {
    format!(
        "[[run]]\nhook_points = [\"BranchPush\"]\nprogram = {}\n{fields}\n",
        toml_str(SH)
    )
}

#[track_caller]
fn assert_refused(settings: &str) {
    match create(settings) {
        Err(HookError::ConfigError { .. }) => {}
        Err(other) => panic!("expected a configuration error, got {other:?}\n{settings}"),
        Ok(_) => panic!("expected a configuration error, the hook was created\n{settings}"),
    }
}

/// A `[[run]]` entry for `program`, otherwise valid.
fn program_entry(program: &Path) -> String {
    format!(
        "[[run]]\nhook_points = [\"BranchPush\"]\nhandler = \"pre\"\nprogram = {}\n",
        toml_str(program.to_str().expect("UTF-8 path"))
    )
}

#[test]
fn startup_refuses_a_relative_program_path() {
    assert_refused(&program_entry(Path::new("bin/sh")));
}

#[test]
fn startup_refuses_a_missing_program() {
    let dir = TempDir::new("command-hook-missing-");
    assert_refused(&program_entry(&dir.child("missing")));
}

#[test]
fn startup_refuses_a_directory_as_program() {
    let dir = TempDir::new("command-hook-directory-");
    assert_refused(&program_entry(dir.path()));
}

#[test]
fn startup_refuses_a_program_without_execute_permission() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new("command-hook-not-executable-");
    let program: PathBuf = dir.child("program");
    std::fs::write(&program, "#!/bin/sh\nexit 0\n").expect("write the program");
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o644))
        .expect("set the program's mode");
    assert_refused(&program_entry(&program));
}

#[test]
fn startup_refuses_an_unknown_field_in_the_table() {
    assert_refused(&format!("unknown = 1\n{}", entry_with("handler = \"pre\"")));
}

#[test]
fn startup_refuses_an_unknown_field_in_an_entry() {
    assert_refused(&entry_with("handler = \"pre\"\nunknown = 1"));
}

#[test]
fn startup_refuses_an_unknown_hook_point() {
    for name in ["BranchPull", "branchpush", ""] {
        assert_refused(&entry(&[name], "pre", &[] as &[&str], ""));
    }
}

#[test]
fn startup_refuses_a_pre_entry_at_a_point_without_pre_handlers() {
    for points in [&["Lock"][..], &["StorageUsage"], &["BranchPush", "Lock"]] {
        assert_refused(&entry(points, "pre", &[] as &[&str], ""));
    }
}

#[test]
fn startup_refuses_an_unknown_handler() {
    assert_refused(&entry_with("handler = \"during\""));
}

#[test]
fn startup_refuses_a_missing_required_field() {
    assert_refused("max_concurrent = 4");
    assert_refused(&entry_with(""));
    assert_refused(&format!(
        "[[run]]\nhandler = \"pre\"\nprogram = {}\n",
        toml_str(SH)
    ));
    assert_refused("[[run]]\nhook_points = [\"BranchPush\"]\nhandler = \"pre\"\n");
}

#[test]
fn startup_refuses_an_unknown_refuse_status() {
    for name in ["NOT_FOUND", "permission_denied", "OK"] {
        assert_refused(&entry_with(&format!(
            "handler = \"pre\"\nrefuse_status = {}",
            toml_str(name)
        )));
    }
}

#[test]
fn startup_refuses_refuse_status_on_a_post_entry() {
    assert_refused(&entry_with(
        "handler = \"post\"\nrefuse_status = \"PERMISSION_DENIED\"",
    ));
}

#[test]
fn startup_refuses_an_unknown_placeholder() {
    for arg in ["{nope}", "a{users}b", "{metadata}", "{}"] {
        assert_refused(&entry(&["BranchPush"], "pre", &[arg], ""));
    }
}

#[test]
fn startup_refuses_an_empty_metadata_key() {
    assert_refused(&entry(&["BranchPush"], "pre", &["x={metadata:}"], ""));
}

#[test]
fn startup_refuses_an_unmatched_brace() {
    for arg in ["{user", "user}", "{", "}", "{{user}", "a}b{user}"] {
        assert_refused(&entry(&["BranchPush"], "pre", &[arg], ""));
    }
}

#[test]
fn startup_refuses_a_second_entry_for_a_point_and_handler() {
    let none: &[&str] = &[];
    assert_refused(&format!(
        "{}{}",
        entry(&["BranchPush", "BranchCreate"], "post", none, ""),
        entry(&["Obliterate", "BranchCreate"], "post", none, ""),
    ));
    assert_refused(&entry(&["BranchPush", "BranchPush"], "pre", none, ""));
}

#[test]
fn startup_refuses_a_nul_byte_in_an_argument_or_the_program() {
    for arg in ["a\0b", "{user}\0"] {
        assert_refused(&entry(&["BranchPush"], "pre", &[arg], ""));
    }
    assert_refused(&program_entry(Path::new("/bin/s\0h")));
}

#[test]
fn startup_refuses_timeout_ms_out_of_range() {
    for timeout in [0, 30_001] {
        assert_refused(&entry_with(&format!(
            "handler = \"pre\"\ntimeout_ms = {timeout}"
        )));
    }
}

#[test]
fn startup_refuses_max_concurrent_out_of_range() {
    for limit in [0, 1025] {
        assert_refused(&format!(
            "max_concurrent = {limit}\n{}",
            entry_with("handler = \"pre\"")
        ));
    }
}

#[test]
fn startup_refuses_an_empty_run() {
    assert_refused("run = []");
}

#[test]
fn startup_refuses_empty_hook_points() {
    assert_refused(&entry(&[], "pre", &[] as &[&str], ""));
}

#[test]
fn startup_accepts_the_range_bounds_and_one_entry_per_point_and_handler() {
    let none: &[&str] = &[];
    for limit in [1, 1024] {
        for timeout in [1, 30_000] {
            create_ok(&format!(
                "max_concurrent = {limit}\n{}",
                entry_with(&format!("handler = \"pre\"\ntimeout_ms = {timeout}"))
            ));
        }
    }
    create_ok(&format!(
        "{}{}{}",
        entry(ALL_POINTS, "pre", none, "refuse_status = \"UNAVAILABLE\""),
        entry(ALL_POINTS, "post", none, ""),
        "",
    ));
    create_ok(&format!(
        "{}{}",
        entry(&["BranchPush"], "pre", none, ""),
        entry(&["BranchCreate"], "pre", none, ""),
    ));
}

/// `[hooks.command]` as the registry receives it, enabled or not, with `settings`.
fn command_table(enabled: bool, settings: &str) -> HashMap<String, HookSettings> {
    HashMap::from([(
        "command".to_owned(),
        HookSettings {
            enabled,
            config: toml::from_str(settings).expect("the test's settings are TOML"),
        },
    )])
}

fn command_registry() -> HookRegistry {
    let mut registry = HookRegistry::new();
    registry.register_hook(Box::new(CommandHookFactory));
    registry
}

#[tokio::test]
async fn disabled_or_absent_table_creates_no_hook_and_runs_nothing() {
    let dir = TempDir::new("command-hook-disabled-");
    let out = dir.child("ran-{hook_point}");
    let out = out.to_str().expect("UTF-8 path");
    let settings = entry(ALL_POINTS, "pre", &script_args(": > \"$0\"", &[out]), "");
    let registry = command_registry();

    for (case, hooks) in [
        ("absent", HashMap::new()),
        ("disabled", command_table(false, &settings)),
        (
            "disabled with invalid settings",
            command_table(false, &format!("unknown = 1\n{settings}")),
        ),
    ] {
        let hooks = registry
            .create_enabled_hooks(&hooks)
            .unwrap_or_else(|error| panic!("{case}: {error}"));
        assert!(hooks.is_empty(), "{case}: no hook is created");
        let dispatcher = HookDispatcher::from_hooks_default(hooks);
        for inputs in rpc_inputs().iter().map(|(_, inputs)| inputs) {
            dispatcher
                .dispatch_pre(inputs.point, &inputs.context())
                .await
                .unwrap_or_else(|error| panic!("{case}: {error}"));
        }
    }
    assert_eq!(
        std::fs::read_dir(dir.path()).expect("read scratch").count(),
        0,
        "no program ran"
    );

    let hooks = registry
        .create_enabled_hooks(&command_table(true, &settings))
        .expect("the enabled table is valid");
    let dispatcher = HookDispatcher::from_hooks_default(hooks);
    dispatcher
        .dispatch_pre(HookPoint::BranchPush, &push_context())
        .await
        .expect("the program exits 0");
    assert!(
        dir.child("ran-BranchPush").exists(),
        "the enabled table's program ran"
    );
}

fn as_set(points: &[HookPoint]) -> HashSet<HookPoint> {
    points.iter().copied().collect()
}

#[tokio::test]
async fn hook_points_are_every_entry_point_and_each_handler_runs_only_its_entries() {
    let dir = TempDir::new("command-hook-points-");
    let marker = |handler: &str| {
        let path = dir.child(&format!("{handler}-{{hook_point}}"));
        script_args(": > \"$0\"", &[path.to_str().expect("UTF-8 path")])
    };
    let hook = create_ok(&format!(
        "{}{}",
        entry(&["BranchPush", "BranchCreate"], "pre", &marker("pre"), ""),
        entry(&["BranchCreate", "Obliterate"], "post", &marker("post"), ""),
    ));
    assert_eq!(
        as_set(hook.hook_points()),
        as_set(&[
            HookPoint::BranchPush,
            HookPoint::BranchCreate,
            HookPoint::Obliterate
        ])
    );
    assert_eq!(hook.hook_points().len(), 3, "each point once");

    let dispatcher = HookDispatcher::from_hooks_default(vec![("command".to_owned(), hook)]);
    let execution =
        lore_server::util::setup_execution("test", CORRELATION_ID.to_owned(), USER.to_owned());
    LORE_CONTEXT
        .scope(execution, async {
            for (_, inputs) in rpc_inputs() {
                dispatcher
                    .dispatch_pre(inputs.point, &inputs.context())
                    .await
                    .expect("the pre program exits 0");
                dispatcher.spawn_post(inputs.point, inputs.context());
            }
            for name in ["post-BranchCreate", "post-Obliterate"] {
                wait_for(&format!("{name} is written"), || dir.child(name).exists()).await;
            }
        })
        .await;
    let mut written: Vec<String> = std::fs::read_dir(dir.path())
        .expect("read scratch")
        .map(|entry| {
            entry
                .expect("a scratch entry")
                .file_name()
                .into_string()
                .expect("UTF-8 name")
        })
        .collect();
    written.sort();
    assert_eq!(
        written,
        [
            "post-BranchCreate",
            "post-Obliterate",
            "pre-BranchCreate",
            "pre-BranchPush"
        ]
    );
}

#[tokio::test]
async fn handler_without_an_entry_at_a_point_runs_nothing() {
    let dir = TempDir::new("command-hook-no-entry-");
    let marker = |handler: &str| {
        let path = dir.child(&format!("{handler}-{{hook_point}}"));
        script_args(": > \"$0\"", &[path.to_str().expect("UTF-8 path")])
    };
    let hook = create_ok(&format!(
        "{}{}",
        entry(&["BranchPush"], "pre", &marker("pre"), ""),
        entry(&["BranchDelete"], "post", &marker("post"), ""),
    ));
    let delete = Inputs::bare(HookPoint::BranchDelete, "BranchDelete").context();
    hook.pre_handler(&delete)
        .await
        .expect("no pre entry at BranchDelete");
    hook.post_handler(&push_context())
        .await
        .expect("no post entry at BranchPush");
    assert_eq!(
        std::fs::read_dir(dir.path()).expect("read scratch").count(),
        0,
        "no program ran"
    );
}

#[tokio::test]
async fn handler_without_an_entry_at_a_point_allocates_nothing() {
    let none: &[&str] = &[];
    let hook = create_ok(&format!(
        "{}{}",
        entry(&["BranchPush"], "pre", none, ""),
        entry(&["BranchDelete"], "post", none, ""),
    ));
    let delete = Inputs::bare(HookPoint::BranchDelete, "BranchDelete").context();
    let push = push_context();
    for handler in ["pre", "post"] {
        let counting = lore_base::allocator::count_allocations();
        let before = lore_base::allocator::thread_allocation_count();
        let result = match handler {
            "pre" => hook.pre_handler(&delete).await,
            _ => hook.post_handler(&push).await,
        };
        let allocations = lore_base::allocator::thread_allocation_count() - before;
        drop(counting);
        result.unwrap_or_else(|error| panic!("{handler}: {error}"));
        assert_eq!(allocations, 0, "the {handler} handler allocated");
    }
}

#[test]
fn pre_handler_timeout_is_the_longest_pre_timeout_plus_100_ms() {
    let none: &[&str] = &[];
    let hook = create_ok(&format!(
        "{}{}{}",
        entry(&["BranchPush"], "pre", none, "timeout_ms = 300"),
        entry(&["BranchCreate"], "pre", none, "timeout_ms = 700"),
        entry(&["BranchPush"], "post", none, "timeout_ms = 20000"),
    ));
    assert_eq!(hook.pre_handler_timeout(), Some(Duration::from_millis(800)));
    let post_only = create_ok(&entry(&["BranchPush"], "post", none, ""));
    assert_eq!(post_only.pre_handler_timeout(), None);
}

#[tokio::test]
async fn dispatcher_waits_for_a_pre_run_longer_than_its_default_timeout() {
    let hook = create_ok(&entry(
        &["BranchPush"],
        "pre",
        &script_args("sleep 1.3", &[]),
        "timeout_ms = 2500",
    ));
    let dispatcher = HookDispatcher::from_hooks_default(vec![("command".to_owned(), hook)]);
    assert!(dispatcher.pre_handler_timeout() < Duration::from_millis(1300));
    dispatcher
        .dispatch_pre(HookPoint::BranchPush, &push_context())
        .await
        .expect("the program exits 0 within its entry's timeout");
}

#[tokio::test]
async fn runs_beyond_max_concurrent_do_not_overlap() {
    let dir = TempDir::new("command-hook-serial-");
    let log = dir.child("log");
    let hook = create_ok(&format!(
        "max_concurrent = 1\n{}",
        entry(
            &["BranchPush"],
            "pre",
            &script_args(
                "echo start >> \"$0\"; sleep 0.2; echo end >> \"$0\"",
                &[log.to_str().expect("UTF-8 path")]
            ),
            ""
        )
    ));
    let ctx = push_context();
    let (first, second) = tokio::join!(hook.pre_handler(&ctx), hook.pre_handler(&ctx));
    first.expect("the first run exits 0");
    second.expect("the second run exits 0");
    assert_eq!(
        std::fs::read_to_string(&log).expect("the runs wrote the log"),
        "start\nend\nstart\nend\n"
    );
}

#[tokio::test]
async fn run_waiting_for_a_slot_past_its_timeout_times_out() {
    let dir = TempDir::new("command-hook-slot-");
    let started = dir.child("started");
    let hook = create_ok(&format!(
        "max_concurrent = 1\n{}{}",
        entry(
            &["BranchPush"],
            "post",
            &script_args(
                ": > \"$0\"; sleep 1",
                &[started.to_str().expect("UTF-8 path")]
            ),
            ""
        ),
        entry(
            &["BranchCreate"],
            "pre",
            &script_args("exit 0", &[]),
            "timeout_ms = 200"
        ),
    ));
    let push = push_context();
    let create = Inputs::bare(HookPoint::BranchCreate, "BranchCreate").context();
    let (holder, waiter) = tokio::join!(hook.post_handler(&push), async {
        wait_for("the post run starts", || started.exists()).await;
        hook.pre_handler(&create).await
    });
    holder.expect("the post run exits 0");
    assert!(
        matches!(waiter, Err(HookError::Timeout { .. })),
        "{waiter:?}"
    );
}

/// The `warn` events the command hook logged, by their fields.
fn warnings(logs: &crate::log_capture::CapturedLogs) -> Vec<serde_json::Value> {
    logs.lines()
        .into_iter()
        .filter(|line| line["level"] == "WARN")
        .map(|line| line["fields"].clone())
        .collect()
}

#[tokio::test]
async fn timeout_logs_the_standard_error_read_before_it() {
    let (logs, _guard) = crate::log_capture::CapturedLogs::start_at(tracing::Level::WARN);
    let result = pre_run("printf 'partial failure' >&2; sleep 30", "timeout_ms = 300").await;
    assert!(
        matches!(result, Err(HookError::Timeout { .. })),
        "{result:?}"
    );
    let warnings = warnings(&logs);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["result"], "timeout");
    assert_eq!(warnings[0]["stderr"], "partial failure");
}

#[tokio::test]
async fn warning_records_the_exit_code_or_the_signal() {
    let (logs, _guard) = crate::log_capture::CapturedLogs::start_at(tracing::Level::WARN);
    pre_run("exit 3", "")
        .await
        .expect_err("a nonzero exit refuses");
    pre_run("kill -9 $$", "")
        .await
        .expect_err("a program ended by a signal fails");
    let warnings = warnings(&logs);
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert_eq!(warnings[0]["exit_status"], 3);
    assert!(warnings[0].get("signal").is_none(), "{warnings:?}");
    assert!(warnings[1].get("exit_status").is_none(), "{warnings:?}");
    assert_eq!(warnings[1]["signal"], 9);
}

mod runs_counter {
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::InMemoryMetricExporter;
    use opentelemetry_sdk::metrics::PeriodicReader;
    use opentelemetry_sdk::metrics::SdkMeterProvider;
    use opentelemetry_sdk::metrics::data::AggregatedMetrics;
    use opentelemetry_sdk::metrics::data::MetricData;

    use super::*;

    /// The value of each data point of `lore.hooks.command.runs`, by its
    /// `hook_point`, `handler` and `result` labels.
    fn runs(provider: &SdkMeterProvider, exporter: &InMemoryMetricExporter) -> Vec<(String, u64)> {
        provider.force_flush().expect("flush metrics");
        let snapshots = exporter.get_finished_metrics().expect("exported metrics");
        let metric = snapshots
            .last()
            .expect("a metrics snapshot")
            .scope_metrics()
            .flat_map(|scope| scope.metrics())
            .find(|metric| metric.name() == "lore.hooks.command.runs")
            .expect("the runs counter was exported");
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
            panic!("the runs counter is not a u64 sum: {:?}", metric.data());
        };
        let label = |point: &opentelemetry_sdk::metrics::data::SumDataPoint<u64>, key: &str| {
            point
                .attributes()
                .find(|attribute| attribute.key.as_str() == key)
                .map_or_else(String::new, |attribute| attribute.value.to_string())
        };
        let mut points: Vec<(String, u64)> = sum
            .data_points()
            .map(|point| {
                (
                    format!(
                        "{}/{}/{}",
                        label(point, "hook_point"),
                        label(point, "handler"),
                        label(point, "result")
                    ),
                    point.value(),
                )
            })
            .collect();
        points.sort();
        points
    }

    #[tokio::test]
    async fn counts_each_run_by_point_handler_and_result() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let script = "case $0 in allow) exit 0;; refuse) exit 1;; *) kill -9 $$;; esac";
        let value: toml::Value = toml::from_str(&format!(
            "{}{}{}",
            entry(
                &["BranchPush"],
                "pre",
                &script_args(script, &["{metadata:outcome}"]),
                "",
            ),
            entry(
                &["BranchDelete"],
                "pre",
                &script_args("sleep 30", &[]),
                "timeout_ms = 200",
            ),
            entry(&["BranchCreate"], "post", &script_args("exit 0", &[]), ""),
        ))
        .expect("the test's settings are TOML");
        let hook =
            CommandHookFactory::create_with_meter(&value, provider.meter("command_hook_test"))
                .expect("the settings are valid");

        for (outcome, count) in [("allow", 1), ("refuse", 2), ("fail", 3)] {
            let ctx = HookContext::builder()
                .correlation_id(CORRELATION_ID)
                .hook_point(HookPoint::BranchPush)
                .repository(RepositoryId::default())
                .metadata("outcome", outcome)
                .build();
            for _ in 0..count {
                let _ = hook.pre_handler(&ctx).await;
            }
        }
        let delete = Inputs::bare(HookPoint::BranchDelete, "BranchDelete").context();
        for _ in 0..4 {
            let _ = hook.pre_handler(&delete).await;
        }
        let create = Inputs::bare(HookPoint::BranchCreate, "BranchCreate").context();
        hook.post_handler(&create)
            .await
            .expect("the post program exits 0");

        assert_eq!(
            runs(&provider, &exporter),
            [
                ("BranchCreate/post/allowed".to_owned(), 1),
                ("BranchDelete/pre/timeout".to_owned(), 4),
                ("BranchPush/pre/allowed".to_owned(), 1),
                ("BranchPush/pre/failed".to_owned(), 3),
                ("BranchPush/pre/refused".to_owned(), 2),
            ]
        );
    }
}

/// A post entry at `Lock` and `StorageUsage` renders the user agent and their metadata keys.
#[tokio::test]
async fn post_entries_at_lock_and_storage_usage_render_their_inputs() {
    use lore_server::hooks::context::*;

    let dir = TempDir::new("command-hook-usage-");
    let out = dir.child("args");
    let args = [
        "{hook_point}",
        "{user}",
        "{user_agent}",
        "{metadata:lock_count}",
        "{metadata:caller}",
        "{metadata:storage_protocol}",
        "{metadata:get_count}",
    ];
    let hook = create_ok(&entry(
        &["Lock", "StorageUsage"],
        "post",
        &record_args(&out, &args),
        "",
    ));
    assert_eq!(
        as_set(hook.hook_points()),
        as_set(&[HookPoint::Lock, HookPoint::StorageUsage])
    );
    let base = |point| {
        HookContext::builder()
            .correlation_id(CORRELATION_ID)
            .hook_point(point)
            .repository(RepositoryId::from(REPOSITORY))
            .user(USER)
            .user_agent(Some("lore-cli/1.2 (linux)"))
    };

    let lock = base(HookPoint::Lock)
        .branch(BranchId::from(BRANCH))
        .metadata(METADATA_LOCK_COUNT, "3")
        .metadata(METADATA_CALLER, "admin@example.com")
        .build();
    hook.post_handler(&lock).await.expect("the program exits 0");
    assert_eq!(
        recorded(&out),
        [
            "Lock",
            USER,
            "lore-cli/1.2 (linux)",
            "3",
            "admin@example.com",
            "",
            ""
        ]
    );

    let usage = base(HookPoint::StorageUsage)
        .metadata(METADATA_STORAGE_PROTOCOL, STORAGE_PROTOCOL_GRPC)
        .metadata(METADATA_GET_COUNT, "12")
        .build();
    hook.post_handler(&usage)
        .await
        .expect("the program exits 0");
    assert_eq!(
        recorded(&out),
        [
            "StorageUsage",
            USER,
            "lore-cli/1.2 (linux)",
            "",
            "",
            "lore.storage.v1",
            "12"
        ]
    );
}

#[tokio::test]
async fn an_absent_user_agent_renders_as_an_empty_argument() {
    let dir = TempDir::new("command-hook-no-user-agent-");
    let out = dir.child("args");
    let hook = create_ok(&entry(
        &["BranchPush"],
        "pre",
        &record_args(&out, &["a{user_agent}b", "{user_agent}"]),
        "",
    ));
    let ctx = Inputs::bare(HookPoint::BranchPush, "BranchPush").context();
    hook.pre_handler(&ctx).await.expect("the program exits 0");
    assert_eq!(recorded(&out), ["ab", ""]);
}
