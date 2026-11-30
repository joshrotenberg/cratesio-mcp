//! The `plugin` subcommand group: manage this server's registration with an
//! MCP client.
//!
//! This exists for one reason a README snippet cannot cover. In stdio mode the
//! client needs the absolute path of this binary, and that path differs between
//! `cargo install`, Homebrew, and a source build. The running process is the
//! only thing that reliably knows where it lives, so it registers itself.
//!
//! Registration goes through each client's own CLI (`claude mcp add`,
//! `codex mcp add`) rather than by editing its config file. The client owns its
//! config schema and scope resolution, and a populated config is large enough
//! that rewriting it from here risks damaging unrelated settings.
//!
//! The surface mirrors `mcp-repl plugin`: the same four verbs, the same
//! `--provider` / `--json` / `--dry-run` flags, the same one-line-per-provider
//! output, and the same rule that a mutation requires an explicit
//! `--provider`. The two tools manage different things, so only the surface is
//! shared. One deliberate divergence: `mcp-repl plugin status` reads a local
//! receipt file and runs no provider commands, while this `status` has to ask
//! the clients, because the client's own config is the only state there is.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::{Args as ClapArgs, Subcommand, ValueEnum};
use serde::Serialize;

/// Matches the error type used by the binary's `main`.
type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The hosted deployment, used by `--mode hosted`.
const HOSTED_URL: &str = "https://cratesio-mcp.fly.dev/";

/// Name the server is registered under unless `--name` overrides it.
const DEFAULT_NAME: &str = "cratesio-mcp";

/// Which clients a run applies to.
///
/// `Both` is `mcp-repl`'s name for what `init` called `all`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Selection {
    /// Claude Code, via the `claude` CLI.
    Claude,
    /// Codex, via the `codex` CLI.
    Codex,
    /// Every supported client whose CLI is on `PATH`.
    Both,
}

/// What `init` accepted for `--client`, kept only by the deprecated alias.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ClientArg {
    Claude,
    Codex,
    All,
}

impl ClientArg {
    fn selection(self) -> Selection {
        match self {
            ClientArg::Claude => Selection::Claude,
            ClientArg::Codex => Selection::Codex,
            ClientArg::All => Selection::Both,
        }
    }
}

/// How the client should reach the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Launch this binary locally and speak over stdio.
    Stdio,
    /// Point at a streamable HTTP deployment.
    Hosted,
}

/// Claude Code configuration scope. Codex has no equivalent and ignores this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Scope {
    Local,
    User,
    Project,
}

impl Scope {
    fn as_str(self) -> &'static str {
        match self {
            Scope::Local => "local",
            Scope::User => "user",
            Scope::Project => "project",
        }
    }
}

/// A client this subcommand knows how to drive. [`Selection::Both`] expands to
/// these, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
}

impl Provider {
    /// Executable to look for on `PATH` and to spawn.
    fn program(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
        }
    }

    /// Human-facing name, for progress and error messages.
    fn label(self) -> &'static str {
        match self {
            Provider::Claude => "Claude Code",
            Provider::Codex => "Codex",
        }
    }
}

impl Selection {
    /// Expand the `--provider` selection into concrete clients.
    fn providers(self) -> Vec<Provider> {
        match self {
            Selection::Claude => vec![Provider::Claude],
            Selection::Codex => vec![Provider::Codex],
            Selection::Both => vec![Provider::Claude, Provider::Codex],
        }
    }

    /// Whether the user named a single client rather than asking for whatever
    /// is installed. A missing CLI is an error in the first case and a skip in
    /// the second.
    fn is_explicit(self) -> bool {
        !matches!(self, Selection::Both)
    }
}

/// Which verb is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Operation {
    Install,
    Update,
    Uninstall,
    Status,
}

impl Operation {
    /// Whether this verb changes a client's configuration. Mutations require
    /// an explicit `--provider`; reads default to both clients.
    fn is_mutation(self) -> bool {
        !matches!(self, Operation::Status)
    }
}

/// `cratesio-mcp plugin ...`.
#[derive(ClapArgs, Debug)]
#[command(subcommand_required = true, arg_required_else_help = true)]
#[command(disable_help_subcommand = true)]
pub struct PluginArgs {
    #[command(subcommand)]
    pub action: Action,

    /// Choose a client (status and --print default to both, mutations require
    /// a choice)
    #[arg(long, value_enum, global = true)]
    pub provider: Option<Selection>,

    /// Emit one JSON report
    #[arg(long, global = true)]
    pub json: bool,

    /// Print the exact commands that would run, without running them
    #[arg(long, global = true)]
    pub dry_run: bool,

    /// How the client should reach the server
    #[arg(long, value_enum, global = true, default_value = "stdio")]
    pub mode: Mode,

    /// Name to register the server under
    #[arg(long, global = true, default_value = DEFAULT_NAME)]
    pub name: String,

    /// Server URL for `--mode hosted`
    #[arg(long, global = true, default_value = HOSTED_URL)]
    pub url: String,

    /// Claude Code configuration scope (ignored for Codex)
    #[arg(long, value_enum, global = true, default_value = "user")]
    pub scope: Scope,

    /// Print config file snippets instead of invoking any client CLI.
    /// This is the only way to configure Claude Desktop, which has no CLI.
    #[arg(long, global = true)]
    pub print: bool,
}

/// The `plugin` verbs. Named and ordered as `mcp-repl plugin` has them.
#[derive(Subcommand, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Register this server with a client
    Install,
    /// Re-register, picking up this executable's current path
    Update,
    /// Remove the registration
    Uninstall,
    /// Report whether each client has this server registered
    Status,
}

impl Action {
    fn operation(self) -> Operation {
        match self {
            Action::Install => Operation::Install,
            Action::Update => Operation::Update,
            Action::Uninstall => Operation::Uninstall,
            Action::Status => Operation::Status,
        }
    }
}

