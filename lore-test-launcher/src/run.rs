// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The launcher's processes: the runner shim, cargo, the listing and the run of each binary.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::io;
use std::io::BufRead;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::ChildStdout;
use std::process::Command;
use std::process::ExitCode;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::args;
use crate::cargo;
use crate::cargo::Message;
use crate::files;
use crate::files::ReportRow;
use crate::files::Times;
use crate::libtest;
use crate::libtest::Counts;
use crate::libtest::OUTPUT_READ_PER_WAKE;
use crate::libtest::Outcome;
use crate::libtest::RunTimes;
use crate::libtest::TimedOutput;
use crate::record;
use crate::record::Record;
use crate::schedule;
use crate::schedule::Priority;
use crate::schedule::RunProfile;
use crate::schedule::Slots;
use crate::schedule::Want;
use crate::target;

/// The first argument with which cargo runs the launcher as the runner of a test binary.
pub const RECORD_COMMAND: &str = "__record";

const THREADS_VAR: &str = "LORE_TEST_LAUNCHER_THREADS";

/// Cargo's exit code when tests failed, which the launcher returns for any failure of a run.
const FAILURE_CODE: u8 = 101;
const POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long no new record must arrive before the launcher takes the records it has as the
/// test binaries cargo runs. Cargo runs them one after the other, each record taking the shim
/// a few milliseconds.
const QUIET_PERIOD: Duration = Duration::from_millis(300);

/// Runs the launcher with `args`, its arguments after the program name.
pub fn main(args: &[OsString]) -> ExitCode {
    match args.split_first() {
        Some((command, rest)) if command == RECORD_COMMAND => record_main(rest),
        _ => launch(args).unwrap_or_else(|message| {
            eprintln!("lore-test-launcher: {message}");
            ExitCode::from(FAILURE_CODE)
        }),
    }
}

/// The runner shim: records a test binary cargo runs, one that cargo's messages name as a test
/// binary ([`record::test_binaries`]), and exits at once, so cargo goes on to the next. It runs any
/// other executable, such as a doc test binary rustdoc runs through the runner, as rustdoc runs one
/// without a runner ([`target::doc_test_command`]).
fn record_main(args: &[OsString]) -> ExitCode {
    let Some((exe, exe_args)) = args.split_first() else {
        eprintln!("lore-test-launcher: {RECORD_COMMAND} needs the test binary to record");
        return ExitCode::from(FAILURE_CODE);
    };
    let exe = PathBuf::from(exe);
    let Some(spool) = std::env::var_os(record::SPOOL_VAR).map(PathBuf::from) else {
        eprintln!("lore-test-launcher: {} is not set", record::SPOOL_VAR);
        return ExitCode::from(FAILURE_CODE);
    };
    let is_test_binary = match record::test_binaries(&spool) {
        Ok(test_binaries) => test_binaries.contains(&exe),
        Err(err) => {
            eprintln!(
                "lore-test-launcher: cannot tell whether {} is a test binary: {err}",
                exe.display()
            );
            return ExitCode::from(FAILURE_CODE);
        }
    };
    if !is_test_binary {
        return match target::doc_test_command(&exe, exe_args).status() {
            Ok(status) => exit_code(status),
            Err(err) => {
                eprintln!("lore-test-launcher: cannot run {}: {err}", exe.display());
                ExitCode::from(FAILURE_CODE)
            }
        };
    }
    let recorded = record::capture(exe.clone(), exe_args.to_vec())
        .and_then(|record| record::write_to_spool(&spool, &record));
    match recorded {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!(
                "lore-test-launcher: cannot record the test binary {}: {err}",
                exe.display()
            );
            ExitCode::from(FAILURE_CODE)
        }
    }
}

fn exit_code(status: ExitStatus) -> ExitCode {
    status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::from(FAILURE_CODE), ExitCode::from)
}

/// What the environment and libtest's arguments set for a run.
struct Config {
    budget: usize,
    /// `LORE_MAX_THREADS` of the run ([`lore_thread_limit`]); without one, the binaries get none,
    /// as under `cargo test`.
    max_threads: Option<usize>,
    fixed_threads: Option<usize>,
    /// The run's options a command that runs one of its tests again keeps.
    rerun_options: Vec<String>,
    /// The command that runs the unit suite as this run does ([`target::unit_command`]).
    unit_command: String,
}

impl Config {
    fn from_env(cargo_args: &[OsString], libtest_args: &[OsString]) -> Result<Config, String> {
        let budget = match positive_env(THREADS_VAR)? {
            Some(threads) => threads,
            None => match positive_env("RUST_TEST_THREADS")? {
                Some(threads) => threads,
                None => thread::available_parallelism().map_or(1, usize::from),
            },
        };
        Ok(Config {
            budget,
            max_threads: lore_thread_limit()?,
            fixed_threads: args::test_threads(libtest_args).map_err(|err| err.to_string())?,
            rerun_options: args::rerun_options(cargo_args, libtest_args),
            unit_command: target::unit_command(
                std::env::var_os("LORE_CRATE_FLAGS_ROOT").as_deref(),
            ),
        })
    }
}

fn positive_env(name: &str) -> Result<Option<usize>, String> {
    match std::env::var(name) {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value) => match value.parse() {
            Ok(threads) if threads > 0 => Ok(Some(threads)),
            _ => Err(format!("{name} must be a positive number, not {value:?}")),
        },
        Err(std::env::VarError::NotUnicode(value)) => {
            Err(format!("{name} must be a positive number, not {value:?}"))
        }
    }
}

/// The Lore thread limit of the run, `LORE_MAX_THREADS`: none where it is unset, empty or zero,
/// which Lore reads as no limit.
fn lore_thread_limit() -> Result<Option<usize>, String> {
    if std::env::var("LORE_MAX_THREADS")
        .is_ok_and(|value| value.parse::<usize>().is_ok_and(|limit| limit == 0))
    {
        return Ok(None);
    }
    positive_env("LORE_MAX_THREADS")
}

