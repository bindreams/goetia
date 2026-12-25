//! The `goetia` command-line interface: argument parsing plus a testable
//! dispatcher.
//!
//! [`dispatch`] is wired to `goetia::manager::native()` by [`crate`'s bin
//! target](../../src/main.rs), never to [`crate::manager::fake::Fake`]: a CLI
//! that secretly talked to the fake would pass every test here and do nothing
//! on a real machine. On a platform without a backend, every subcommand
//! that needs a manager therefore fails with the `no backend for <platform>
//! yet` message [`crate::manager::native`] returns. `install --dry-run` and
//! `show -f <file>` need no backend (pure generation, or a spec read from a
//! file). `diff` always needs one, `-f` or not.
//!
//! `get_manager`, `is_elevated` and `host` are lazily-invoked closures so that a
//! subcommand that needs none of them never calls it; tests hand in a closure that
//! panics if called. `host` names the command a Windows `protocol: plain` service is
//! registered to run: it is called only by `install --dry-run` of such a daemon,
//! which has no manager to ask. Linux and macOS never call it.

mod color;
pub mod diff;
pub mod disable;
pub mod enable;
mod exit;
pub mod install;
pub mod interactive;
pub mod kill;
pub mod list;
mod messages;
#[cfg(windows)]
mod password;
// Built off Windows for its tests alone: it asks nothing of the system.
#[cfg(any(windows, test))]
mod password_line;
mod refusal;
mod report;
pub mod restart;
pub mod run;
pub mod show;
pub mod start;
pub mod status;
pub mod stop;
mod support;
mod tail;
pub mod uninstall;
pub mod wait;

use std::fmt::Write as _;
use std::io::Write;

use clap::{Parser, Subcommand};

pub use color::{ColorEnv, ColorWhen, StdStreams, Stream, Styling, color_when, style_notices};
/// What `dispatch`'s `is_elevated` should be for a real run, so a crate embedding the CLI needs no
/// dependency of its own to supply it.
pub use cosca::elevation::is_elevated;
pub use exit::ExitCode;

use self::messages::print_labeled;
use crate::error::{EscapedStream, Result, is_escaped};
use crate::manager::ServiceManager;
use crate::message::Label;
use crate::shim::HostCommand;
#[cfg(windows)]
use crate::shim::{CheckPermissions, ShimProvider};

// Windows providers ===================================================================================================

/// The Windows manager whose `protocol: plain` services run the host `provider` supplies, with the
/// folder permission check on. A real account's password not in `GOETIA_SERVICE_PASSWORD` is asked on the
/// console as `asking` says ([`Cli::interactive`]), once for each account.
#[cfg(windows)]
pub fn manager(provider: impl ShimProvider + 'static, asking: interactive::Asking) -> Result<Box<dyn ServiceManager>> {
    let manager = crate::backend::scm::manager::Scm::with_shim(provider, CheckPermissions::Enable);
    Ok(Box::new(match asking {
        interactive::Asking::Yes => manager.with_password_prompt(password::Terminal),
        interactive::Asking::No(absence) => manager.without_password_prompt(absence),
    }))
}

/// goetia.exe's own provider for a build without the stock shim embedded (`cargo install`): it
/// reads `goetia-shim.exe` beside `current_exe()` and places a copy under Program Files. The type
/// stays crate-private; a consumer supplies its own provider.
#[cfg(windows)]
pub fn sibling_stock_shim() -> impl ShimProvider {
    crate::backend::scm::shim::embedded::SiblingStockShim
}

// Cli =================================================================================================================

/// Parses `args` as clap does, except that what clap would print goes through the escaping streams
/// like all other output: a usage error quotes the argument as typed. The text has clap's styles on a
/// styled stream, unless an argument holds a character that is escaped. `Err` is the exit code, with
/// the text already written, to `out` for help and version and to `err` otherwise, as clap does.
pub fn parse<'a, I, T>(args: I, out: Stream<'a>, err: Stream<'a>) -> std::result::Result<Cli, i32>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    let args: Vec<std::ffi::OsString> = args.into_iter().map(Into::into).collect();
    Cli::try_parse_from(&args).map_err(|e| {
        let stream = if e.use_stderr() { err } else { out };
        let text = e.render();
        let (plain, styled) = (text.to_string(), text.ansi().to_string());
        // Among clap's styles, a code that was typed cannot be told from clap's own.
        let typed_codes = || args.iter().any(|arg| arg.to_string_lossy().contains(is_escaped));
        if styled != plain && !typed_codes() && stream.styling() == Styling::Styled {
            let writer = stream.writer;
            let _ = writer.write_all(styled.as_bytes());
            let _ = writer.flush();
        } else {
            let mut stream = EscapedStream::new(stream.writer, Styling::Plain);
            let _ = stream.write_all(plain.as_bytes());
            let _ = stream.flush();
        }
        e.exit_code()
    })
}