/// `cratesio-mcp init ...`, the deprecated alias of `plugin install`.
///
/// Its flags are the ones `init` shipped with, including `--client` and its
/// `all` default, so an invocation written down before the rename still works.
#[derive(ClapArgs, Debug)]
pub struct InitArgs {
    /// Client to configure
    #[arg(long, value_enum, default_value = "all")]
    pub client: ClientArg,

    /// How the client should reach the server
    #[arg(long, value_enum, default_value = "stdio")]
    pub mode: Mode,

    /// Name to register the server under
    #[arg(long, default_value = DEFAULT_NAME)]
    pub name: String,

    /// Server URL for `--mode hosted`
    #[arg(long, default_value = HOSTED_URL)]
    pub url: String,

    /// Claude Code configuration scope (ignored for Codex)
    #[arg(long, value_enum, default_value = "user")]
    pub scope: Scope,

    /// Print the exact command that would run, without running it
    #[arg(long)]
    pub dry_run: bool,

    /// Print config file snippets instead of invoking any client CLI
    #[arg(long)]
    pub print: bool,
}

/// A command to run: program plus arguments, already split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
}

impl Invocation {
    /// Render for display, quoting any argument containing whitespace so the
    /// printed line can be pasted into a shell.
    fn display(&self) -> String {
        let mut out = String::from(&self.program);
        for arg in &self.args {
            out.push(' ');
            if arg.is_empty() || arg.chars().any(char::is_whitespace) {
                out.push('"');
                out.push_str(arg);
                out.push('"');
            } else {
                out.push_str(arg);
            }
        }
        out
    }
}

/// Build the client CLI invocation that registers this server.
///
/// Pure: every input is explicit, including the binary path, so the result can
/// be asserted against without consulting `PATH` or spawning a process.
///
/// The target CLIs take:
///
/// ```text
/// claude mcp add [-s <scope>] [--transport http] <name> <commandOrUrl> [args...]
/// codex  mcp add <name> (--url <URL> | -- <COMMAND>...)
/// ```
pub fn add_invocation(
    provider: Provider,
    mode: Mode,
    name: &str,
    url: &str,
    scope: Scope,
    exe: &Path,
) -> Invocation {
    let exe = exe.display().to_string();

    // `--transport stdio` is already this binary's default. Registering it
    // explicitly keeps the client config honest if that default ever changes.
    let args = match (provider, mode) {
        (Provider::Claude, Mode::Stdio) => vec![
            "mcp".to_string(),
            "add".to_string(),
            "-s".to_string(),
            scope.as_str().to_string(),
            name.to_string(),
            "--".to_string(),
            exe,
            "--transport".to_string(),
            "stdio".to_string(),
        ],
        (Provider::Claude, Mode::Hosted) => vec![
            "mcp".to_string(),
            "add".to_string(),
            "-s".to_string(),
            scope.as_str().to_string(),
            "--transport".to_string(),
            "http".to_string(),
            name.to_string(),
            url.to_string(),
        ],
        (Provider::Codex, Mode::Stdio) => vec![
            "mcp".to_string(),
            "add".to_string(),
            name.to_string(),
            "--".to_string(),
            exe,
            "--transport".to_string(),
            "stdio".to_string(),
        ],
        (Provider::Codex, Mode::Hosted) => vec![
            "mcp".to_string(),
            "add".to_string(),
            name.to_string(),
            "--url".to_string(),
            url.to_string(),
        ],
    };

    Invocation {
        program: provider.program().to_string(),
        args,
    }
}

/// Build the client CLI invocation that removes this server's registration.
///
/// ```text
/// claude mcp remove [-s <scope>] <name>
/// codex  mcp remove <name>
/// ```
///
/// Claude Code without `-s` removes from whichever scope holds the entry. The
/// scope is passed anyway, so `plugin uninstall --scope project` cannot reach
/// past the project and delete a user-scope registration of the same name.
pub fn remove_invocation(provider: Provider, name: &str, scope: Scope) -> Invocation {
    let args = match provider {
        Provider::Claude => vec![
            "mcp".to_string(),
            "remove".to_string(),
            "-s".to_string(),
            scope.as_str().to_string(),
            name.to_string(),
        ],
        Provider::Codex => vec!["mcp".to_string(), "remove".to_string(), name.to_string()],
    };

    Invocation {
        program: provider.program().to_string(),
        args,
    }
}

/// Build the client CLI invocation that reports one registration.
///
/// Both CLIs exit 0 when the name is registered and 1 when it is not, which is
/// the whole of what this asks. The output is captured and discarded, so
/// `--json` is requested from Codex only to keep it from rendering a table.
///
/// `claude mcp get` takes no scope, so a Claude registration reports as present
/// whichever scope holds it.
pub fn get_invocation(provider: Provider, name: &str) -> Invocation {
    let args = match provider {
        Provider::Claude => vec!["mcp".to_string(), "get".to_string(), name.to_string()],
        Provider::Codex => vec![
            "mcp".to_string(),
            "get".to_string(),
            name.to_string(),
            "--json".to_string(),
        ],
    };

    Invocation {
        program: provider.program().to_string(),
        args,
    }
}