/// Cargo, run without the variables `cargo run` set for the launcher
/// ([`args::is_cargo_run_variable`]).
fn cargo_command(cargo: &OsString) -> Command {
    let mut command = Command::new(cargo);
    for (name, _) in std::env::vars_os() {
        if args::is_cargo_run_variable(&name) {
            command.env_remove(name);
        }
    }
    command
}

fn launch(forwarded: &[OsString]) -> Result<ExitCode, String> {
    let started = Instant::now();
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let (cargo_args, libtest_args) = args::split_at_separator(forwarded);
    let triples = target_triples(cargo_args)?;
    if args::passes_through(cargo_args, libtest_args) || builds_for_another_target(&triples)? {
        let status = cargo_command(&cargo)
            .arg("test")
            .args(forwarded)
            .status()
            .map_err(|err| format!("cannot run cargo: {err}"))?;
        return Ok(exit_code(status));
    }
    let config = Config::from_env(cargo_args, libtest_args)?;
    let files_dir = files_dir(&cargo, cargo_args, &triples)?;
    let triples = if triples.is_empty() {
        vec![host_triple()?]
    } else {
        triples
    };
    let shared_times_dir = files::shared_times_root(|name| std::env::var_os(name)).map(|root| {
        root.join(&triples[0])
            .join(args::profile_dir_name(cargo_args))
    });
    let mut test_command = cargo_command(&cargo);
    test_command.arg("test");
    // Kept after `test`: given both before and after the subcommand, cargo keeps only the values
    // of `--config` after it, which the forwarded arguments may hold.
    for config_value in runner_configs(&triples)? {
        test_command.arg("--config").arg(config_value);
    }
    test_command.arg(cargo::MESSAGE_FORMAT);
    if !args::has_flag(cargo_args, "--no-fail-fast") {
        test_command.arg("--no-fail-fast");
    }
    test_command.args(forwarded);
    let spool = create_spool()?;
    let result = Launcher::new(config, spool.clone(), files_dir, shared_times_dir, started)
        .run(test_command);
    let _ = fs::remove_dir_all(&spool);
    result
}

/// The launcher's directory of files, `test-launcher` in the profile directory the run builds in:
/// in the target directory `cargo metadata` reports for cargo's arguments `cargo_args`, the
/// directory of the target triple where the run names one (`triples`), and the directory of the
/// profile ([`args::profile_dir_name`]).
fn files_dir(
    cargo: &OsString,
    cargo_args: &[OsString],
    triples: &[String],
) -> Result<PathBuf, String> {
    let (metadata_args, target_dir) = args::metadata_args(cargo_args);
    let mut command = cargo_command(cargo);
    command
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .args(metadata_args)
        .stdin(Stdio::null());
    if let Some(target_dir) = target_dir {
        command.env("CARGO_TARGET_DIR", target_dir);
    }
    let output = command
        .output()
        .map_err(|err| format!("cannot run cargo metadata: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata ended with {}: {}",
            describe_status(output.status),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let mut dir = cargo::target_directory(&String::from_utf8_lossy(&output.stdout))
        .ok_or("cargo metadata reported no target directory")?;
    if let Some(triple) = triples.first() {
        dir.push(triple);
    }
    dir.push(args::profile_dir_name(cargo_args));
    // Not `lore-test-launcher`: that is the launcher's own executable in the profile directory.
    dir.push("test-launcher");
    Ok(dir)
}

/// The targets cargo builds for: those `--target` names, else the one `CARGO_BUILD_TARGET`
/// names, else none, for the host.
fn target_triples(cargo_args: &[OsString]) -> Result<Vec<String>, String> {
    let mut triples = args::targets(cargo_args).map_err(|err| err.to_string())?;
    if triples.is_empty()
        && let Ok(triple) = std::env::var("CARGO_BUILD_TARGET")
        && !triple.is_empty()
    {
        triples.push(triple);
    }
    Ok(triples)
}

/// Whether cargo builds for a target other than the host's. A test binary built for one may need
/// the runner configured for its target, which the launcher's runner would replace, so the
/// launcher runs plain `cargo test` instead.
fn builds_for_another_target(triples: &[String]) -> Result<bool, String> {
    if triples.is_empty() {
        return Ok(false);
    }
    let host = host_triple()?;
    Ok(triples.iter().any(|triple| *triple != host))
}

/// The `--config` values that make cargo run the test binaries of each target it builds for,
/// `triples`, through this executable.
fn runner_configs(triples: &[String]) -> Result<Vec<String>, String> {
    let launcher = std::env::current_exe()
        .map_err(|err| format!("cannot find the launcher's own path: {err}"))?;
    let launcher = launcher.to_str().ok_or_else(|| {
        format!(
            "the launcher's path {} is not valid Unicode",
            launcher.display()
        )
    })?;
    Ok(triples
        .iter()
        .map(|triple| args::runner_config(triple, launcher, RECORD_COMMAND))
        .collect())
}

fn host_triple() -> Result<String, String> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| OsString::from("rustc"));
    let output = Command::new(&rustc)
        .arg("-vV")
        .output()
        .map_err(|err| format!("cannot run {} -vV: {err}", rustc.to_string_lossy()))?;
    let text = String::from_utf8_lossy(&output.stdout);
    args::parse_host_triple(&text)
        .map(str::to_owned)
        .ok_or_else(|| format!("{} -vV names no host triple", rustc.to_string_lossy()))
}

/// A builder of a directory only the user may read, on Unix.
#[cfg(unix)]
fn spool_builder() -> fs::DirBuilder {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder
}

/// A builder of a directory, whose access the system's temporary directory decides.
#[cfg(not(unix))]
fn spool_builder() -> fs::DirBuilder {
    fs::DirBuilder::new()
}

/// Creates the directory for the records of this run in the system's temporary directory. The
/// records hold the environment of the run, so on Unix only the user may read the directory, and
/// a directory that exists already is an error rather than one to share.
fn create_spool() -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let spool =
        std::env::temp_dir().join(format!("lore-test-launcher-{}-{nanos}", std::process::id()));
    spool_builder()
        .create(&spool)
        .map_err(|err| format!("cannot create the spool {}: {err}", spool.display()))?;
    Ok(spool)
}