#[derive(Parser, Debug)]
#[command(
    name = "goetia",
    version,
    about = "Install the services and scheduled tasks described in goetia.yaml as native daemons.",
    styles = clap::builder::Styles::styled().error(Label::Error.style())
)]
pub struct Cli {
    /// Emit one machine-readable JSON document on stdout instead of text
    /// (design spec §4's global flags). Implemented by `daemon list` and
    /// `daemon status`; every other subcommand refuses it with an
    /// `unsupported` error document and exit `2`, before running anything.
    /// `global` so both `goetia --json daemon list` and
    /// `goetia daemon list --json` work. See [`dispatch`] for the exact
    /// invariant.
    #[arg(long, global = true)]
    pub json: bool,
    /// Reserved for increased output verbosity (repeatable). Accepted and
    /// parsed; not read by `dispatch` yet. Locked in deliberately rather
    /// than half-wired to one subcommand's output:
    /// `cli_accepts_verbose_and_quiet_as_currently_inert` pins this so a
    /// silent behavior change (in either direction) fails a test.
    #[arg(short = 'v', long = "verbose", global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
    /// Reserved to suppress non-essential output. Accepted and parsed; not
    /// read by `dispatch` yet. See `verbose`'s doc comment.
    #[arg(short = 'q', long = "quiet", global = true)]
    pub quiet: bool,
    /// When to write in colour. With `auto`, a terminal gets colour unless its `TERM` is `dumb`; a non-empty `NO_COLOR`
    /// turns that off, and a non-empty `FORCE_COLOR` gives colour to pipes and files too. `always` and `never` override
    /// both variables.
    #[arg(long = color::COLOR_FLAG, global = true, value_enum, default_value_t, value_name = "WHEN")]
    pub color: ColorWhen,
    #[command(subcommand)]
    pub command: Command,
}

impl Cli {
    /// [`Cli::interactive_on`] the console `password::console` finds.
    #[cfg(windows)]
    pub fn interactive(&self) -> interactive::Asking {
        self.interactive_on(password::console())
    }

