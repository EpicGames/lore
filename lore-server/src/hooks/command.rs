// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The command hook, which runs an external program at hook points with the
//! hook's inputs as its arguments.
//!
//! The `[hooks.command]` settings table configures it. Each `[[hooks.command.run]]`
//! entry names the hook points and the handler, `pre` or `post`, at which its
//! program runs. A pre entry's program allows the operation with exit status 0
//! and refuses it with any other exit status.
//!
//! The dispatcher calls both handlers at every point that has an entry of
//! either kind. A handler without an entry at the point returns `Ok` at once
//! and allocates nothing.
//!
//! On Linux and macOS the program leads its own process group, and a run that
//! times out or is dropped before the program and its output end kills the
//! whole group. On Windows only the program itself is killed.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io;
use std::ops::RangeInclusive;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::process::Stdio;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use futures::future::BoxFuture;
use lore_revision::util::to_hex_str;
use lore_telemetry::InstrumentProvider;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Counter;
use opentelemetry::metrics::Meter;
use serde::Deserialize;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::process::Child;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tracing::debug;
use tracing::warn;

use crate::hooks::context::HookContext;
use crate::hooks::registry::HookRegistrationContext;
use crate::hooks::registry::HookRegistry;
use crate::hooks::traits::Hook;
use crate::hooks::traits::HookError;
use crate::hooks::traits::HookFactory;
use crate::hooks::traits::HookPoint;
use crate::hooks::traits::StatusCode;

/// The name of the hook and of its settings table, `[hooks.command]`.
const NAME: &str = "command";

/// The bytes of a program's standard output and standard error that a run
/// keeps. A run reads and discards the rest, so the program never blocks on a
/// full pipe.
const OUTPUT_EXCERPT_LIMIT: usize = 1024;

/// The size of the buffer a run discards output past the excerpt through.
const DISCARD_BUFFER_SIZE: usize = 8 * 1024;

/// The time [`Hook::pre_handler_timeout`] adds to the longest pre entry timeout,
/// so that an entry's own timeout ends a run before the dispatcher's does, and
/// the run is counted and logged.
const PRE_HANDLER_TIMEOUT_GRACE: Duration = Duration::from_millis(100);

/// The status codes a pre entry's `refuse_status` can name.
const REFUSE_STATUSES: [StatusCode; 7] = [
    StatusCode::PermissionDenied,
    StatusCode::FailedPrecondition,
    StatusCode::ResourceExhausted,
    StatusCode::InvalidArgument,
    StatusCode::Aborted,
    StatusCode::Internal,
    StatusCode::Unavailable,
];

/// Registers the command hook's factory.
pub fn register(registry: &mut HookRegistry, _ctx: &HookRegistrationContext) {
    registry.register_hook(Box::new(CommandHookFactory));
}

/// Creates the command hook from its `[hooks.command]` settings.
pub struct CommandHookFactory;

impl CommandHookFactory {
    /// As [`HookFactory::create`], with the run counter built from `meter`.
    #[lore_macro::test_pub]
    fn create_with_meter(config: &toml::Value, meter: Meter) -> Result<Box<dyn Hook>, HookError> {
        let settings: Settings = config
            .clone()
            .try_into()
            .map_err(|error| config_error(error.to_string().trim_end()))?;
        let runs = HooksInstrumentProvider { meter }.counter("command.runs");
        Ok(Box::new(CommandHook::new(settings, runs)?))
    }
}

impl HookFactory for CommandHookFactory {
    fn name(&self) -> &'static str {
        NAME
    }

    /// Parses and checks the settings, checks each entry's program, and builds
    /// the run counter. Every refusal is [`HookError::ConfigError`].
    fn create(&self, config: &toml::Value) -> Result<Box<dyn Hook>, HookError> {
        Self::create_with_meter(config, lore_telemetry::meter(HOOKS_NAMESPACE))
    }
}

/// The telemetry namespace of the server's hooks.
const HOOKS_NAMESPACE: &str = "lore.hooks";