/// Kills the cargo process when the launcher returns early with an error.
struct CargoProcess(Child);

impl Drop for CargoProcess {
    fn drop(&mut self) {
        if let Ok(None) = self.0.try_wait() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

enum Event {
    Listed {
        index: usize,
        tests: Result<usize, String>,
    },
    Exited {
        index: usize,
        status: io::Result<ExitStatus>,
        seconds: f64,
    },
    /// Cargo's standard output has ended ([`relay_cargo_output`]).
    CargoOutputEnded(Result<Option<Build>, String>),
}

/// The build of a run, as cargo's messages describe it.
struct Build {
    /// Whether the build succeeded.
    success: bool,
    /// The test binaries it built.
    test_binaries: Vec<PathBuf>,
}

enum State {
    Listing,
    Waiting,
    Running(Running),
    Finished(Finished),
    /// Listed no test, so it did not run.
    Skipped,
}

/// A binary that runs.
struct Running {
    threads: usize,
    started: Instant,
    /// Its output, read as it comes for the times of its result lines, where the launcher
    /// captures its output and keeps its times ([`keeps_times`]).
    output: Option<TimedOutput<File>>,
}

impl Running {
    /// Reads up to `limit` bytes of its output, at `at` seconds from its start
    /// ([`TimedOutput::read`]).
    fn read_output(&mut self, at: f64, limit: usize) {
        if let Some(output) = &mut self.output {
            output.read(at, limit);
        }
    }
}

struct Finished {
    threads: usize,
    seconds: f64,
    /// The times of its tests' result lines ([`TimedOutput::run_times`]), where the launcher read
    /// them and its summary line counts them.
    times: Option<RunTimes>,
    /// How the process ended, or why it could not start.
    status: Result<ExitStatus, String>,
    outcome: Outcome,
}

impl Finished {
    fn passed(&self) -> bool {
        self.status.as_ref().is_ok_and(ExitStatus::success)
    }
}

struct Binary {
    record: Record,
    package: String,
    target: String,
    /// `<package>/<target>`, made unique within the run.
    key: String,
    /// The listed test count, or `None` when the listing failed and the binary runs anyway.
    tests: Option<usize>,
    /// Whether its run runs every test ([`args::runs_every_test`]).
    runs_every_test: bool,
    state: State,
}

impl Binary {
    /// What the binary asks of the budget, from its run profile (`previous_run_profiles`) where it
    /// runs every test ([`args::runs_every_test`]), or from its listed tests.
    fn want(&self, previous_run_profiles: &BTreeMap<String, RunProfile>) -> Want {
        Want::new(
            self.tests.unwrap_or(1),
            self.previous_run_profile(previous_run_profiles),
        )
    }

    /// Its run profile in `previous_run_profiles`, where it runs every test, so that the run uses
    /// it.
    fn previous_run_profile<'a>(
        &self,
        previous_run_profiles: &'a BTreeMap<String, RunProfile>,
    ) -> Option<&'a RunProfile> {
        previous_run_profiles
            .get(&self.key)
            .filter(|_| self.runs_every_test)
    }
}

/// The state of one run.
struct Launcher {
    config: Config,
    spool: PathBuf,
    started: Instant,
    seen_records: HashSet<OsString>,
    record_errors: Vec<String>,
    last_record_at: Option<Instant>,
    binaries: Vec<Binary>,
    /// The binaries waiting to start, as indices into `binaries`, in start order.
    waiting: Vec<usize>,
    listings: usize,
    running: usize,
    running_threads: usize,
    /// Whether the waiting binaries may start: the records cargo makes in one burst are in.
    scheduling: bool,
    /// Whether what waits, what runs or the doc tests' reserve changed since the last scheduling
    /// pass ([`Launcher::start_what_fits`]), which only such a change can make start a binary.
    schedule_changed: bool,
    /// The binary running with the launcher's own output, when one does.
    inherited: Option<usize>,
    /// Whether cargo's standard output has ended.
    cargo_output_ended: bool,
    /// The build, once cargo's standard output has ended with its `build-finished` message.
    build: Option<Build>,
    /// `<target dir>/<profile>/test-launcher` ([`files_dir`]).
    files_dir: PathBuf,
    /// The lock on `files_dir`, taken with the first record and held until the run's files are
    /// written ([`lock_files_dir`]).
    files_lock: Option<File>,
    /// The directory of the copy of the times this run shares with those in other target
    /// directories, for its target and profile ([`files::shared_times_root`]).
    shared_times_dir: Option<PathBuf>,
    /// What the runs before measured of each binary: its wall time, and its run profile, the times
    /// of its last run of every test that measured them, with its cap as the runs since aged it.
    /// From the files in `files_dir`, else, for a binary they don't hold, from the shared copy.
    previous: Times,
    /// What the waiting binaries want, in start order, and what every binary that has not
    /// finished wants, refilled by each scheduling pass ([`Launcher::collect_work_per_thread`]).
    waiting_wants: Vec<Want>,
    unfinished: Vec<Want>,
    /// The running binaries as the prediction of the run's end reads them, refilled likewise.
    predicted: Vec<schedule::Running>,
    events: (mpsc::Sender<Event>, mpsc::Receiver<Event>),
}

impl Launcher {
    fn new(
        config: Config,
        spool: PathBuf,
        files_dir: PathBuf,
        shared_times_dir: Option<PathBuf>,
        started: Instant,
    ) -> Launcher {
        Launcher {
            config,
            spool,
            started,
            seen_records: HashSet::new(),
            record_errors: Vec::new(),
            last_record_at: None,
            binaries: Vec::new(),
            waiting: Vec::new(),
            listings: 0,
            running: 0,
            running_threads: 0,
            scheduling: false,
            schedule_changed: false,
            inherited: None,
            cargo_output_ended: false,
            build: None,
            files_dir,
            files_lock: None,
            shared_times_dir,
            previous: Times::default(),
            waiting_wants: Vec::new(),
            unfinished: Vec::new(),
            predicted: Vec::new(),
            events: mpsc::channel(),
        }
    }