    /// Whether this command asks on `console`.
    pub fn interactive_on(&self, console: interactive::Console) -> interactive::Asking {
        let Command::Daemon(cmd) = &self.command;
        match cmd {
            DaemonCommand::Install(install::Args { interactive, .. })
            | DaemonCommand::Enable(enable::Args { interactive, .. })
            | DaemonCommand::Disable(disable::Args { interactive, .. }) => interactive.resolve(console),
            DaemonCommand::Uninstall(_)
            | DaemonCommand::Start(_)
            | DaemonCommand::Stop(_)
            | DaemonCommand::Kill(_)
            | DaemonCommand::Restart(_)
            | DaemonCommand::Run(_)
            | DaemonCommand::Status(_)
            | DaemonCommand::List
            | DaemonCommand::Show(_)
            | DaemonCommand::Diff(_) => interactive::Asking::No(crate::error::PromptAbsence::NoPrompt),
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Manage daemons described in goetia.yaml.
    #[command(subcommand)]
    Daemon(DaemonCommand),
}

#[derive(Subcommand, Debug)]
pub enum DaemonCommand {
    /// Register the service or task in goetia.yaml. Neither starts it nor
    /// enables it (a task: arms its schedule); see --start/--enable.
    Install(install::Args),
    /// Stop, remove, and reload — for daemon ids no longer present in any
    /// manifest, so this needs no file.
    Uninstall(uninstall::Args),
    /// Start a daemon now. Does not change its boot-enablement.
    Start(start::Args),
    /// Stop a daemon now. Does not change its boot-enablement.
    ///
    /// With no `--timeout` or `--no-timeout`, the wait comes from the daemon's stop action, so a daemon whose
    /// definition goetia cannot read is refused; either flag runs the stop anyway.
    Stop(stop::Args),
    /// Kill a daemon's running process as a failure, leaving any restart to its restart policy.
    Kill(kill::Args),
    /// Stop then start a daemon. Does not change its boot-enablement.
    ///
    /// With no `--timeout` or `--no-timeout`, the stop's wait comes from the daemon's stop action, so a daemon
    /// whose definition goetia cannot read is refused before anything is stopped; either flag runs the restart
    /// anyway.
    Restart(restart::Args),
    /// Run an idle task once, now: show its output as it is written and exit with the run's own code.
    Run(run::Args),
    /// Enable a daemon at boot; a task: arm its schedule. Does not start it.
    Enable(enable::Args),
    /// Disable a daemon at boot; a task: disarm its schedule. Does not stop it if running.
    Disable(disable::Args),
    /// Report the live state of one or more installed daemons. A task also reports how its last run ended,
    /// when it started, and when its schedule starts the next.
    Status(status::Args),
    /// List every Goetia-managed daemon installed on this host, each with its type (service or task).
    List,
    /// Render a daemon's resolved spec as YAML.
    Show(show::Args),
    /// Show what `install` would change.
    Diff(diff::Args),
}

// dispatch ============================================================================================================

/// Dispatch a parsed [`Cli`] to its subcommand, returning the process exit
/// code. This doc comment is the one place the whole exit-code vocabulary
/// is written down; nothing else in the crate should re-derive it. Each name
/// below is an [`ExitCode`] variant.
///
/// - `0` success. `uninstall` alone also counts an already-absent artifact
///   as success — `Error::NotInstalled` says nothing about the *process*,
///   only the artifact, which is why every other id-verb keeps that same
///   error at `1` instead; see `IdVerbCall::absent_is_success`'s doc
///   comment for the full seven-verb table. An id whose absence was not
///   established is `4` for all seven verbs, `uninstall` included.
/// - `1` error: an operation was attempted and failed, or was refused
///   outright. `kill` of a daemon with no process is this
///   ([`Error::NotRunning`](crate::error::Error::NotRunning)): nothing was killed.
/// - `2` usage: clap rejected the command line before `dispatch` ever ran,
///   or `dispatch` refused to run anything: `--json` on a subcommand that
///   does not implement it, or a wait flag on an `install` with no `--start`
///   to bound. Anchored to clap's own code for a rejected command line (also
///   bash's and argparse's), which [`parse`] returns and `main.rs` exits with.
/// - `3` drift: a determinate "installed state differs from the manifest"
///   answer — `diff` returns it when the daemon would change
///   (`cli::diff::run`, the only place this code is returned).
/// - `4` indeterminate: a question Goetia could not answer, or an operation
///   whose outcome it could not establish. For the id verbs, `install` and
///   `diff`, a failed operation is this exactly when
///   [`Error::is_indeterminate`](crate::error::Error::is_indeterminate).
///   `status <id>` instead maps its errors through `report::status_error`, where
///   anything it cannot attribute is `unusable` (`4`). The rest come
///   from the answer itself: `list`/`status` report an id they own but cannot
///   report on, and an entry `list()` could not classify, as `4`; `diff` and
///   `show` do the same for an "installed but unusable" id, and `show` also for
///   *any* id it cannot find while an aggregate undetermined entry is present,
///   since a null-named entry makes "not installed" unsound for every id at
///   once. `install` reports `Outcome::RefuseUnusable` as `1` because it
///   genuinely failed to install. Anchored to the LSB init-script convention's
///   "service status unknown", the one other exit-code vocabulary this one
///   deliberately agrees with.
/// - `5` conflict: an installed artifact was modified outside Goetia and
///   `--force` was not given. Returned by `cli::install::run` and by
///   `cli::diff::run` for the identical `Outcome::Conflict` — the two places
///   this code is returned. App-specific and anchored to nothing, unlike `2`.
///
/// `run` is the exception to all of the above once a run has ended: it exits with the program's own
/// code, or `128` plus the signal that ended it ([`ExitCode::Run`]). A program's `1` or `4` and
/// goetia's own are indistinguishable. When goetia could not run the task, or could not tell how the
/// run ended, it exits `1` or `4` as above.
///
/// When more than one outcome applies at once (several ids, or the steps of
/// one `install`), the verb returns the greatest [`ExitCode`], which is
/// declared in precedence order: `1 > 4 > 5 > 3 > 0`. That is a rule about
/// which outcome wins, not an ordering of the integers — `5` outranks `3`
/// despite being the larger number. `diff` answers about one daemon and has
/// nothing to combine. `2` never enters that ladder: both refusals that
/// produce it there (`--json` on a subcommand that does not implement it,
/// and a wait flag on an `install` with no `--start`) always happen alone,
/// before any other kind could exist in the same report.
///
/// Whenever `--json` is given together with a subcommand **that clap
/// accepted**, stdout is exactly one JSON document: `list` and `status`
/// render one, and every other subcommand is refused with one below, before
/// it runs.
///
/// What clap short-circuits on never reaches `dispatch`; [`parse`] answers it: `--help` and
/// `--version` print their text and exit `0`, and a usage error (`goetia --json daemon uninstall`,
/// with `<IDS>` missing) is plain text on stderr, with stdout empty, and exits `2`.
pub fn dispatch(
    cli: &Cli,
    get_manager: &dyn Fn() -> Result<Box<dyn ServiceManager>>,
    is_elevated: &dyn Fn() -> bool,
    host: &dyn Fn() -> Result<HostCommand>,
    out: Stream<'_>,
    err: Stream<'_>,
) -> i32 {
    // `out` is left alone under `--json`, which carries the exact text: U+2028 and the direction
    // controls are valid JSON as they are, where the wrapper's `\u{2028}` is not.
    let mut err = EscapedStream::from(err);
    let mut escaped_out;
    let out: &mut dyn Write = if cli.json {
        out.writer
    } else {
        escaped_out = EscapedStream::from(out);
        &mut escaped_out
    };
    run(cli, get_manager, is_elevated, host, out, &mut err).code()
}

fn run(
    cli: &Cli,
    get_manager: &dyn Fn() -> Result<Box<dyn ServiceManager>>,
    is_elevated: &dyn Fn() -> bool,
    host: &dyn Fn() -> Result<HostCommand>,
    out: &mut dyn Write,
    err: &mut EscapedStream<'_>,
) -> ExitCode {
    let Command::Daemon(cmd) = &cli.command;

    // Checked before the match, so a refused `--json` runs nothing at all —
    // which is also why `unsupported` can never combine with another kind.
    if cli.json && !matches!(cmd, DaemonCommand::List | DaemonCommand::Status(_)) {
        let report = report::unsupported(subcommand_name(cmd));
        return report::emit(&report, out, err);
    }

    // A command line goetia will not act on must run nothing, and these rules
    // live here rather than split with clap. `install` without `--start`
    // starts nothing, so a budget named for that start can never be spent.
    // `requires = "start"` cannot express it: `--dry-run` makes `--start` and
    // the wait flags alike inert, and must keep accepting all three.
    // After the `--json` refusal, so that one wins when both apply.
    if matches!(cmd, DaemonCommand::Install(args) if args.wait.was_given() && !args.start && !args.dry_run) {
        print_labeled(err, Label::Error, None, |sink| {
            sink.write_str(
                "`--timeout`/`--no-timeout` need `--start`: `daemon install` on its own starts nothing, so there is \
                 nothing to wait for",
            )
        });
        return ExitCode::Usage;
    }

    match cmd {
        DaemonCommand::Install(args) => install::run(args, get_manager, is_elevated, host, out, err),
        DaemonCommand::Uninstall(args) => uninstall::run(args, get_manager, is_elevated, out, err),
        DaemonCommand::Start(args) => start::run(args, get_manager, is_elevated, out, err),
        DaemonCommand::Stop(args) => stop::run(args, get_manager, is_elevated, out, err),
        DaemonCommand::Kill(args) => kill::run(args, get_manager, is_elevated, out, err),
        DaemonCommand::Restart(args) => restart::run(args, get_manager, is_elevated, out, err),
        DaemonCommand::Run(args) => run::run(args, get_manager, is_elevated, out, err),
        DaemonCommand::Enable(args) => enable::run(args, get_manager, is_elevated, out, err),
        DaemonCommand::Disable(args) => disable::run(args, get_manager, is_elevated, out, err),
        DaemonCommand::Status(args) => status::run(args, cli.json, get_manager, out, err),
        DaemonCommand::List => list::run(cli.json, get_manager, out, err),
        DaemonCommand::Show(args) => show::run(args, get_manager, out, err),
        DaemonCommand::Diff(args) => diff::run(args, get_manager, out, err),
    }
}

/// How each subcommand is spelled on the command line, for the `--json`
/// refusal's message. Derived from the enum rather than from clap so a new
/// variant cannot silently be refused as something else.
fn subcommand_name(cmd: &DaemonCommand) -> &'static str {
    match cmd {
        DaemonCommand::Install(_) => "install",
        DaemonCommand::Uninstall(_) => "uninstall",
        DaemonCommand::Start(_) => "start",
        DaemonCommand::Stop(_) => "stop",
        DaemonCommand::Kill(_) => "kill",
        DaemonCommand::Restart(_) => "restart",
        DaemonCommand::Run(_) => "run",
        DaemonCommand::Enable(_) => "enable",
        DaemonCommand::Disable(_) => "disable",
        DaemonCommand::Status(_) => "status",
        DaemonCommand::List => "list",
        DaemonCommand::Show(_) => "show",
        DaemonCommand::Diff(_) => "diff",
    }
}