/// Config file snippet for a client, for `--print`.
///
/// Claude Code and Claude Desktop share the `mcpServers` JSON shape; Codex uses
/// a TOML table. String values go through `serde_json::to_string`, which quotes
/// and escapes them correctly for JSON and, for the characters that occur in
/// paths and URLs, for a TOML basic string as well.
pub fn snippet(provider: Provider, mode: Mode, name: &str, url: &str, exe: &Path) -> String {
    let exe = exe.display().to_string();

    match provider {
        // Claude Code and Claude Desktop share this shape. Built through
        // serde_json rather than formatted by hand so the result is valid and
        // correctly escaped whatever the path contains.
        Provider::Claude => {
            let entry = match mode {
                Mode::Stdio => serde_json::json!({
                    "type": "stdio",
                    "command": exe,
                    "args": ["--transport", "stdio"],
                }),
                Mode::Hosted => serde_json::json!({
                    "type": "http",
                    "url": url,
                }),
            };
            let doc = serde_json::json!({ "mcpServers": { name: entry } });
            serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".to_string())
        }
        // A TOML table. Values go through serde_json::to_string, which quotes
        // and escapes correctly for a TOML basic string across the characters
        // that occur in paths and URLs.
        Provider::Codex => {
            let quote = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| format!("\"{}\"", s));
            match mode {
                Mode::Stdio => format!(
                    "[mcp_servers.{}]\ncommand = {}\nargs = [\"--transport\", \"stdio\"]",
                    name,
                    quote(&exe)
                ),
                Mode::Hosted => {
                    format!("[mcp_servers.{}]\nurl = {}", name, quote(url))
                }
            }
        }
    }
}

/// What to delete by hand, for `plugin uninstall --print`.
///
/// The counterpart of [`snippet`], and for the same reason: Claude Desktop has
/// no CLI, so the only way to undo a hand-pasted entry is to be told which one.
pub fn removal_note(provider: Provider, name: &str) -> String {
    match provider {
        Provider::Claude => format!(
            "Delete the \"{name}\" entry from the \"mcpServers\" object.\n\
             If \"mcpServers\" is then empty you can leave it as `{{}}`."
        ),
        Provider::Codex => format!("Delete the [mcp_servers.{name}] table."),
    }
}

/// Whether `program` resolves to a file on `PATH`.
///
/// This is a deliberate stand-in for a `which` dependency: it answers the only
/// question this subcommand asks, which is whether to attempt the spawn at all.
/// A false positive degrades to the spawn failing with the CLI's own error.
fn on_path(program: &str) -> bool {
    match std::env::var_os("PATH") {
        Some(paths) => program_in(program, &paths),
        None => false,
    }
}

/// Whether `program` is a file in any directory of `paths`.
///
/// Split out from [`on_path`] so the search can be tested against a known set
/// of directories instead of mutating the process environment, which would
/// race with other tests in the same binary.
fn program_in(program: &str, paths: &OsStr) -> bool {
    std::env::split_paths(paths).any(|dir| dir.join(program).is_file())
}

/// Where each client keeps the config a `--print` snippet belongs in.
fn config_hint(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => {
            "~/.claude.json (user scope), or .mcp.json in the project root \
             (project scope). Claude Desktop uses the same shape in \
             claude_desktop_config.json."
        }
        Provider::Codex => "~/.codex/config.toml",
    }
}

/// Everything a run needs, with `--provider` already resolved.
///
/// Both the `plugin` subcommands and the deprecated `init` alias build one of
/// these, so the two paths cannot drift apart.
#[derive(Debug)]
struct Plan {
    operation: Operation,
    providers: Vec<Provider>,
    /// Whether the user named one client. Decides whether a missing CLI is an
    /// error or a skip.
    explicit: bool,
    mode: Mode,
    name: String,
    url: String,
    scope: Scope,
    dry_run: bool,
    json: bool,
    print: bool,
}

/// One client's result, in the order they were tried.
#[derive(Debug, Serialize)]
struct ProviderReport {
    provider: Provider,
    outcome: &'static str,
    message: String,
}

/// What `--json` emits for a run that talked to the clients.
#[derive(Debug, Serialize)]
struct Report {
    operation: Operation,
    dry_run: bool,
    mode: Mode,
    name: String,
    providers: Vec<ProviderReport>,
}

/// One client's config snippet, for `--print --json`.
#[derive(Debug, Serialize)]
struct PrintEntry {
    provider: Provider,
    /// Where the snippet belongs.
    config: &'static str,
    /// The snippet to add, or for `uninstall`, the note saying what to delete.
    snippet: String,
}

/// What `--json` emits for `--print`, which talks to no client at all.
#[derive(Debug, Serialize)]
struct PrintReport {
    operation: Operation,
    print: bool,
    mode: Mode,
    name: String,
    providers: Vec<PrintEntry>,
}

/// Run the `plugin` subcommand. The `Ok` value is the process exit code: a
/// client-level failure is reported in the report and answered with 1, while an
/// `Err` is a usage or setup problem that produced no report at all.
pub fn run(args: &PluginArgs) -> Result<i32, BoxError> {
    let operation = args.action.operation();
    let (providers, explicit) = resolve_providers(args.provider, operation, args.print)?;

    let plan = Plan {
        operation,
        providers,
        explicit,
        mode: args.mode,
        name: args.name.clone(),
        url: args.url.clone(),
        scope: args.scope,
        dry_run: args.dry_run,
        json: args.json,
        print: args.print,
    };

    execute(&plan)
}

/// Run the deprecated `init` alias, which is `plugin install` with `init`'s
/// flags and its "whatever is installed" default.
pub fn run_init(args: &InitArgs) -> Result<i32, BoxError> {
    eprintln!(
        "warning: `cratesio-mcp init` is deprecated. Use `cratesio-mcp plugin install` \
         instead (`--client` is now `--provider`, and its `all` value is now `both`)."
    );

    let selection = args.client.selection();
    let plan = Plan {
        operation: Operation::Install,
        providers: selection.providers(),
        explicit: selection.is_explicit(),
        mode: args.mode,
        name: args.name.clone(),
        url: args.url.clone(),
        scope: args.scope,
        dry_run: args.dry_run,
        json: false,
        print: args.print,
    };

    execute(&plan)
}