/// The instruments of the command hook.
struct HooksInstrumentProvider {
    meter: Meter,
}

impl InstrumentProvider for HooksInstrumentProvider {
    fn namespace(&self) -> &'static str {
        HOOKS_NAMESPACE
    }

    fn meter(&self) -> Meter {
        self.meter.clone()
    }
}

/// The `[hooks.command]` settings table.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default = "default_max_concurrent")]
    max_concurrent: usize,
    run: Vec<EntrySettings>,
}

/// One `[[hooks.command.run]]` entry.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EntrySettings {
    hook_points: Vec<String>,
    handler: Handler,
    program: PathBuf,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
    refuse_status: Option<String>,
}

/// The programs that run at once across all entries when `max_concurrent` is
/// not set.
const DEFAULT_MAX_CONCURRENT: usize = 32;

/// The values `max_concurrent` may take.
const MAX_CONCURRENT_RANGE: RangeInclusive<usize> = 1..=1024;

/// An entry's `timeout_ms` when it is not set.
const DEFAULT_TIMEOUT_MS: u64 = 5000;

/// The values an entry's `timeout_ms` may take.
const TIMEOUT_MS_RANGE: RangeInclusive<u64> = 1..=30_000;

fn default_max_concurrent() -> usize {
    DEFAULT_MAX_CONCURRENT
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// The handler an entry runs its program in.
#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Handler {
    Pre,
    Post,
}

impl Handler {
    fn as_str(self) -> &'static str {
        match self {
            Handler::Pre => "pre",
            Handler::Post => "post",
        }
    }
}

/// How a run ended, as the run counter's `result` label records it.
#[derive(Clone, Copy)]
enum Outcome {
    Allowed,
    Refused,
    Failed,
    Timeout,
}

impl Outcome {
    const ALL: [Outcome; 4] = [
        Outcome::Allowed,
        Outcome::Refused,
        Outcome::Failed,
        Outcome::Timeout,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Outcome::Allowed => "allowed",
            Outcome::Refused => "refused",
            Outcome::Failed => "failed",
            Outcome::Timeout => "timeout",
        }
    }
}

/// A part of an argument: literal text, or a hook input a placeholder names.
#[derive(Clone)]
enum Piece {
    Literal(Box<str>),
    HookPoint,
    CorrelationId,
    Repository,
    User,
    UserAgent,
    Branch,
    Revision,
    RevisionNumber,
    Metadata(Box<str>),
}

/// An argument as parsed at startup.
#[derive(Clone)]
enum Arg {
    /// Text without placeholders, passed as is.
    Literal(Box<str>),
    /// Text with placeholders, rendered for each run.
    Template(Box<[Piece]>),
}

/// The program an entry runs and how its result is read.
#[derive(Clone)]
struct Program {
    path: PathBuf,
    args: Box<[Arg]>,
    /// The render buffer's capacity: the longest template argument's
    /// [`template_capacity`]. Zero without template arguments.
    render_capacity: usize,
    timeout: Duration,
    /// The status a pre entry refuses with. Unused by a post entry.
    refuse_status: StatusCode,
}

/// The program to run for one hook point and handler, with its run counter
/// label sets, one per [`Outcome`].
struct Entry {
    point: HookPoint,
    handler: Handler,
    program: Program,
    labels: [[KeyValue; 3]; 4],
}

/// A hook that runs the configured program at each of its entries' points.
struct CommandHook {
    entries: Box<[Entry]>,
    /// Each point that has a pre or a post entry, once.
    points: Box<[HookPoint]>,
    pre_handler_timeout: Option<Duration>,
    permits: Semaphore,
    runs: Counter<u64>,
}