    /// Runs cargo with `cargo_command`, then every test binary it records, and prints the
    /// results.
    ///
    /// Cargo's standard error stays the launcher's own, so its build progress and errors show as
    /// they come. Its standard output, its messages and then the output of the doc tests, goes to
    /// [`relay_cargo_output`], which writes the doc tests' output to a file that is printed once
    /// cargo exits, when no binary is printing to the launcher's output.
    fn run(mut self, mut cargo_command: Command) -> Result<ExitCode, String> {
        let cargo_stdout_path = self.spool.join("cargo-stdout.txt");
        let cargo_stdout = File::create(&cargo_stdout_path)
            .map_err(|err| format!("cannot create {}: {err}", cargo_stdout_path.display()))?;
        let test_binaries_lock =
            record::lock_test_binaries(&self.spool).map_err(|err| err.to_string())?;
        let doc_test_threads =
            schedule::doc_test_threads(self.config.budget, self.config.fixed_threads);
        cargo_command
            .env(record::SPOOL_VAR, &self.spool)
            .env("RUST_TEST_THREADS", doc_test_threads.to_string())
            .stdout(Stdio::piped());
        let mut cargo = CargoProcess(
            cargo_command
                .spawn()
                .map_err(|err| format!("cannot run cargo: {err}"))?,
        );
        let stdout = cargo
            .0
            .stdout
            .take()
            .ok_or("cargo's standard output is not a pipe")?;
        let spool = self.spool.clone();
        let sender = self.events.0.clone();
        thread::spawn(move || {
            let build = relay_cargo_output(stdout, cargo_stdout, &spool, test_binaries_lock);
            let _ = sender.send(Event::CargoOutputEnded(build));
        });
        let mut cargo_status = None;
        let mut cargo_output_printed = false;
        let mut cargo_was_running = true;
        loop {
            if cargo_status.is_none() {
                cargo_status = cargo
                    .0
                    .try_wait()
                    .map_err(|err| format!("cannot wait for cargo: {err}"))?;
            }
            // Read the spool after checking cargo, so the records it made before exiting are in.
            self.collect_records()?;
            let cargo_running = cargo_status.is_none() || !self.cargo_output_ended;
            self.schedule_changed |= cargo_running != cargo_was_running;
            cargo_was_running = cargo_running;
            if !cargo_running && !cargo_output_printed && self.inherited.is_none() {
                print_file(&cargo_stdout_path);
                cargo_output_printed = true;
            }
            if let Some(status) = cargo_status
                && !cargo_running
                && !status.success()
                && !self.build.as_ref().is_some_and(|build| build.success)
                && self.binaries.is_empty()
                && self.record_errors.is_empty()
            {
                return Ok(exit_code(status));
            }
            if !self.scheduling
                && !self.binaries.is_empty()
                && self.listings == 0
                && (!cargo_running
                    || self
                        .last_record_at
                        .is_some_and(|at| at.elapsed() >= QUIET_PERIOD))
            {
                self.begin_scheduling();
            }
            if self.scheduling && self.schedule_changed {
                self.schedule_changed = false;
                self.start_what_fits(cargo_running);
            }
            if !cargo_running && self.listings == 0 && self.waiting.is_empty() && self.running == 0
            {
                break;
            }
            self.read_running_output();
            match self.events.1.recv_timeout(POLL_INTERVAL) {
                Ok(event) => self.handle(event)?,
                Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {}
            }
        }
        if !cargo_output_printed {
            print_file(&cargo_stdout_path);
        }
        let cargo_passed = cargo_status.is_some_and(|status| status.success());
        let all_passed = self.summarize(cargo_status.filter(|status| !status.success()));
        self.write_files();
        if all_passed && cargo_passed && self.record_errors.is_empty() {
            Ok(ExitCode::SUCCESS)
        } else {
            Ok(ExitCode::from(FAILURE_CODE))
        }
    }

    fn collect_records(&mut self) -> Result<(), String> {
        let records = record::read_new_records(&self.spool, &mut self.seen_records)
            .map_err(|err| err.to_string())?;
        for record in records {
            self.last_record_at = Some(Instant::now());
            match record {
                Ok(record) => self.add_binary(record)?,
                Err(err) => {
                    let message = err.to_string();
                    eprintln!("lore-test-launcher: {message}");
                    self.record_errors.push(message);
                }
            }
        }
        Ok(())
    }

    fn add_binary(&mut self, record: Record) -> Result<(), String> {
        if self.files_lock.is_none() {
            self.prepare_files_dir()?;
        }
        let package = record
            .env_var("CARGO_PKG_NAME")
            .unwrap_or("unknown")
            .to_owned();
        let target = target::target_name_of(&record.exe);
        let base_key = target::binary_key(&package, &target);
        let mut key = base_key.clone();
        let mut suffix = 2;
        while self.binaries.iter().any(|binary| binary.key == key) {
            key = format!("{base_key}#{suffix}");
            suffix += 1;
        }
        let index = self.binaries.len();
        self.spawn_listing(index, &record);
        self.binaries.push(Binary {
            runs_every_test: args::runs_every_test(&record.args),
            record,
            package,
            target,
            key,
            tests: None,
            state: State::Listing,
        });
        Ok(())
    }