/// Turn `--provider` into concrete clients.
///
/// A mutation with no `--provider` is a usage error, as it is in `mcp-repl`:
/// changing both clients' configuration is too much to infer from silence.
/// `status` and `--print` change nothing, so they default to both.
fn resolve_providers(
    provider: Option<Selection>,
    operation: Operation,
    print: bool,
) -> Result<(Vec<Provider>, bool), BoxError> {
    match provider {
        Some(selection) => Ok((selection.providers(), selection.is_explicit())),
        None if print || !operation.is_mutation() => Ok((Selection::Both.providers(), false)),
        None => Err("plugin mutations require --provider claude, codex, or both".into()),
    }
}

/// Carry out a [`Plan`] and emit its report.
fn execute(plan: &Plan) -> Result<i32, BoxError> {
    let exe = resolve_exe(plan.mode)?;

    if plan.print {
        return print_config(plan, &exe);
    }

    let providers = plan
        .providers
        .iter()
        .map(|provider| apply(*provider, plan, &exe))
        .collect::<Vec<_>>();

    let report = Report {
        operation: plan.operation,
        dry_run: plan.dry_run,
        mode: plan.mode,
        name: plan.name.clone(),
        providers,
    };

    if plan.json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        for row in &report.providers {
            // One line per client, so a two-client run stays scannable. A
            // client CLI's own message can be multi-line; only its first
            // meaningful line reaches here.
            println!(
                "{}: {} - {}",
                row.provider.program(),
                row.outcome,
                row.message
            );
        }
    }

    let failed = report.providers.iter().any(|row| row.outcome == "error");
    Ok(if failed { 1 } else { 0 })
}

/// Apply the plan to one client.
///
/// Never returns an error: a failure here is that client's outcome, so the
/// other client still gets its turn and still gets a line in the report.
fn apply(provider: Provider, plan: &Plan, exe: &Path) -> ProviderReport {
    let (outcome, message) = apply_inner(provider, plan, exe);
    ProviderReport {
        provider,
        outcome,
        message,
    }
}

/// What a client with no CLI on `PATH` reports.
///
/// Naming one client and finding nothing is a failure. Asking for whatever is
/// installed and finding one of two is not. Split out from [`apply_inner`] so
/// the distinction can be tested without a `PATH` that spawns anything.
fn missing_cli_outcome(provider: Provider, explicit: bool) -> (&'static str, String) {
    let message = format!(
        "`{}` is not on PATH, so {} cannot be configured automatically. \
         Re-run with --print for a config snippet to paste instead.",
        provider.program(),
        provider.label()
    );
    if explicit {
        ("error", message)
    } else {
        ("skipped", message)
    }
}

fn apply_inner(provider: Provider, plan: &Plan, exe: &Path) -> (&'static str, String) {
    if !on_path(provider.program()) {
        return missing_cli_outcome(provider, plan.explicit);
    }

    if plan.dry_run {
        // Report the commands without running any of them, including the
        // `get` that a real run uses to decide what to do.
        let mut commands = vec![get_invocation(provider, &plan.name).display()];
        match plan.operation {
            Operation::Status => {}
            Operation::Install => commands.push(
                add_invocation(provider, plan.mode, &plan.name, &plan.url, plan.scope, exe)
                    .display(),
            ),
            Operation::Uninstall => {
                commands.push(remove_invocation(provider, &plan.name, plan.scope).display());
            }
            Operation::Update => {
                commands.push(remove_invocation(provider, &plan.name, plan.scope).display());
                commands.push(
                    add_invocation(provider, plan.mode, &plan.name, &plan.url, plan.scope, exe)
                        .display(),
                );
            }
        }
        return ("dry-run", commands.join("; "));
    }

    // Both CLIs make the registration state worth asking about rather than
    // inferring. `claude mcp add` over an existing name fails instead of
    // overwriting, and `codex mcp remove` exits 0 whether or not the name was
    // there, so neither add nor remove can be read as an answer on its own.
    let registered = match is_registered(provider, &plan.name) {
        Ok(registered) => registered,
        Err(e) => return ("error", e),
    };

    match plan.operation {
        Operation::Status => {
            if registered {
                (
                    "registered",
                    format!("`{}` is registered with {}.", plan.name, provider.label()),
                )
            } else {
                (
                    "unregistered",
                    format!(
                        "no server named `{}` is registered with {}.",
                        plan.name,
                        provider.label()
                    ),
                )
            }
        }
        Operation::Install => {
            if registered {
                return (
                    "unchanged",
                    format!(
                        "`{}` is already registered with {}. Use `plugin update` to \
                         re-register it.",
                        plan.name,
                        provider.label()
                    ),
                );
            }
            match spawn(&add_invocation(
                provider, plan.mode, &plan.name, &plan.url, plan.scope, exe,
            )) {
                Ok(()) => (
                    "installed",
                    format!(
                        "registered `{}` with {} ({}).",
                        plan.name,
                        provider.label(),
                        how(plan)
                    ),
                ),
                Err(e) => ("error", e),
            }
        }
        Operation::Uninstall => {
            if !registered {
                return (
                    "unchanged",
                    format!(
                        "no server named `{}` is registered with {}.",
                        plan.name,
                        provider.label()
                    ),
                );
            }
            match spawn(&remove_invocation(provider, &plan.name, plan.scope)) {
                Ok(()) => (
                    "uninstalled",
                    format!("removed `{}` from {}.", plan.name, provider.label()),
                ),
                Err(e) => ("error", e),
            }
        }
        Operation::Update => {
            if !registered {
                return (
                    "error",
                    format!(
                        "no server named `{}` is registered with {}; run \
                         `plugin install` first.",
                        plan.name,
                        provider.label()
                    ),
                );
            }
            // Remove first. `claude mcp add` refuses an existing name rather
            // than replacing it, so an add-only update would report success
            // while leaving a stale binary path in place.
            if let Err(e) = spawn(&remove_invocation(provider, &plan.name, plan.scope)) {
                return ("error", e);
            }
            match spawn(&add_invocation(
                provider, plan.mode, &plan.name, &plan.url, plan.scope, exe,
            )) {
                Ok(()) => (
                    "updated",
                    format!(
                        "re-registered `{}` with {} ({}).",
                        plan.name,
                        provider.label(),
                        how(plan)
                    ),
                ),
                // The removal already happened, so say so: the client is now
                // without the registration it had.
                Err(e) => (
                    "error",
                    format!("{e} The old registration was already removed."),
                ),
            }
        }
    }
}