impl CommandHook {
    fn new(settings: Settings, runs: Counter<u64>) -> Result<Self, HookError> {
        if !MAX_CONCURRENT_RANGE.contains(&settings.max_concurrent) {
            return Err(config_error(format!(
                "max_concurrent must be from {} to {}",
                MAX_CONCURRENT_RANGE.start(),
                MAX_CONCURRENT_RANGE.end()
            )));
        }
        if settings.run.is_empty() {
            return Err(config_error("run must have at least one entry"));
        }
        let mut entries: Vec<Entry> = Vec::new();
        for (index, entry) in settings.run.into_iter().enumerate() {
            let (points, handler, program) = parse_entry(entry)
                .map_err(|message| config_error(format!("run[{index}]: {message}")))?;
            for point in points {
                if entries
                    .iter()
                    .any(|e| e.point == point && e.handler == handler)
                {
                    return Err(config_error(format!(
                        "run[{index}]: a second {} entry for {point}",
                        handler.as_str()
                    )));
                }
                let point_label = KeyValue::new("hook_point", point.to_string());
                let handler_label = KeyValue::new("handler", handler.as_str());
                entries.push(Entry {
                    point,
                    handler,
                    program: program.clone(),
                    labels: Outcome::ALL.map(|outcome| {
                        [
                            point_label.clone(),
                            handler_label.clone(),
                            KeyValue::new("result", outcome.as_str()),
                        ]
                    }),
                });
            }
        }
        let mut points: Vec<HookPoint> = Vec::new();
        for entry in &entries {
            if !points.contains(&entry.point) {
                points.push(entry.point);
            }
        }
        Ok(Self {
            points: points.into_boxed_slice(),
            pre_handler_timeout: entries
                .iter()
                .filter(|e| e.handler == Handler::Pre)
                .map(|e| e.program.timeout)
                .max()
                .map(|timeout| timeout + PRE_HANDLER_TIMEOUT_GRACE),
            entries: entries.into_boxed_slice(),
            permits: Semaphore::new(settings.max_concurrent),
            runs,
        })
    }

    /// The future of `handler` at `ctx`'s point: the run of its entry there, or,
    /// without one, a future ready with `Ok`. That future holds no state, a
    /// closure without captures, so its box allocates nothing.
    fn handler<'a>(
        &'a self,
        handler: Handler,
        ctx: &'a HookContext,
    ) -> BoxFuture<'a, Result<(), HookError>> {
        match self.entry(ctx.hook_point(), handler) {
            Some(entry) => Box::pin(self.run(entry, ctx)),
            None => Box::pin(std::future::poll_fn(|_| Poll::Ready(Ok(())))),
        }
    }

    fn entry(&self, point: HookPoint, handler: Handler) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| e.point == point && e.handler == handler)
    }

    /// Runs the entry's program within its timeout, counts and logs the run,
    /// and returns its result.
    ///
    /// The run owns the excerpts of the program's output, so the standard error
    /// read before a timeout is logged.
    async fn run(&self, entry: &Entry, ctx: &HookContext) -> Result<(), HookError> {
        let start = Instant::now();
        let mut stdout = Excerpt::EMPTY;
        let mut stderr = Excerpt::EMPTY;
        let execute = self.execute(entry, ctx, &mut stdout, &mut stderr);
        let (outcome, status, result) =
            match tokio::time::timeout(entry.program.timeout, execute).await {
                Ok(Ok(status)) => {
                    let (outcome, result) = judge(entry, status, &stdout);
                    (outcome, Some(status), result)
                }
                Ok(Err(error)) => (
                    Outcome::Failed,
                    None,
                    Err(HookError::execution_failed(
                        NAME,
                        format!("hooks.command could not run its program: {error}"),
                    )),
                ),
                Err(_elapsed) => (
                    Outcome::Timeout,
                    None,
                    Err(HookError::timeout(NAME, entry.program.timeout)),
                ),
            };
        self.runs.add(1, &entry.labels[outcome as usize]);
        log_run(entry, ctx, outcome, status, &stderr, start.elapsed());
        result
    }

    /// Waits for a permit, starts the program, reads its output into `stdout`
    /// and `stderr` to their ends, and then reaps it, in one future.
    ///
    /// The program is reaped last, so [`GroupKill`] never signals a group whose
    /// leader is reaped.
    async fn execute(
        &self,
        entry: &Entry,
        ctx: &HookContext,
        stdout: &mut Excerpt,
        stderr: &mut Excerpt,
    ) -> io::Result<ExitStatus> {
        let _permit = self.permits.acquire().await.map_err(io::Error::other)?;
        let mut child = spawn(entry, ctx)?;
        let mut group = GroupKill::new(&child);
        let (stdout, stderr) = tokio::join!(
            read_excerpt(child.stdout.take(), stdout),
            read_excerpt(child.stderr.take(), stderr),
        );
        stdout?;
        stderr?;
        let status = child.wait().await?;
        group.disarm();
        Ok(status)
    }
}