    /// Locks the launcher's directory for the run, empties its output directory and reads the
    /// previous run's durations and the run profiles, those of a binary it holds none of from the
    /// copy the target directories share.
    fn prepare_files_dir(&mut self) -> Result<(), String> {
        let files_dir = &self.files_dir;
        let files_lock = lock_files_dir(files_dir)?;
        let out_dir = files_dir.join("out");
        match fs::remove_dir_all(&out_dir) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => {
                return Err(format!("cannot empty {}: {err}", out_dir.display()));
            }
            _ => {}
        }
        fs::create_dir_all(&out_dir)
            .map_err(|err| format!("cannot create {}: {err}", out_dir.display()))?;
        self.previous = self
            .shared_times_dir
            .as_deref()
            .map_or_default(Times::read)
            .updated_with(Times::read(files_dir));
        self.files_lock = Some(files_lock);
        Ok(())
    }

    fn output_path(&self, binary: &Binary) -> PathBuf {
        self.files_dir
            .join("out")
            .join(target::output_file_name(&binary.key))
    }

    /// Lists the tests of the binary `index` in a thread of its own, which reports the count
    /// as an [`Event::Listed`].
    fn spawn_listing(&mut self, index: usize, record: &Record) {
        let mut command = Command::new(&record.exe);
        command
            .args(args::listing_args(&record.args))
            .current_dir(&record.cwd)
            .env_clear()
            .envs(child_env(record))
            .stdin(Stdio::null());
        let stderr_path = self.spool.join(format!("listing-{index}.stderr"));
        let sender = self.events.0.clone();
        self.listings += 1;
        thread::spawn(move || {
            let tests = count_tests(command, &stderr_path);
            let _ = sender.send(Event::Listed { index, tests });
        });
    }

    fn begin_scheduling(&mut self) {
        self.scheduling = true;
        self.schedule_changed = true;
        self.sort_waiting();
        if let [only] = self.waiting[..]
            && self.running == 0
        {
            self.inherited = Some(only);
        }
    }

    fn sort_waiting(&mut self) {
        let priority = |index: usize| {
            let binary = &self.binaries[index];
            Priority::new(
                binary.tests.unwrap_or(1),
                binary.previous_run_profile(&self.previous.profiles),
                self.previous.durations.get(&binary.key).copied(),
            )
        };
        let mut waiting = std::mem::take(&mut self.waiting);
        waiting.sort_by(|&a, &b| schedule::start_order(&priority(a), &priority(b)));
        self.waiting = waiting;
    }

    /// Starts waiting binaries while their shares fit the free threads. While cargo runs, the
    /// doc tests it runs hold [`schedule::doc_test_threads`] threads of the budget. A start moves a
    /// binary from waiting to running, which leaves the work per thread as it was, so the pass
    /// computes it again only after a start that fails.
    fn start_what_fits(&mut self, cargo_running: bool) {
        let reserve = if cargo_running {
            schedule::doc_test_threads(self.config.budget, self.config.fixed_threads)
        } else {
            0
        };
        let mut work_per_thread = self.collect_work_per_thread(reserve);
        loop {
            let slots = self.slots(reserve, work_per_thread);
            let Some((position, threads)) = schedule::next_start(&self.waiting_wants, &slots)
            else {
                return;
            };
            let index = self.waiting.remove(position);
            self.waiting_wants.remove(position);
            self.start(index, threads);
            if !matches!(self.binaries[index].state, State::Running(_)) {
                work_per_thread = self.collect_work_per_thread(reserve);
            }
        }
    }

    /// The state of the run, whose doc tests hold `reserve` threads.
    fn slots(&self, reserve: usize, work_per_thread: f64) -> Slots {
        Slots {
            budget: self.config.budget,
            free: self
                .config
                .budget
                .saturating_sub(self.running_threads + reserve),
            running: self.running,
            work_per_thread,
            fixed_threads: self.config.fixed_threads,
        }
    }

    /// Fills `waiting_wants` with what the waiting binaries want, in start order, and returns the
    /// work per thread that is predicted to end the run soonest
    /// ([`schedule::soonest_work_per_thread`]), from that of every binary that has not finished
    /// ([`schedule::work_per_thread`]).
    fn collect_work_per_thread(&mut self, reserve: usize) -> f64 {
        self.waiting_wants.clear();
        self.waiting_wants.extend(
            self.waiting
                .iter()
                .map(|&index| self.binaries[index].want(&self.previous.profiles)),
        );
        self.unfinished.clear();
        self.unfinished.extend_from_slice(&self.waiting_wants);
        self.predicted.clear();
        for binary in &self.binaries {
            if let State::Running(running) = &binary.state {
                let want = binary.want(&self.previous.profiles);
                self.unfinished.push(want);
                self.predicted.push(schedule::Running::new(
                    want,
                    running.threads,
                    running.started.elapsed(),
                ));
            }
        }
        let work_per_thread = schedule::work_per_thread(self.config.budget, &mut self.unfinished);
        let slots = self.slots(reserve, work_per_thread);
        schedule::soonest_work_per_thread(&self.waiting_wants, &self.predicted, &slots)
    }

    fn start(&mut self, index: usize, threads: usize) {
        let inherited = self.inherited == Some(index);
        let output_path = self.output_path(&self.binaries[index]);
        let binary = &self.binaries[index];
        let record = &binary.record;
        let mut command = Command::new(&record.exe);
        if self.config.fixed_threads.is_none() {
            // An argument, not `RUST_TEST_THREADS`: a test that starts its binary again gives the
            // copy the environment it would have under `cargo test`, not this binary's share.
            command.args(args::with_test_threads(&record.args, threads));
        } else {
            command.args(&record.args);
        }
        command
            .current_dir(&record.cwd)
            .env_clear()
            .envs(child_env(record));
        if let Some(max_threads) = self.config.max_threads {
            command.env(
                "LORE_MAX_THREADS",
                schedule::lore_max_threads(max_threads, threads, self.config.budget).to_string(),
            );
        }
        if inherited {
            println!("{}", header(binary, threads, None));
            let _ = io::stdout().flush();
        } else {
            match output_file(&output_path) {
                Ok((stdout, stderr)) => {
                    command.stdin(Stdio::null()).stdout(stdout).stderr(stderr);
                }
                Err(message) => return self.finish_unstarted(index, threads, message),
            }
        }
        let output = (!inherited && keeps_times(binary))
            .then(|| File::open(&output_path).ok())
            .flatten()
            .map(|output| TimedOutput::new(output, threads));
        let started = Instant::now();
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return self.finish_unstarted(index, threads, format!("cannot start: {err}"));
            }
        };
        let sender = self.events.0.clone();
        thread::spawn(move || {
            let status = child.wait();
            let seconds = started.elapsed().as_secs_f64();
            let _ = sender.send(Event::Exited {
                index,
                status,
                seconds,
            });
        });
        self.running += 1;
        self.running_threads += threads;
        self.binaries[index].state = State::Running(Running {
            threads,
            started,
            output,
        });
    }

    /// Reads the output each running binary has written since the last read, for the times of its
    /// result lines.
    fn read_running_output(&mut self) {
        let now = Instant::now();
        for binary in &mut self.binaries {
            if let State::Running(running) = &mut binary.state {
                let at = now.duration_since(running.started).as_secs_f64();
                running.read_output(at, OUTPUT_READ_PER_WAKE);
            }
        }
    }

    fn finish_unstarted(&mut self, index: usize, threads: usize, message: String) {
        let mut finished = Finished {
            threads,
            seconds: 0.0,
            times: None,
            status: Err(message),
            outcome: Outcome::default(),
        };
        self.print_result(index, &mut finished, None);
        self.binaries[index].state = State::Finished(finished);
    }

    fn handle(&mut self, event: Event) -> Result<(), String> {
        match event {
            Event::Listed { index, tests } => {
                self.schedule_changed = true;
                self.listings -= 1;
                let binary = &mut self.binaries[index];
                match tests {
                    Ok(0) => binary.state = State::Skipped,
                    Ok(tests) => {
                        binary.tests = Some(tests);
                        binary.state = State::Waiting;
                    }
                    Err(message) => {
                        eprintln!(
                            "lore-test-launcher: cannot list the tests of {}, running it anyway: {message}",
                            binary.record.exe.display()
                        );
                        binary.state = State::Waiting;
                    }
                }
                if matches!(binary.state, State::Waiting) {
                    self.waiting.push(index);
                    if self.scheduling {
                        self.sort_waiting();
                    }
                }
            }
            Event::Exited {
                index,
                status,
                seconds,
            } => {
                self.read_running_output();
                let State::Running(running) = &mut self.binaries[index].state else {
                    return Ok(());
                };
                self.schedule_changed = true;
                running.read_output(seconds, usize::MAX);
                let threads = running.threads;
                let output = running.output.take();
                self.running -= 1;
                self.running_threads -= threads;
                let inherited = self.inherited == Some(index);
                if inherited {
                    self.inherited = None;
                }
                let output_path = (!inherited).then(|| self.output_path(&self.binaries[index]));
                let mut finished = Finished {
                    threads,
                    seconds,
                    times: None,
                    status: status.map_err(|err| format!("cannot wait for it: {err}")),
                    outcome: Outcome::default(),
                };
                let counts = self.print_result(index, &mut finished, output_path.as_deref());
                finished.times = output
                    .zip(counts)
                    .and_then(|(output, counts)| output.run_times(seconds, counts));
                self.binaries[index].state = State::Finished(finished);
            }
            Event::CargoOutputEnded(build) => {
                self.cargo_output_ended = true;
                self.build = build?;
            }
        }
        Ok(())
    }

    /// Prints a binary's result: a header like cargo's and the output the launcher captured of
    /// its run, where it did, in the file `output`, and a line with how it ended. Takes the
    /// `finished` binary's outcome from that output as it prints it ([`print_output`]), and returns
    /// the counts of its summary line where every read of the output worked, since after a read
    /// that failed they may not be the run's.
    fn print_result(
        &self,
        index: usize,
        finished: &mut Finished,
        output: Option<&Path>,
    ) -> Option<Counts> {
        let binary = &self.binaries[index];
        let mut stdout = io::stdout().lock();
        let mut counts = None;
        if let Some(output) = output {
            let _ = writeln!(
                stdout,
                "{}",
                header(binary, finished.threads, Some(finished.seconds))
            );
            (finished.outcome, counts) = print_output(output, &mut stdout);
        }
        let _ = writeln!(
            stdout,
            "{:>12} {}: {}{} [{:.1}s]",
            if finished.passed() {
                "Passed"
            } else {
                "Failed"
            },
            binary.key,
            describe_result(&finished.status),
            describe_counts(finished.outcome.counts),
            finished.seconds,
        );
        let _ = stdout.flush();
        counts
    }

    /// Prints the summary of the run and returns whether every binary passed and every test
    /// binary cargo built was recorded.
    fn summarize(&self, failed_cargo: Option<ExitStatus>) -> bool {
        let mut totals = Counts::default();
        let mut ran = 0;
        let mut skipped = 0;
        let mut uncounted = 0;
        let mut failed = Vec::new();
        for binary in &self.binaries {
            match &binary.state {
                State::Finished(finished) => {
                    ran += 1;
                    match finished.outcome.counts {
                        Some(counts) => totals.add(counts),
                        None => uncounted += 1,
                    }
                    if !finished.passed() {
                        failed.push((binary, finished));
                    }
                }
                State::Skipped => skipped += 1,
                State::Listing | State::Waiting | State::Running(_) => {}
            }
        }
        let mut stdout = io::stdout().lock();
        let _ = writeln!(
            stdout,
            "\nlore-test-launcher: {ran} test binaries run, {skipped} with no test to run; {} passed, {} failed, {} ignored{}; {:.1}s",
            totals.passed,
            totals.failed,
            totals.ignored,
            if uncounted > 0 {
                format!(
                    " in the binaries whose output the launcher read; {uncounted} printed theirs as it came"
                )
            } else {
                String::new()
            },
            self.started.elapsed().as_secs_f64(),
        );
        for (binary, finished) in &failed {
            let _ = writeln!(
                stdout,
                "  FAILED {}: {}",
                binary.key,
                describe_result(&finished.status)
            );
            for name in &finished.outcome.failed {
                let _ = writeln!(stdout, "      {name}");
                let _ = writeln!(
                    stdout,
                    "          rerun: {}",
                    rerun_command(binary, &self.config, name)
                );
            }
            let not_kept = finished.outcome.failed_not_kept;
            if not_kept > 0 {
                let _ = writeln!(stdout, "      and {not_kept} more, named in its output");
            }
        }
        if let Some(status) = failed_cargo {
            let _ = writeln!(
                stdout,
                "  FAILED cargo test, in the doc tests or a test binary it could not record: {}; its output is above",
                describe_status(status)
            );
        }
        for message in &self.record_errors {
            let _ = writeln!(stdout, "  FAILED {message}");
        }
        let unrecorded = self.unrecorded_test_binaries();
        if !unrecorded.is_empty() {
            let built = self
                .build
                .as_ref()
                .map_or(0, |build| build.test_binaries.len());
            let _ = writeln!(
                stdout,
                "  FAILED the launcher recorded {} of the {built} test binaries cargo built; it did not record these, so none of their tests ran here:",
                built - unrecorded.len()
            );
            for exe in &unrecorded {
                let _ = writeln!(stdout, "      {}", exe.display());
            }
        }
        let _ = stdout.flush();
        failed.is_empty() && unrecorded.is_empty()
    }

    /// The test binaries cargo built that the runner shim did not record: cargo ran them through
    /// another runner, as one given on the command line in place of the launcher's, or the shim
    /// failed to record them.
    fn unrecorded_test_binaries(&self) -> Vec<&Path> {
        let Some(build) = &self.build else {
            return Vec::new();
        };
        build
            .test_binaries
            .iter()
            .filter(|exe| {
                !self
                    .binaries
                    .iter()
                    .any(|binary| binary.record.exe == **exe)
            })
            .map(PathBuf::as_path)
            .collect()
    }

    /// Writes the durations, the run profiles and the report of the run, and adds to the copy of the
    /// times the target directories share what the run measured: the wall time of a binary that
    /// passed or printed its final summary line, and a run profile with times of this run. A file
    /// that cannot be written is reported and does not fail the run. Of two runs that end at once,
    /// one may drop from the copy what the other measured.
    fn write_files(&self) {
        if self.files_lock.is_none() {
            return;
        }
        let files_dir = &self.files_dir;
        let mut own = Times::default();
        let mut shared = Times::default();
        let mut rows = Vec::new();
        for binary in &self.binaries {
            let exe = binary.record.exe.display().to_string();
            let row = match &binary.state {
                State::Finished(finished) => {
                    if finished.status.is_ok() && binary.runs_every_test {
                        own.durations.insert(binary.key.clone(), finished.seconds);
                        if finished.passed() || finished.outcome.counts.is_some() {
                            shared
                                .durations
                                .insert(binary.key.clone(), finished.seconds);
                        }
                        let profile = RunProfile::next(
                            self.previous.profiles.get(&binary.key),
                            binary.tests,
                            finished.threads,
                            finished.seconds,
                            finished.times,
                        );
                        if let Some(profile) = profile {
                            if finished.times.is_some() {
                                shared.profiles.insert(binary.key.clone(), profile);
                            }
                            own.profiles.insert(binary.key.clone(), profile);
                        }
                    }
                    ReportRow {
                        key: binary.key.clone(),
                        exe,
                        threads: finished.threads,
                        seconds: finished.seconds,
                        status: describe_result(&finished.status),
                        counts: finished.outcome.counts,
                    }
                }
                State::Skipped => ReportRow {
                    key: binary.key.clone(),
                    exe,
                    threads: 0,
                    seconds: 0.0,
                    status: "skipped".to_owned(),
                    counts: None,
                },
                State::Listing | State::Waiting | State::Running(_) => ReportRow {
                    key: binary.key.clone(),
                    exe,
                    threads: 0,
                    seconds: 0.0,
                    status: "not started".to_owned(),
                    counts: None,
                },
            };
            rows.push(row);
        }
        Times::read(files_dir).updated_with(own).write(files_dir);
        files::write_or_report(&files_dir.join("report.tsv"), &files::format_report(&rows));
        if let Some(shared_times_dir) = &self.shared_times_dir
            && !shared.durations.is_empty()
        {
            if let Err(err) = fs::create_dir_all(shared_times_dir) {
                eprintln!(
                    "lore-test-launcher: cannot create {}: {err}",
                    shared_times_dir.display()
                );
                return;
            }
            Times::read(shared_times_dir)
                .updated_with(shared)
                .write(shared_times_dir);
        }
    }
}