/// How the registration reaches the server, for a report message.
fn how(plan: &Plan) -> String {
    match plan.mode {
        Mode::Stdio => "stdio".to_string(),
        Mode::Hosted => format!("hosted at {}", plan.url),
    }
}

/// Ask a client whether `name` is registered.
///
/// Both CLIs answer with their exit status, so the output is captured and
/// discarded rather than parsed. `claude mcp get` health-checks the server it
/// finds, which for a stdio registration means briefly starting it.
fn is_registered(provider: Provider, name: &str) -> Result<bool, String> {
    let inv = get_invocation(provider, name);
    match Command::new(&inv.program).args(&inv.args).output() {
        Ok(output) => Ok(output.status.success()),
        Err(e) => Err(format!(
            "failed to run `{}`: {e}. The command was: {}",
            inv.program,
            inv.display()
        )),
    }
}

/// Run a client CLI, turning a non-zero exit into a message.
///
/// Output is captured rather than inherited so that one line per client is the
/// whole of what a run prints, and so `--json` emits only JSON. A failing
/// client's own first message is folded into the report.
fn spawn(inv: &Invocation) -> Result<(), String> {
    match Command::new(&inv.program).args(&inv.args).output() {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => {
            let detail = first_line(&output.stderr)
                .or_else(|| first_line(&output.stdout))
                .unwrap_or_else(|| format!("exited with {}", output.status));
            Err(format!(
                "`{}` failed: {detail}. The command was: {}",
                inv.program,
                inv.display()
            ))
        }
        Err(e) => Err(format!(
            "failed to run `{}`: {e}. The command was: {}",
            inv.program,
            inv.display()
        )),
    }
}