#[async_trait]
impl Hook for CommandHook {
    fn name(&self) -> &'static str {
        NAME
    }

    /// Each point that has a pre or a post entry. The dispatcher calls both
    /// handlers at each of them, and a handler without an entry at the point
    /// returns at once.
    fn hook_points(&self) -> &[HookPoint] {
        &self.points
    }

    fn pre_handler_timeout(&self) -> Option<Duration> {
        self.pre_handler_timeout
    }

    /// Written in the form `async_trait` expands to, so a point without a pre
    /// entry boxes a zero-sized future, which allocates nothing, rather than the
    /// state of a whole run.
    fn pre_handler<'life0, 'life1, 'async_trait>(
        &'life0 self,
        ctx: &'life1 HookContext,
    ) -> BoxFuture<'async_trait, Result<(), HookError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.handler(Handler::Pre, ctx)
    }

    /// Written as [`Self::pre_handler`] is, for the same reason.
    fn post_handler<'life0, 'life1, 'async_trait>(
        &'life0 self,
        ctx: &'life1 HookContext,
    ) -> BoxFuture<'async_trait, Result<(), HookError>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.handler(Handler::Post, ctx)
    }
}

fn config_error(message: impl Into<String>) -> HookError {
    HookError::config_error(NAME, message)
}