/// Reads cargo's standard output `stdout` to its end. Takes the test binaries from cargo's
/// messages ([`cargo::parse_message`]) until the build has finished, then writes them to the
/// spool `spool` and releases `test_binaries_lock`, so the runner shim can tell them from doc test
/// binaries ([`record::test_binaries`]). Copies every line that is not a message, and everything
/// after the build, the doc tests' output, to `output`. Returns the build, or `None` where cargo
/// printed no `build-finished` message.
fn relay_cargo_output(
    stdout: ChildStdout,
    output: File,
    spool: &Path,
    test_binaries_lock: File,
) -> Result<Option<Build>, String> {
    let read_error = |err| format!("cannot read cargo's output: {err}");
    let write_error = |err| format!("cannot write cargo's output: {err}");
    let mut stdout = BufReader::new(stdout);
    let mut output = BufWriter::new(output);
    let mut test_binaries = Vec::new();
    let mut build = None;
    let mut line = Vec::new();
    while build.is_none() {
        line.clear();
        if stdout.read_until(b'\n', &mut line).map_err(read_error)? == 0 {
            break;
        }
        match std::str::from_utf8(&line)
            .ok()
            .and_then(cargo::parse_message)
        {
            Some(Message::TestBinary(exe)) => test_binaries.push(exe),
            Some(Message::BuildFinished { success }) => {
                record::write_test_binaries(spool, &test_binaries)
                    .map_err(|err| err.to_string())?;
                test_binaries_lock.unlock().map_err(|err| {
                    format!("cannot release the lock of the list of test binaries: {err}")
                })?;
                build = Some(Build {
                    success,
                    test_binaries: std::mem::take(&mut test_binaries),
                });
            }
            Some(Message::Other) => {}
            None => output.write_all(&line).map_err(write_error)?,
        }
    }
    // Cargo prints no message after `build-finished`.
    io::copy(&mut stdout, &mut output)
        .map_err(|err| format!("cannot copy cargo's output: {err}"))?;
    output.flush().map_err(write_error)?;
    Ok(build)
}