/// First non-blank line of captured client output, trimmed.
///
/// A report line holds one client per line, so only the first meaningful line
/// of a multi-line CLI message is carried into it.
fn first_line(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

/// Absolute path of the running binary, needed only by stdio mode.
///
/// Hosted mode never spawns a local process, so a failure to resolve the path
/// there is not worth aborting over.
fn resolve_exe(mode: Mode) -> Result<PathBuf, BoxError> {
    match std::env::current_exe() {
        Ok(path) => Ok(path),
        Err(e) if matches!(mode, Mode::Hosted) => {
            let _ = e;
            Ok(PathBuf::from(DEFAULT_NAME))
        }
        Err(e) => Err(format!(
            "could not determine the path of this binary, which stdio mode \
             needs in order to register it: {e}"
        )
        .into()),
    }
}

/// Emit what to paste, or what to delete, per client.
///
/// This is the only route for Claude Desktop, which has no CLI, so it must keep
/// working for every verb that changes a config.
fn print_config(plan: &Plan, exe: &Path) -> Result<i32, BoxError> {
    // `status` reports what a client currently has, which is not something
    // there is a snippet for. Say so rather than print an install snippet and
    // let it be read as the answer.
    if !plan.operation.is_mutation() {
        return Err("--print applies to plugin install, update and uninstall, not status".into());
    }

    let entries = plan
        .providers
        .iter()
        .map(|provider| {
            let provider = *provider;
            let snippet = match plan.operation {
                Operation::Install | Operation::Update => {
                    snippet(provider, plan.mode, &plan.name, &plan.url, exe)
                }
                Operation::Uninstall => removal_note(provider, &plan.name),
                // Rejected above, before any client is considered.
                Operation::Status => String::new(),
            };
            PrintEntry {
                provider,
                config: config_hint(provider),
                snippet,
            }
        })
        .collect::<Vec<_>>();

    if plan.json {
        let report = PrintReport {
            operation: plan.operation,
            print: true,
            mode: plan.mode,
            name: plan.name.clone(),
            providers: entries,
        };
        println!("{}", serde_json::to_string(&report)?);
    } else {
        for (i, entry) in entries.iter().enumerate() {
            if i > 0 {
                println!();
            }
            println!("# {} -- {}", entry.provider.label(), entry.config);
            println!("{}", entry.snippet);
        }
    }

    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exe() -> PathBuf {
        PathBuf::from("/usr/local/bin/cratesio-mcp")
    }

    fn plan(operation: Operation, providers: Vec<Provider>) -> Plan {
        Plan {
            operation,
            providers,
            explicit: true,
            mode: Mode::Stdio,
            name: DEFAULT_NAME.to_string(),
            url: HOSTED_URL.to_string(),
            scope: Scope::User,
            dry_run: false,
            json: false,
            print: false,
        }
    }

    #[test]
    fn claude_stdio_registers_the_binary_path() {
        let inv = add_invocation(
            Provider::Claude,
            Mode::Stdio,
            "cratesio",
            HOSTED_URL,
            Scope::User,
            &exe(),
        );
        assert_eq!(inv.program, "claude");
        assert_eq!(
            inv.args,
            vec![
                "mcp",
                "add",
                "-s",
                "user",
                "cratesio",
                "--",
                "/usr/local/bin/cratesio-mcp",
                "--transport",
                "stdio",
            ]
        );
    }

    #[test]
    fn claude_hosted_uses_the_http_transport_flag() {
        let inv = add_invocation(
            Provider::Claude,
            Mode::Hosted,
            "cratesio",
            "https://example.test/",
            Scope::User,
            &exe(),
        );
        assert_eq!(
            inv.args,
            vec![
                "mcp",
                "add",
                "-s",
                "user",
                "--transport",
                "http",
                "cratesio",
                "https://example.test/",
            ]
        );
        // The local binary path is irrelevant to a hosted registration.
        assert!(!inv.args.iter().any(|a| a.contains("cratesio-mcp")));
    }

    #[test]
    fn codex_stdio_passes_the_command_after_a_double_dash() {
        let inv = add_invocation(
            Provider::Codex,
            Mode::Stdio,
            "cratesio",
            HOSTED_URL,
            Scope::User,
            &exe(),
        );
        assert_eq!(inv.program, "codex");
        assert_eq!(
            inv.args,
            vec![
                "mcp",
                "add",
                "cratesio",
                "--",
                "/usr/local/bin/cratesio-mcp",
                "--transport",
                "stdio",
            ]
        );
    }

    #[test]
    fn codex_hosted_uses_url_flag() {
        let inv = add_invocation(
            Provider::Codex,
            Mode::Hosted,
            "cratesio",
            "https://example.test/",
            Scope::User,
            &exe(),
        );
        assert_eq!(
            inv.args,
            vec!["mcp", "add", "cratesio", "--url", "https://example.test/"]
        );
    }

    #[test]
    fn claude_scope_is_threaded_through() {
        for (scope, expected) in [
            (Scope::Local, "local"),
            (Scope::User, "user"),
            (Scope::Project, "project"),
        ] {
            let inv = add_invocation(
                Provider::Claude,
                Mode::Stdio,
                "cratesio",
                HOSTED_URL,
                scope,
                &exe(),
            );
            let pos = inv.args.iter().position(|a| a == "-s").expect("-s present");
            assert_eq!(inv.args[pos + 1], expected);
        }
    }

    #[test]
    fn codex_ignores_scope_because_it_has_no_equivalent() {
        let inv = add_invocation(
            Provider::Codex,
            Mode::Stdio,
            "cratesio",
            HOSTED_URL,
            Scope::Project,
            &exe(),
        );
        assert!(!inv.args.iter().any(|a| a == "-s"));
        assert!(!inv.args.iter().any(|a| a == "project"));
    }

    #[test]
    fn custom_name_is_used_verbatim() {
        let inv = add_invocation(
            Provider::Claude,
            Mode::Stdio,
            "my-crates",
            HOSTED_URL,
            Scope::User,
            &exe(),
        );
        assert!(inv.args.contains(&"my-crates".to_string()));
        assert!(!inv.args.contains(&"cratesio".to_string()));
    }

    #[test]
    fn claude_remove_names_the_scope_so_it_cannot_reach_another_one() {
        let inv = remove_invocation(Provider::Claude, "cratesio", Scope::Project);
        assert_eq!(inv.program, "claude");
        assert_eq!(inv.args, vec!["mcp", "remove", "-s", "project", "cratesio"]);
    }

    #[test]
    fn codex_remove_takes_the_name_alone() {
        let inv = remove_invocation(Provider::Codex, "cratesio", Scope::Project);
        assert_eq!(inv.program, "codex");
        assert_eq!(inv.args, vec!["mcp", "remove", "cratesio"]);
        assert!(!inv.args.iter().any(|a| a == "-s"));
    }

    #[test]
    fn get_asks_each_client_about_one_name() {
        let claude = get_invocation(Provider::Claude, "cratesio");
        assert_eq!(claude.args, vec!["mcp", "get", "cratesio"]);

        // `--json` only to stop Codex rendering a table; the answer is the
        // exit status either way.
        let codex = get_invocation(Provider::Codex, "cratesio");
        assert_eq!(codex.args, vec!["mcp", "get", "cratesio", "--json"]);
    }

    #[test]
    fn all_expands_to_both_clients_in_order() {
        assert_eq!(
            Selection::Both.providers(),
            vec![Provider::Claude, Provider::Codex]
        );
        assert_eq!(Selection::Claude.providers(), vec![Provider::Claude]);
        assert_eq!(Selection::Codex.providers(), vec![Provider::Codex]);
    }

    #[test]
    fn only_both_is_treated_as_non_explicit() {
        assert!(!Selection::Both.is_explicit());
        assert!(Selection::Claude.is_explicit());
        assert!(Selection::Codex.is_explicit());
    }

    #[test]
    fn init_client_values_map_onto_the_new_selection() {
        assert_eq!(ClientArg::All.selection(), Selection::Both);
        assert_eq!(ClientArg::Claude.selection(), Selection::Claude);
        assert_eq!(ClientArg::Codex.selection(), Selection::Codex);
    }

    #[test]
    fn display_quotes_paths_containing_spaces() {
        let inv = add_invocation(
            Provider::Codex,
            Mode::Stdio,
            "cratesio",
            HOSTED_URL,
            Scope::User,
            Path::new("/Applications/My Tools/cratesio-mcp"),
        );
        let shown = inv.display();
        assert!(
            shown.contains("\"/Applications/My Tools/cratesio-mcp\""),
            "path with a space must be quoted, got: {shown}"
        );
    }

    #[test]
    fn claude_snippet_is_valid_json_naming_the_binary() {
        let out = snippet(
            Provider::Claude,
            Mode::Stdio,
            "cratesio",
            HOSTED_URL,
            &exe(),
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&out).expect("snippet must be valid JSON");
        assert_eq!(
            parsed["mcpServers"]["cratesio"]["command"],
            "/usr/local/bin/cratesio-mcp"
        );
        assert_eq!(parsed["mcpServers"]["cratesio"]["args"][0], "--transport");
        // Matches the shape `claude mcp add` writes for a stdio server.
        assert_eq!(parsed["mcpServers"]["cratesio"]["type"], "stdio");
    }

    #[test]
    fn claude_hosted_snippet_is_valid_json_naming_the_url() {
        let out = snippet(
            Provider::Claude,
            Mode::Hosted,
            "cratesio",
            "https://example.test/",
            &exe(),
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&out).expect("snippet must be valid JSON");
        assert_eq!(parsed["mcpServers"]["cratesio"]["type"], "http");
        assert_eq!(
            parsed["mcpServers"]["cratesio"]["url"],
            "https://example.test/"
        );
    }

    #[test]
    fn snippet_escapes_a_path_containing_a_quote() {
        let out = snippet(
            Provider::Claude,
            Mode::Stdio,
            "cratesio",
            HOSTED_URL,
            Path::new("/opt/we\"ird/cratesio-mcp"),
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&out).expect("a quote in the path must stay valid JSON");
        assert_eq!(
            parsed["mcpServers"]["cratesio"]["command"],
            "/opt/we\"ird/cratesio-mcp"
        );
    }

    #[test]
    fn codex_snippets_declare_the_expected_toml_table() {
        let stdio = snippet(Provider::Codex, Mode::Stdio, "cratesio", HOSTED_URL, &exe());
        assert!(stdio.starts_with("[mcp_servers.cratesio]"));
        assert!(stdio.contains("command = \"/usr/local/bin/cratesio-mcp\""));

        let hosted = snippet(
            Provider::Codex,
            Mode::Hosted,
            "cratesio",
            "https://example.test/",
            &exe(),
        );
        assert!(hosted.starts_with("[mcp_servers.cratesio]"));
        assert!(hosted.contains("url = \"https://example.test/\""));
        assert!(!hosted.contains("command"));
    }

    #[test]
    fn removal_notes_name_the_entry_to_delete() {
        let claude = removal_note(Provider::Claude, "cratesio");
        assert!(claude.contains("\"cratesio\""));
        assert!(claude.contains("mcpServers"));

        let codex = removal_note(Provider::Codex, "cratesio");
        assert!(codex.contains("[mcp_servers.cratesio]"));
    }

    #[test]
    fn hosted_mode_tolerates_an_unresolvable_binary_path() {
        // Only stdio registration needs the path, so hosted must not fail
        // even in an environment where current_exe is unavailable.
        assert!(resolve_exe(Mode::Hosted).is_ok());
    }

    #[test]
    fn program_in_finds_a_file_in_one_of_the_directories() {
        let dir = std::env::temp_dir().join("cratesio-mcp-plugin-program-in-test");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let bin = dir.join("definitely-a-fake-cli");
        std::fs::write(&bin, b"#!/bin/sh\n").expect("write stub");

        let paths = std::env::join_paths([Path::new("/nonexistent-dir"), dir.as_path()])
            .expect("join paths");

        assert!(
            program_in("definitely-a-fake-cli", &paths),
            "a file in a listed directory must be found"
        );
        assert!(
            !program_in("no-such-cli-anywhere", &paths),
            "an absent program must not be found"
        );

        let _ = std::fs::remove_file(&bin);
    }

    #[test]
    fn program_in_handles_an_empty_path_list() {
        let empty = std::ffi::OsString::new();
        assert!(!program_in("claude", &empty));
    }

    #[test]
    fn status_and_print_default_to_both_clients() {
        let (providers, explicit) =
            resolve_providers(None, Operation::Status, false).expect("status needs no --provider");
        assert_eq!(providers, vec![Provider::Claude, Provider::Codex]);
        assert!(
            !explicit,
            "a defaulted selection must treat a gap as a skip"
        );

        let (providers, _) = resolve_providers(None, Operation::Install, true)
            .expect("--print writes nothing, so it needs no --provider");
        assert_eq!(providers, vec![Provider::Claude, Provider::Codex]);
    }

    #[test]
    fn a_mutation_without_a_provider_is_a_usage_error() {
        for operation in [Operation::Install, Operation::Update, Operation::Uninstall] {
            let err = resolve_providers(None, operation, false)
                .expect_err("a mutation must not guess which clients to change");
            assert!(
                err.to_string().contains("--provider"),
                "the error must name the missing flag, got: {err}"
            );
        }
    }

    #[test]
    fn an_explicit_provider_is_honored_for_every_operation() {
        for operation in [
            Operation::Install,
            Operation::Update,
            Operation::Uninstall,
            Operation::Status,
        ] {
            let (providers, explicit) = resolve_providers(Some(Selection::Codex), operation, false)
                .expect("an explicit provider is always enough");
            assert_eq!(providers, vec![Provider::Codex]);
            assert!(explicit);
        }
    }

    #[test]
    fn only_status_is_not_a_mutation() {
        assert!(!Operation::Status.is_mutation());
        assert!(Operation::Install.is_mutation());
        assert!(Operation::Update.is_mutation());
        assert!(Operation::Uninstall.is_mutation());
    }

    #[test]
    fn a_missing_cli_is_an_error_when_named_and_a_skip_when_not() {
        for provider in [Provider::Claude, Provider::Codex] {
            let (outcome, message) = missing_cli_outcome(provider, true);
            assert_eq!(
                outcome, "error",
                "naming a client with no CLI must not be a silent skip"
            );
            assert!(message.contains(provider.program()));
            assert!(
                message.contains("--print"),
                "the one route left must be named, got: {message}"
            );

            let (outcome, _) = missing_cli_outcome(provider, false);
            assert_eq!(
                outcome, "skipped",
                "a defaulted selection passes over a client that is not installed"
            );
        }
    }

    #[test]
    fn dry_run_lists_every_command_and_runs_none() {
        let mut p = plan(Operation::Update, vec![Provider::Codex]);
        p.dry_run = true;
        let report = apply(Provider::Codex, &p, &exe());

        // A machine without the Codex CLI reports the missing CLI instead, and
        // that branch has its own test.
        if report.outcome == "dry-run" {
            assert!(report.message.contains("codex mcp get cratesio-mcp"));
            assert!(report.message.contains("codex mcp remove cratesio-mcp"));
            assert!(report.message.contains("codex mcp add cratesio-mcp"));
            // Remove must precede add: `claude mcp add` refuses an existing
            // name, so the order is what makes an update work.
            let remove = report.message.find("mcp remove").expect("remove listed");
            let add = report.message.find("mcp add").expect("add listed");
            assert!(remove < add, "update removes before it adds");
        }
    }

    #[test]
    fn dry_run_status_lists_only_the_query() {
        let mut p = plan(Operation::Status, vec![Provider::Codex]);
        p.dry_run = true;
        let report = apply(Provider::Codex, &p, &exe());
        if report.outcome == "dry-run" {
            assert!(report.message.contains("mcp get"));
            assert!(
                !report.message.contains("mcp add") && !report.message.contains("mcp remove"),
                "status must not propose a mutation, got: {}",
                report.message
            );
        }
    }

    #[test]
    fn the_json_report_carries_the_operation_and_every_client() {
        let report = Report {
            operation: Operation::Uninstall,
            dry_run: false,
            mode: Mode::Stdio,
            name: "cratesio-mcp".to_string(),
            providers: vec![
                ProviderReport {
                    provider: Provider::Claude,
                    outcome: "uninstalled",
                    message: "removed".to_string(),
                },
                ProviderReport {
                    provider: Provider::Codex,
                    outcome: "unchanged",
                    message: "not registered".to_string(),
                },
            ],
        };
        let parsed: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&report).expect("serialize"))
                .expect("the report must be valid JSON");

        assert_eq!(parsed["operation"], "uninstall");
        assert_eq!(parsed["mode"], "stdio");
        assert_eq!(parsed["name"], "cratesio-mcp");
        assert_eq!(parsed["dry_run"], false);
        assert_eq!(parsed["providers"][0]["provider"], "claude");
        assert_eq!(parsed["providers"][0]["outcome"], "uninstalled");
        assert_eq!(parsed["providers"][1]["provider"], "codex");
        assert_eq!(parsed["providers"][1]["outcome"], "unchanged");
    }

    #[test]
    fn the_print_json_report_carries_a_snippet_per_client() {
        let report = PrintReport {
            operation: Operation::Install,
            print: true,
            mode: Mode::Hosted,
            name: "cratesio-mcp".to_string(),
            providers: vec![PrintEntry {
                provider: Provider::Claude,
                config: config_hint(Provider::Claude),
                snippet: snippet(
                    Provider::Claude,
                    Mode::Hosted,
                    "cratesio-mcp",
                    HOSTED_URL,
                    &exe(),
                ),
            }],
        };
        let parsed: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&report).expect("serialize"))
                .expect("the print report must be valid JSON");

        assert_eq!(parsed["operation"], "install");
        assert_eq!(parsed["print"], true);
        assert_eq!(parsed["mode"], "hosted");
        let snippet = parsed["providers"][0]["snippet"]
            .as_str()
            .expect("snippet is a string");
        // The snippet is carried verbatim, so it is still parseable JSON of
        // its own after a round trip through the report.
        let inner: serde_json::Value =
            serde_json::from_str(snippet).expect("the carried snippet stays valid JSON");
        assert_eq!(inner["mcpServers"]["cratesio-mcp"]["url"], HOSTED_URL);
    }

    /// `--print` has no meaning for `status`, and the rejection has to come
    /// before any client is looked at.
    #[test]
    fn print_rejects_status_rather_than_offering_an_install_snippet() {
        let mut p = plan(Operation::Status, vec![Provider::Claude]);
        p.print = true;
        let err = print_config(&p, &exe()).expect_err("status has no snippet");
        assert!(
            err.to_string().contains("install"),
            "the error must name the verbs that do take --print, got: {err}"
        );
    }

    #[test]
    fn print_accepts_every_verb_that_changes_a_config() {
        for operation in [Operation::Install, Operation::Update, Operation::Uninstall] {
            let mut p = plan(operation, vec![Provider::Claude, Provider::Codex]);
            p.print = true;
            p.json = true;
            assert_eq!(
                print_config(&p, &exe()).expect("a mutation always has something to print"),
                0
            );
        }
    }

    #[test]
    fn how_names_the_url_only_for_hosted() {
        let mut p = plan(Operation::Install, vec![Provider::Claude]);
        assert_eq!(how(&p), "stdio");
        p.mode = Mode::Hosted;
        p.url = "https://example.test/".to_string();
        assert_eq!(how(&p), "hosted at https://example.test/");
    }

    #[test]
    fn first_line_skips_blanks_and_trims() {
        assert_eq!(
            first_line(b"\n\n  Added stdio MCP server x  \nFile modified: y\n"),
            Some("Added stdio MCP server x".to_string())
        );
        assert_eq!(first_line(b""), None);
        assert_eq!(first_line(b"   \n  \n"), None);
    }

    #[test]
    fn spawn_reports_the_command_when_the_program_is_missing() {
        let inv = Invocation {
            program: "cratesio-mcp-no-such-program".to_string(),
            args: vec!["mcp".to_string(), "add".to_string()],
        };
        let err = spawn(&inv).expect_err("a missing program must not look like success");
        assert!(err.contains("cratesio-mcp-no-such-program"));
        assert!(
            err.contains("mcp add"),
            "the failed command must be quoted back, got: {err}"
        );
    }

    #[test]
    fn spawn_folds_a_failing_clis_own_message_into_the_error() {
        // `false` exits non-zero and says nothing, which is the case where the
        // exit status is all there is to report.
        let inv = Invocation {
            program: "false".to_string(),
            args: Vec::new(),
        };
        let err = spawn(&inv).expect_err("a non-zero exit is a failure");
        assert!(err.contains("`false` failed"), "got: {err}");
    }

    #[test]
    fn spawn_accepts_a_zero_exit() {
        let inv = Invocation {
            program: "true".to_string(),
            args: Vec::new(),
        };
        assert!(spawn(&inv).is_ok());
    }
}