/// Checks one entry's settings and parses its hook points and program.
fn parse_entry(entry: EntrySettings) -> Result<(Vec<HookPoint>, Handler, Program), String> {
    if entry.hook_points.is_empty() {
        return Err("hook_points must not be empty".into());
    }
    let points = entry
        .hook_points
        .iter()
        .map(|name| {
            HookPoint::all()
                .iter()
                .copied()
                .find(|point| point.to_string() == *name)
                .ok_or_else(|| format!("unknown hook point {name:?}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(point) = points
        .iter()
        .enumerate()
        .find_map(|(index, point)| points[..index].contains(point).then_some(point))
    {
        return Err(format!("hook_points names {point} twice"));
    }
    if entry.handler == Handler::Pre
        && let Some(point) = points.iter().find(|point| !point.dispatches_pre_handlers())
    {
        return Err(format!(
            "{point} dispatches no pre-handler, so a pre entry cannot name it"
        ));
    }
    if !TIMEOUT_MS_RANGE.contains(&entry.timeout_ms) {
        return Err(format!(
            "timeout_ms must be from {} to {}",
            TIMEOUT_MS_RANGE.start(),
            TIMEOUT_MS_RANGE.end()
        ));
    }
    let refuse_status = match (entry.handler, entry.refuse_status) {
        (Handler::Pre, None) => StatusCode::PermissionDenied,
        (Handler::Pre, Some(name)) => REFUSE_STATUSES
            .into_iter()
            .find(|status| status.to_string() == name)
            .ok_or_else(|| format!("unknown refuse_status {name:?}"))?,
        (Handler::Post, Some(_)) => return Err("refuse_status applies to pre entries only".into()),
        (Handler::Post, None) => StatusCode::Internal,
    };
    check_program(&entry.program)?;
    let args: Box<[Arg]> = entry
        .args
        .iter()
        .map(|arg| parse_arg(arg))
        .collect::<Result<_, _>>()?;
    Ok((
        points,
        entry.handler,
        Program {
            path: entry.program,
            render_capacity: args
                .iter()
                .map(|arg| match arg {
                    Arg::Literal(_) => 0,
                    Arg::Template(pieces) => template_capacity(pieces),
                })
                .max()
                .unwrap_or_default(),
            args,
            timeout: Duration::from_millis(entry.timeout_ms),
            refuse_status,
        },
    ))
}

/// Checks that `program` is an absolute path to a file the server can run.
fn check_program(program: &Path) -> Result<(), String> {
    let shown = program.display();
    if program.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(format!("program {shown} holds a NUL byte"));
    }
    if !program.is_absolute() {
        return Err(format!("program {shown} is not an absolute path"));
    }
    let metadata =
        std::fs::metadata(program).map_err(|error| format!("program {shown}: {error}"))?;
    if !metadata.is_file() {
        return Err(format!("program {shown} is not a file"));
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::ffi::OsStrExt;
        let executable = std::ffi::CString::new(program.as_os_str().as_bytes()).is_ok_and(|path| {
            // SAFETY: `path` is a NUL-terminated string that outlives the call.
            unsafe {
                libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0
            }
        });
        if !executable {
            return Err(format!("program {shown} is not executable by the server"));
        }
    }
    #[cfg(windows)]
    if is_batch_file(program) {
        return Err(format!(
            "program {shown} is a batch file, which the server does not run"
        ));
    }
    Ok(())
}

/// Whether Windows runs `program` through `cmd.exe`: its file name, without
/// the trailing dots and spaces Windows ignores, ends in `.bat` or `.cmd`, in
/// any case.
#[cfg(windows)]
fn is_batch_file(program: &Path) -> bool {
    let name = program
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    Path::new(name.trim_end_matches(['.', ' ']))
        .extension()
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("bat") || extension.eq_ignore_ascii_case("cmd")
        })
}

/// Parses an argument's placeholders. `{{` and `}}` are literal braces.
fn parse_arg(text: &str) -> Result<Arg, String> {
    if text.contains('\0') {
        return Err(format!("argument {text:?} holds a NUL byte"));
    }
    let mut pieces = Vec::new();
    let mut literal = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(['{', '}']) {
        literal.push_str(&rest[..at]);
        let tail = &rest[at..];
        if let Some(after) = tail.strip_prefix("{{").or_else(|| tail.strip_prefix("}}")) {
            literal.push_str(&tail[..1]);
            rest = after;
            continue;
        }
        let Some(inner) = tail.strip_prefix('{') else {
            return Err(format!("argument {text:?} has an unmatched '}}'"));
        };
        let Some(end) = inner.find('}') else {
            return Err(format!("argument {text:?} has an unmatched '{{'"));
        };
        if !literal.is_empty() {
            pieces.push(Piece::Literal(std::mem::take(&mut literal).into()));
        }
        pieces.push(parse_placeholder(&inner[..end]).ok_or_else(|| {
            format!(
                "argument {text:?} has an unknown placeholder {{{}}}",
                &inner[..end]
            )
        })?);
        rest = &inner[end + 1..];
    }
    literal.push_str(rest);
    if pieces.is_empty() {
        return Ok(Arg::Literal(literal.into()));
    }
    if !literal.is_empty() {
        pieces.push(Piece::Literal(literal.into()));
    }
    Ok(Arg::Template(pieces.into()))
}

/// The bytes a rendered field of unbounded length, such as a user or a
/// metadata value, is expected to take. A longer value grows the render buffer.
const UNBOUNDED_FIELD_CAPACITY: usize = 64;

/// The capacity that holds `pieces` rendered: the literal text, the longest
/// text of each bounded field, and [`UNBOUNDED_FIELD_CAPACITY`] for the others.
fn template_capacity(pieces: &[Piece]) -> usize {
    pieces
        .iter()
        .map(|piece| match piece {
            Piece::Literal(text) => text.len(),
            Piece::HookPoint => HookPoint::all()
                .iter()
                .map(|point| point.to_string().len())
                .max()
                .unwrap_or_default(),
            Piece::Repository | Piece::Branch => 32,
            Piece::Revision => 64,
            Piece::RevisionNumber => 20,
            Piece::CorrelationId | Piece::User | Piece::UserAgent | Piece::Metadata(_) => {
                UNBOUNDED_FIELD_CAPACITY
            }
        })
        .sum()
}

fn parse_placeholder(name: &str) -> Option<Piece> {
    Some(match name {
        "hook_point" => Piece::HookPoint,
        "correlation_id" => Piece::CorrelationId,
        "repository" => Piece::Repository,
        "user" => Piece::User,
        "user_agent" => Piece::UserAgent,
        "branch" => Piece::Branch,
        "revision" => Piece::Revision,
        "revision_number" => Piece::RevisionNumber,
        _ => match name.strip_prefix("metadata:") {
            Some(key) if !key.is_empty() => Piece::Metadata(key.into()),
            _ => return None,
        },
    })
}

/// Appends the text of `pieces` for `ctx` to `out`. An absent input appends
/// nothing.
fn render(pieces: &[Piece], ctx: &HookContext, out: &mut String) {
    for piece in pieces {
        match piece {
            Piece::Literal(text) => out.push_str(text),
            Piece::HookPoint => {
                let _ = write!(out, "{}", ctx.hook_point());
            }
            Piece::CorrelationId => out.push_str(ctx.correlation_id()),
            Piece::Repository => out.push_str(to_hex_str(ctx.repository().data(), &mut [0; 32])),
            Piece::User => out.push_str(ctx.user().unwrap_or_default()),
            Piece::UserAgent => out.push_str(ctx.user_agent().unwrap_or_default()),
            Piece::Branch => {
                if let Some(branch) = ctx.branch() {
                    out.push_str(to_hex_str(branch.data(), &mut [0; 32]));
                }
            }
            Piece::Revision => {
                if let Some(revision) = ctx.revision() {
                    out.push_str(to_hex_str(revision.data(), &mut [0; 64]));
                }
            }
            Piece::RevisionNumber => {
                if let Some(number) = ctx.revision_number() {
                    let _ = write!(out, "{number}");
                }
            }
            Piece::Metadata(key) => out.push_str(ctx.get_metadata(key).unwrap_or_default()),
        }
    }
}

/// Starts the entry's program for `ctx`, directly and without a shell.
///
/// Standard input is null, and standard error is piped. Standard output is
/// piped for a pre entry and null for a post entry.
fn spawn(entry: &Entry, ctx: &HookContext) -> io::Result<Child> {
    let mut command = Command::new(&entry.program.path);
    command
        .stdin(Stdio::null())
        .stdout(match entry.handler {
            Handler::Pre => Stdio::piped(),
            Handler::Post => Stdio::null(),
        })
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    command.process_group(0);
    let mut rendered = String::with_capacity(entry.program.render_capacity);
    for arg in &entry.program.args {
        match arg {
            Arg::Literal(text) => command.arg(&**text),
            Arg::Template(pieces) => {
                rendered.clear();
                render(pieces, ctx, &mut rendered);
                command.arg(&rendered)
            }
        };
    }
    command.spawn()
}

/// The first [`OUTPUT_EXCERPT_LIMIT`] bytes of a program's output.
struct Excerpt {
    bytes: [u8; OUTPUT_EXCERPT_LIMIT],
    len: usize,
}

impl Excerpt {
    const EMPTY: Excerpt = Excerpt {
        bytes: [0; OUTPUT_EXCERPT_LIMIT],
        len: 0,
    };

    /// The excerpt as lossy UTF-8, trimmed.
    fn text(&self) -> Cow<'_, str> {
        match String::from_utf8_lossy(&self.bytes[..self.len]) {
            Cow::Borrowed(text) => Cow::Borrowed(text.trim()),
            Cow::Owned(text) => Cow::Owned(text.trim().to_owned()),
        }
    }
}