/// Whether the binary of `record` prints its tests' output where its result lines go: with
/// `--nocapture`, `--no-capture` or `--show-output` ([`args::shows_test_output`]), or
/// `RUST_TEST_NOCAPTURE` set to UTF-8 other than `0`, as libtest reads it.
fn record_shows_test_output(record: &Record) -> bool {
    args::shows_test_output(&record.args)
        || record
            .env_var("RUST_TEST_NOCAPTURE")
            .is_some_and(|value| value != "0")
}

/// Whether the times of the result lines of `binary` describe it for the next run: it runs every
/// test ([`args::runs_every_test`]) and doesn't show its tests' output
/// ([`record_shows_test_output`]).
fn keeps_times(binary: &Binary) -> bool {
    binary.runs_every_test && !record_shows_test_output(&binary.record)
}

/// The environment cargo gave a test binary, with the launcher's own `RUST_TEST_THREADS` in
/// place of the doc tests' share cargo ran with, so a test that starts its binary again gives the
/// copy what `cargo test` would.
fn child_env(record: &Record) -> Vec<(OsString, OsString)> {
    record.child_env(std::env::var_os("RUST_TEST_THREADS").as_deref())
}

/// Takes the lock of the launcher's directory `files_dir`, its file `lock`, creating both where
/// missing, and waits while another run holds it. A run empties `out/` and reads its binaries'
/// output from it until it writes the times, so a second run in the same target directory waits
/// for the first.
fn lock_files_dir(files_dir: &Path) -> Result<File, String> {
    fs::create_dir_all(files_dir)
        .map_err(|err| format!("cannot create {}: {err}", files_dir.display()))?;
    let path = files_dir.join("lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    match file.try_lock() {
        Ok(()) => return Ok(file),
        Err(fs::TryLockError::WouldBlock) => eprintln!(
            "lore-test-launcher: waiting for another run, which holds {}",
            path.display()
        ),
        Err(fs::TryLockError::Error(err)) => {
            return Err(format!("cannot lock {}: {err}", path.display()));
        }
    }
    file.lock()
        .map_err(|err| format!("cannot lock {}: {err}", path.display()))?;
    Ok(file)
}