/// Reads `pipe` to its end, keeping its first [`OUTPUT_EXCERPT_LIMIT`] bytes in
/// `excerpt` as they arrive. No pipe reads as empty.
///
/// Output past the excerpt is discarded through a buffer allocated only once
/// the excerpt is full.
async fn read_excerpt(
    pipe: Option<impl AsyncRead + Unpin>,
    excerpt: &mut Excerpt,
) -> io::Result<()> {
    let Some(mut pipe) = pipe else {
        return Ok(());
    };
    while let Some(rest) = excerpt
        .bytes
        .get_mut(excerpt.len..)
        .filter(|rest| !rest.is_empty())
    {
        let read = pipe.read(rest).await?;
        if read == 0 {
            return Ok(());
        }
        excerpt.len += read;
    }
    let mut discard = vec![0; DISCARD_BUFFER_SIZE];
    while pipe.read(&mut discard).await? != 0 {}
    Ok(())
}

/// The outcome and result of a run whose program exited.
fn judge(entry: &Entry, status: ExitStatus, stdout: &Excerpt) -> (Outcome, Result<(), HookError>) {
    match status.code() {
        Some(0) => (Outcome::Allowed, Ok(())),
        Some(code) => {
            let exited = || format!("hooks.command program exited with status {code}");
            let error = match entry.handler {
                Handler::Pre => {
                    let stdout = stdout.text();
                    let message = if stdout.is_empty() {
                        exited()
                    } else {
                        stdout.into_owned()
                    };
                    HookError::rejected(NAME, message, entry.program.refuse_status)
                }
                Handler::Post => HookError::execution_failed(NAME, exited()),
            };
            (Outcome::Refused, Err(error))
        }
        None => (
            Outcome::Failed,
            Err(HookError::execution_failed(
                NAME,
                format!("hooks.command program ended without an exit status: {status}"),
            )),
        ),
    }
}

/// The signal that ended a program, on Unix.
fn signal(status: ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        std::os::unix::process::ExitStatusExt::signal(&status)
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

/// Logs a run: a warning unless the program allowed it, with the exit code or,
/// on Unix, the signal that ended the program. Never logs the arguments.
fn log_run(
    entry: &Entry,
    ctx: &HookContext,
    outcome: Outcome,
    status: Option<ExitStatus>,
    stderr: &Excerpt,
    duration: Duration,
) {
    if let Outcome::Allowed = outcome {
        debug!(
            correlation_id = ctx.correlation_id(),
            hook_point = %entry.point,
            handler = entry.handler.as_str(),
            program = %entry.program.path.display(),
            duration_ms = duration.as_millis(),
            "hooks.command program exited with status 0"
        );
    } else {
        let exit_status = status.and_then(|status| status.code());
        let signal = status.and_then(signal);
        let stderr = stderr.text();
        warn!(
            correlation_id = ctx.correlation_id(),
            hook_point = %entry.point,
            handler = entry.handler.as_str(),
            program = %entry.program.path.display(),
            result = outcome.as_str(),
            exit_status,
            signal,
            duration_ms = duration.as_millis(),
            stderr = &*stderr,
            "hooks.command run did not succeed"
        );
    }
}

/// Kills the process group a started program leads when dropped before the run
/// ends, that is before the program is reaped and both pipes reach their end:
/// at a timeout, or when the run is dropped. Everything still in the group is
/// killed, including children that outlive the program.
///
/// The guard is disarmed once the leader is reaped. Until then the leader's
/// process ID, which is the group's ID, can't be reused, so the signal reaches
/// no other group.
///
/// Outside Linux and macOS it does nothing, and [`Command::kill_on_drop`] kills
/// only the program itself.
struct GroupKill {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    group: Option<libc::pid_t>,
}

impl GroupKill {
    fn new(child: &Child) -> Self {
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = child;
        Self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            group: child.id().and_then(|id| libc::pid_t::try_from(id).ok()),
        }
    }

    fn disarm(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.group = None;
        }
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(group) = self.group {
            // SAFETY: `kill` takes no pointers.
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
    }
}