/// One file open twice, for a child's standard output and standard error, so their lines stay
/// in the order the child wrote them.
fn output_file(path: &Path) -> Result<(Stdio, Stdio), String> {
    let file =
        File::create(path).map_err(|err| format!("cannot create {}: {err}", path.display()))?;
    let second = file
        .try_clone()
        .map_err(|err| format!("cannot open {} twice: {err}", path.display()))?;
    Ok((Stdio::from(file), Stdio::from(second)))
}

fn print_file(path: &Path) {
    if let Ok(mut file) = File::open(path) {
        let mut stdout = io::stdout().lock();
        let _ = io::copy(&mut file, &mut stdout);
        let _ = stdout.flush();
    }
}

/// Prints to `stdout` the output a binary's run left in the file `path`, and takes the run's
/// outcome from it as it goes, through buffers of fixed size, with the counts of its summary line
/// where every read of it worked ([`libtest::copy_output`]). Reports a read that failed.
fn print_output(path: &Path, stdout: &mut impl Write) -> (Outcome, Option<Counts>) {
    let (outcome, counts, read) = match File::open(path) {
        Ok(file) => libtest::copy_output(file, &mut *stdout),
        Err(err) => (Outcome::default(), None, Err(err)),
    };
    if let Err(err) = &read {
        eprintln!("lore-test-launcher: cannot read {}: {err}", path.display());
    }
    (outcome, counts)
}

/// The number of tests a binary's listing, `command`, lists, read from its standard output as it
/// comes ([`libtest::count_listed_tests`]). Its standard error goes to the file `stderr_path`, of
/// which the error of a failed listing quotes the start.
fn count_tests(mut command: Command, stderr_path: &Path) -> Result<usize, String> {
    let stderr = File::create(stderr_path)
        .map_err(|err| format!("cannot create {}: {err}", stderr_path.display()))?;
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .map_err(|err| err.to_string())?;
    let listed = match child.stdout.take() {
        Some(stdout) => libtest::count_listed_tests(BufReader::new(stdout)),
        None => Err(io::Error::other("its standard output is not a pipe")),
    };
    let status = child.wait().map_err(|err| err.to_string())?;
    if !status.success() {
        return Err(format!(
            "{}: {}",
            describe_status(status),
            start_of_file(stderr_path).trim()
        ));
    }
    listed.map_err(|err| format!("cannot read its list of tests: {err}"))
}

/// The start of the file `path`, at most [`libtest::MAX_LINE`] bytes of it, as text; empty where
/// the file cannot be read.
fn start_of_file(path: &Path) -> String {
    let mut start = Vec::new();
    if let Ok(file) = File::open(path) {
        let _ = file.take(libtest::MAX_LINE as u64).read_to_end(&mut start);
    }
    String::from_utf8_lossy(&start).into_owned()
}

fn header(binary: &Binary, threads: usize, seconds: Option<f64>) -> String {
    let timing = seconds.map_or_default(|seconds| format!(", {seconds:.1}s"));
    format!(
        "{:>12} {} {} ({}) [{threads} threads{timing}]",
        "Running",
        binary.package,
        binary.target,
        binary.record.exe.display()
    )
}

fn describe_counts(counts: Option<Counts>) -> String {
    counts.map_or_default(|counts| {
        format!(
            ", {} passed, {} failed, {} ignored",
            counts.passed, counts.failed, counts.ignored
        )
    })
}

fn describe_result(status: &Result<ExitStatus, String>) -> String {
    match status {
        Ok(status) if status.success() => "ok".to_owned(),
        Ok(status) => describe_status(*status),
        Err(message) => message.clone(),
    }
}

fn describe_status(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit code {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("killed by signal {signal}");
        }
    }
    status.to_string()
}

/// The command that runs only the test `name` of `binary` again, as the run of `config` does
/// ([`target::rerun_command`]).
fn rerun_command(binary: &Binary, config: &Config, name: &str) -> String {
    let manifest_dir = binary.record.env_var("CARGO_MANIFEST_DIR").map(Path::new);
    target::rerun_command(
        &config.unit_command,
        &binary.package,
        &binary.target,
        manifest_dir,
        &config.rerun_options,
        name,
    )
}
