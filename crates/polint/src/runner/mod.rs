#[cfg(feature = "engine")]
use crate::analysis_kernel::{AnalysisKernel, KernelInput};
#[cfg(feature = "engine")]
use crate::analysis_plan::{AnalysisPlan, RulePlanInputs};
#[cfg(feature = "engine")]
use crate::cache::rule_timings::{read_rule_timings, write_rule_timings};
#[cfg(feature = "engine")]
use crate::config::{LoadedConfig, load_config};
#[cfg(feature = "engine")]
use crate::core::RuleKind;
use crate::core::{Rule, RuleRuntimeViews};
#[cfg(feature = "engine")]
use crate::diagnostics::{
    ColorChoice, JsonReportMeta, OutputFormat, RenderOpts, Severity, apply_report_filters,
    build_ai_friendly_report, limit_report_diagnostics, render_ai_friendly_stdout,
    render_rule_timings, render_with_sarif_help,
};
#[cfg(feature = "engine")]
use crate::ignores::apply_ignores;
#[cfg(feature = "engine")]
use crate::rule_manifest::{InspectRuleReport, RuleManifestWire};
use crate::snapshot_protocol::{HostExecutionMode, HostInfo};
use anyhow::{Context, Result, bail};
#[cfg(feature = "engine")]
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
#[cfg(feature = "engine")]
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
#[cfg(feature = "engine")]
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "engine")]
const AI_FRIENDLY_OUTPUT_DIR: &str = ".polint/output";
#[cfg(feature = "engine")]
const AI_FRIENDLY_LATEST_OUTPUT: &str = ".polint/output/latest.json";
/// Internal signal from `polint review` to an embedded rule host indicating
/// that outer diff-gating, single-manifest execution, and reporting flags
/// permit changed-only source loading when the active rule plan also permits it.
#[cfg(feature = "engine")]
pub(crate) const REVIEW_ALLOW_CHANGED_ONLY_ENV: &str = "POLINT_REVIEW_ALLOW_CHANGED_ONLY";

#[derive(Debug)]
struct Cli {
    jobs: Option<String>,
    command: Command,
}

#[derive(Debug)]
enum Command {
    HostInfo,
    HostEnv,
    /// The snapshot path and the engine reply pipe the host inherited.
    RunSnapshot(PathBuf, Option<i64>),
    Check(CheckArgs),
    InspectRule(InspectRuleArgs),
    Help(String),
}

#[derive(Debug, Clone)]
struct InspectRuleArgs {
    format: InspectFormatArg,
    rule: Option<String>,
}

#[derive(Debug, Clone)]
struct CheckArgs {
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    paths: Vec<PathBuf>,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    profile: Option<String>,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    format: FormatArg,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    color: ColorArg,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    no_cache: bool,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    fail_on: FailOn,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    only_rule: Option<String>,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    max_diagnostics: Option<usize>,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    timings: bool,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    ignore_comments: bool,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    kind: KindArg,
    #[cfg_attr(not(feature = "engine"), allow(dead_code))]
    changed_files: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy)]
enum KindArg {
    Check,
    Review,
}

#[cfg(feature = "engine")]
impl From<KindArg> for RuleKind {
    fn from(value: KindArg) -> Self {
        match value {
            KindArg::Check => RuleKind::Check,
            KindArg::Review => RuleKind::Review,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ColorArg {
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Copy)]
enum FormatArg {
    Human,
    Github,
    Json,
    Sarif,
    AiFriendly,
}

#[derive(Debug, Clone, Copy)]
enum InspectFormatArg {
    Human,
    Json,
}

#[derive(Debug, Clone, Copy)]
enum FailOn {
    Warn,
    Error,
    None,
}

const TOP_HELP: &str = "\
Run a repo-local native polint rule host.

Usage: polint-local-rules [OPTIONS] <COMMAND>

Commands:
  check    Run the registered local rules against the current directory
  inspect  Inspect registered local rules without running analysis

Options:
  -j, --jobs <JOBS>  Cap parallel work (core count, percentage, or 0 for all CPUs)
  -h, --help         Print help
";

const CHECK_HELP: &str = "\
Run the registered local rules against the current directory.

Usage: polint-local-rules check [OPTIONS] [PATH]...

Options:
      --profile <PROFILE>              Named profile from .polint.toml
      --format <FORMAT>                Output format [possible values: human, github, json, sarif, ai-friendly]
      --color <COLOR>                  ANSI colors for human output [possible values: auto, always, never]
      --no-cache                       Disable analysis/fact cache reads and writes
      --fail-on <FAIL_ON>              Diagnostic level that fails [possible values: warn, error, none]
      --only-rule <PATTERN>            Only include diagnostics matching rule pattern
      --max-diagnostics <N>            Emit at most this many diagnostics after stable sort
      --timings                        Report per-rule execution timings
  -j, --jobs <JOBS>                    Cap parallel work
  -h, --help                           Print help

AI agents: use `--format ai-friendly` to print a compact summary and save queryable JSON under `.polint/output/`.
";

const INSPECT_HELP: &str = "\
Inspect registered local rules without running analysis.

Usage: polint-local-rules inspect rule [OPTIONS]

Options:
      --format <FORMAT>  Output format [possible values: human, json]
      --rule <RULE_ID>   Only include rules whose id matches this pattern
  -j, --jobs <JOBS>      Cap parallel work
  -h, --help             Print help
";

fn parse_cli(raw_args: impl IntoIterator<Item = OsString>) -> Result<Cli> {
    let args: Vec<OsString> = raw_args.into_iter().skip(1).collect();
    let mut index = 0;
    let mut jobs: Option<String> = None;

    while index < args.len() {
        let Some(token) = args[index].to_str() else {
            break;
        };
        if token == "-h" || token == "--help" {
            return Ok(Cli {
                jobs,
                command: Command::Help(TOP_HELP.to_string()),
            });
        }
        if let Some(value) = take_flag_value(&args, &mut index, "-j", "--jobs")? {
            jobs = Some(value);
            continue;
        }
        if token.starts_with('-') {
            bail!("unexpected argument `{token}`");
        }
        break;
    }

    let Some(subcommand) = args.get(index).and_then(|arg| arg.to_str()) else {
        bail!("missing subcommand (`check` or `inspect`)");
    };
    index += 1;

    let command = match subcommand {
        "__polint-host-info" => Command::HostInfo,
        crate::snapshot_protocol::HOST_ENV_SUBCOMMAND => Command::HostEnv,
        "__polint-run-snapshot" => {
            let Some(path) = args.get(index) else {
                bail!("missing snapshot path for `__polint-run-snapshot`");
            };
            let reply = match args.get(index + 1) {
                Some(handle) => Some(
                    handle
                        .to_str()
                        .and_then(|handle| handle.parse::<i64>().ok())
                        .context("invalid reply pipe for `__polint-run-snapshot`")?,
                ),
                None => None,
            };
            Command::RunSnapshot(PathBuf::from(path), reply)
        }
        "check" => parse_check_args(&args[index..], &mut jobs)?,
        "inspect" => parse_inspect_args(&args[index..], &mut jobs)?,
        other => bail!("unrecognized subcommand `{other}`"),
    };

    Ok(Cli { jobs, command })
}

fn parse_check_args(args: &[OsString], jobs: &mut Option<String>) -> Result<Command> {
    let mut out = CheckArgs {
        paths: Vec::new(),
        profile: None,
        format: FormatArg::Human,
        color: ColorArg::Auto,
        no_cache: false,
        fail_on: FailOn::Error,
        only_rule: None,
        max_diagnostics: None,
        timings: false,
        ignore_comments: true,
        kind: KindArg::Check,
        changed_files: None,
    };

    let mut index = 0;
    let mut positional_only = false;
    while index < args.len() {
        if positional_only {
            out.paths.push(PathBuf::from(&args[index]));
            index += 1;
            continue;
        }
        let Some(token) = args[index].to_str() else {
            out.paths.push(PathBuf::from(&args[index]));
            index += 1;
            continue;
        };
        if token == "--" {
            positional_only = true;
            index += 1;
            continue;
        }
        if token == "-h" || token == "--help" {
            return Ok(Command::Help(CHECK_HELP.to_string()));
        }
        if token == "--no-cache" {
            out.no_cache = true;
            index += 1;
            continue;
        }
        if token == "--timings" {
            out.timings = true;
            index += 1;
            continue;
        }
        if let Some(value) = take_flag_value(args, &mut index, "-j", "--jobs")? {
            *jobs = Some(value);
            continue;
        }
        if let Some(value) = take_long_value(args, &mut index, "--profile")? {
            out.profile = Some(value);
            continue;
        }
        if let Some(value) = take_long_value(args, &mut index, "--format")? {
            out.format = match value.as_str() {
                "human" => FormatArg::Human,
                "github" => FormatArg::Github,
                "json" => FormatArg::Json,
                "sarif" => FormatArg::Sarif,
                "ai-friendly" => FormatArg::AiFriendly,
                _ => bail!("invalid `--format` value `{value}`"),
            };
            continue;
        }
        if let Some(value) = take_long_value(args, &mut index, "--color")? {
            out.color = match value.as_str() {
                "auto" => ColorArg::Auto,
                "always" => ColorArg::Always,
                "never" => ColorArg::Never,
                _ => bail!("invalid `--color` value `{value}`"),
            };
            continue;
        }
        if let Some(value) = take_long_value(args, &mut index, "--fail-on")? {
            out.fail_on = match value.as_str() {
                "warn" => FailOn::Warn,
                "error" => FailOn::Error,
                "none" => FailOn::None,
                _ => bail!("invalid `--fail-on` value `{value}`"),
            };
            continue;
        }
        if let Some(value) = take_long_value(args, &mut index, "--only-rule")? {
            out.only_rule = Some(value);
            continue;
        }
        if let Some(value) = take_long_value(args, &mut index, "--max-diagnostics")? {
            out.max_diagnostics = Some(
                value
                    .parse::<usize>()
                    .with_context(|| format!("invalid `--max-diagnostics` value `{value}`"))?,
            );
            continue;
        }
        if let Some(value) = take_long_value(args, &mut index, "--ignore-comments")? {
            out.ignore_comments = match value.as_str() {
                "true" => true,
                "false" => false,
                _ => bail!("invalid `--ignore-comments` value `{value}`"),
            };
            continue;
        }
        if let Some(value) = take_long_value(args, &mut index, "--kind")? {
            out.kind = match value.as_str() {
                "check" => KindArg::Check,
                "review" => KindArg::Review,
                _ => bail!("invalid `--kind` value `{value}`"),
            };
            continue;
        }
        if let Some(value) = take_long_os_value(args, &mut index, "--changed-files")? {
            out.changed_files = Some(PathBuf::from(value));
            continue;
        }
        if token.starts_with('-') {
            bail!("unexpected argument `{token}` for `check`");
        }
        out.paths.push(PathBuf::from(&args[index]));
        index += 1;
    }

    Ok(Command::Check(out))
}

fn parse_inspect_args(args: &[OsString], jobs: &mut Option<String>) -> Result<Command> {
    let mut index = 0;
    let mut subcommand = false;
    while index < args.len() {
        let Some(token) = args[index].to_str() else {
            break;
        };
        if token == "-h" || token == "--help" {
            return Ok(Command::Help(INSPECT_HELP.to_string()));
        }
        if let Some(value) = take_flag_value(args, &mut index, "-j", "--jobs")? {
            *jobs = Some(value);
            continue;
        }
        if token == "rule" {
            index += 1;
            subcommand = true;
            break;
        }
        bail!("unrecognized `inspect` subcommand `{token}`");
    }
    if !subcommand {
        bail!("missing `inspect` subcommand (`rule`)");
    }

    let mut out = InspectRuleArgs {
        format: InspectFormatArg::Human,
        rule: None,
    };
    while index < args.len() {
        let Some(token) = args[index].to_str() else {
            bail!("non-UTF-8 argument for `inspect rule`");
        };
        if token == "-h" || token == "--help" {
            return Ok(Command::Help(INSPECT_HELP.to_string()));
        }
        if let Some(value) = take_flag_value(args, &mut index, "-j", "--jobs")? {
            *jobs = Some(value);
            continue;
        }
        if let Some(value) = take_long_value(args, &mut index, "--format")? {
            out.format = match value.as_str() {
                "human" => InspectFormatArg::Human,
                "json" => InspectFormatArg::Json,
                _ => bail!("invalid `--format` value `{value}`"),
            };
            continue;
        }
        if let Some(value) = take_long_value(args, &mut index, "--rule")? {
            out.rule = Some(value);
            continue;
        }
        bail!("unexpected argument `{token}` for `inspect rule`");
    }

    Ok(Command::InspectRule(out))
}

fn take_flag_value(
    args: &[OsString],
    index: &mut usize,
    short: &str,
    long: &str,
) -> Result<Option<String>> {
    let Some(token) = args[*index].to_str() else {
        return Ok(None);
    };
    if token == short || token == long {
        let Some(next) = args.get(*index + 1).and_then(|arg| arg.to_str()) else {
            bail!("missing value for `{token}`");
        };
        *index += 2;
        return Ok(Some(next.to_string()));
    }
    if let Some(rest) = token.strip_prefix(&format!("{long}=")) {
        *index += 1;
        return Ok(Some(rest.to_string()));
    }
    if let Some(rest) = token.strip_prefix(short)
        && !rest.is_empty()
        && !token.starts_with("--")
    {
        *index += 1;
        // `-j4` and `-j=4` both name 4.
        let rest = rest.strip_prefix('=').unwrap_or(rest);
        return Ok(Some(rest.to_string()));
    }
    Ok(None)
}

fn take_long_value(args: &[OsString], index: &mut usize, flag: &str) -> Result<Option<String>> {
    let Some(token) = args[*index].to_str() else {
        return Ok(None);
    };
    if token == flag {
        let Some(next) = args.get(*index + 1).and_then(|arg| arg.to_str()) else {
            bail!("missing value for `{flag}`");
        };
        *index += 2;
        return Ok(Some(next.to_string()));
    }
    if let Some(rest) = token.strip_prefix(&format!("{flag}=")) {
        *index += 1;
        return Ok(Some(rest.to_string()));
    }
    Ok(None)
}

fn take_long_os_value(
    args: &[OsString],
    index: &mut usize,
    flag: &str,
) -> Result<Option<OsString>> {
    let Some(token) = args[*index].to_str() else {
        return Ok(None);
    };
    if token == flag {
        let Some(next) = args.get(*index + 1) else {
            bail!("missing value for `{flag}`");
        };
        *index += 2;
        return Ok(Some(next.clone()));
    }
    if let Some(rest) = token.strip_prefix(&format!("{flag}=")) {
        *index += 1;
        return Ok(Some(OsString::from(rest)));
    }
    Ok(None)
}

pub fn run_cli(rules: Vec<Rule>) -> ExitCode {
    #[cfg(feature = "engine")]
    {
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_writer(std::io::stderr)
            .try_init()
            .ok();
    }
    match crate::jobs::on_worker_stack(move || run(rules)).and_then(|code| code) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("polint-local-rules: {error:?}");
            ExitCode::from(2)
        }
    }
}

fn run(rules: Vec<Rule>) -> Result<u8> {
    let cli = parse_cli(std::env::args_os())?;
    match cli.command {
        Command::Help(text) => {
            print!("{text}");
            Ok(0)
        }
        Command::HostEnv => {
            use std::io::Write as _;
            #[cfg(feature = "engine")]
            let encoded = crate::snapshot_protocol::encode_host_environment(std::env::vars_os());
            #[cfg(not(feature = "engine"))]
            let encoded = crate::snapshot_protocol::encode_host_environment(
                host_environment_entries().into_iter(),
            );
            std::io::stdout().write_all(&encoded)?;
            Ok(0)
        }
        Command::HostInfo => {
            let mode = if cfg!(feature = "engine") {
                HostExecutionMode::Embedded
            } else {
                HostExecutionMode::ThinSdk
            };
            let info = HostInfo::collect(&rules, mode);
            println!("{}", serde_json::to_string(&info)?);
            Ok(0)
        }
        Command::RunSnapshot(path, reply) => run_snapshot(&path, reply, &rules),
        Command::Check(args) => {
            crate::jobs::install_from_cli_flag(cli.jobs.as_deref())?;
            run_check_command(&args, &rules)
        }
        Command::InspectRule(args) => {
            crate::jobs::install_from_cli_flag(cli.jobs.as_deref())?;
            run_inspect_rule_command(&args, &rules)
        }
    }
}

#[cfg(feature = "engine")]
fn run_snapshot(_path: &Path, _reply: Option<i64>, _rules: &[Rule]) -> Result<u8> {
    bail!("`__polint-run-snapshot` is only used by thin-SDK rule hosts")
}

#[cfg(not(feature = "engine"))]
fn run_snapshot(path: &std::path::Path, reply: Option<i64>, rules: &[Rule]) -> Result<u8> {
    use crate::snapshot_protocol::{
        RuleRunWireResponse, SnapshotRpcClient, decode_snapshot_bytes, timings_from_nanos,
        timings_to_nanos,
    };
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;

    let own_jobs = own_jobs_spec()?;
    let rpc = Arc::new(SnapshotRpcClient::new(reply)?);
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed to read snapshot {}", path.display()))?;
    release_inherited_snapshot_descriptor(path);
    let (mut header, data) = decode_snapshot_bytes(&bytes, |header| {
        crate::jobs::install(
            own_jobs.unwrap_or(crate::jobs::JobsSpec::Count(header.jobs_threads.max(1))),
        );
    })
    .with_context(|| format!("failed to decode snapshot {}", path.display()))?;
    // Release the raw snapshot buffer before running rules so peak RSS stays
    // bounded to the hydrated fact database.
    drop(bytes);

    let wanted_kind = header.kind;
    let parallel = header.parallel;
    let timings = header.timings_nanos.as_ref().map(timings_from_nanos);

    let mut options = std::collections::BTreeMap::new();
    for (id, wire) in std::mem::take(&mut header.options) {
        options.insert(id, wire.into_options()?);
    }

    // Keep rules whose metadata panics so `run_rules_observed` reports the
    // exact same `internal/unknown` diagnostic as an embedded host.
    let filtered_rules: Vec<Rule> = rules
        .iter()
        .filter(
            |rule| match catch_unwind(AssertUnwindSafe(|| rule.meta())) {
                Ok(meta) => meta.kind == wanted_kind,
                Err(_) => true,
            },
        )
        .cloned()
        .collect();

    let db = crate::core::AnalysisDb::from_snapshot_parts(&header, data, Some(Arc::clone(&rpc)));
    let runtime = RuleRuntimeViews::new(
        &header.capability_support,
        &header.completeness,
        &header.runtime_blocked_rules,
    );
    let rule_run = crate::core::run_rules_observed(
        &db,
        &filtered_rules,
        &options,
        Some(&header.exact_enabled),
        parallel,
        &runtime,
        timings.as_ref(),
    );

    rpc.send_done(RuleRunWireResponse {
        diagnostics: rule_run.diagnostics,
        observed_events: rule_run.observed_events,
        timings_nanos: timings_to_nanos(&rule_run.timings),
    })?;

    std::mem::forget(db);
    Ok(0)
}

/// The worker count a thin host's own environment asks for, read as an
/// embedded host reads `POLINT_JOBS`, so a value a cargo `[env]` table forces
/// applies to both and an invalid one fails both; `None` when it is unset, and
/// the host uses the engine's count.
#[cfg(not(feature = "engine"))]
fn own_jobs_spec() -> Result<Option<crate::jobs::JobsSpec>> {
    match std::env::var_os(crate::jobs::JOBS_ENV) {
        Some(_) => crate::jobs::spec_from_env().map(Some),
        None => Ok(None),
    }
}

/// Captures the thin host's environment for `__polint-host-env`.
///
/// Thin hosts do not link Rayon: `polint`'s thin host executes rules on 64 MiB
/// worker stacks, whereas any rule pack invoking its own `rayon::par_iter`
/// creates Rayon's default pool (whose threads use Rayon's default 2 MiB stack,
/// bounded in thread count by `RAYON_NUM_THREADS`). When `POLINT_JOBS` is
/// present (for example forced through a cargo `[env]` table), keep
/// `RAYON_NUM_THREADS` aligned with the resolved job count so consumer
/// parallelism matches an embedded host.
#[cfg(not(feature = "engine"))]
fn host_environment_entries() -> Vec<(OsString, OsString)> {
    reconcile_host_environment(std::env::vars_os(), crate::jobs::available_cpus())
}

#[cfg(any(not(feature = "engine"), test))]
fn reconcile_host_environment(
    entries: impl Iterator<Item = (OsString, OsString)>,
    available_cpus: usize,
) -> Vec<(OsString, OsString)> {
    reconcile_host_environment_with_case_sensitivity(entries, available_cpus, cfg!(windows))
}

#[cfg(any(not(feature = "engine"), test))]
fn reconcile_host_environment_with_case_sensitivity(
    entries: impl Iterator<Item = (OsString, OsString)>,
    available_cpus: usize,
    case_insensitive: bool,
) -> Vec<(OsString, OsString)> {
    let mut out: Vec<(OsString, OsString)> = entries.collect();
    let jobs_raw = out
        .iter()
        .find(|(key, _)| env_key_matches(key, crate::jobs::JOBS_ENV, case_insensitive))
        .and_then(|(_, value)| value.to_str());
    let spec = match jobs_raw {
        Some(raw) if raw.trim().is_empty() => Some(crate::jobs::JobsSpec::Auto),
        Some(raw) => crate::jobs::parse_jobs_spec(raw).ok(),
        None => None,
    };
    if let Some(spec) = spec {
        let resolved =
            OsString::from(crate::jobs::resolve_job_count(spec, available_cpus).to_string());
        if let Some((_, value)) = out
            .iter_mut()
            .find(|(key, _)| env_key_matches(key, "RAYON_NUM_THREADS", case_insensitive))
        {
            *value = resolved;
        } else {
            out.push((OsString::from("RAYON_NUM_THREADS"), resolved));
        }
    }
    out
}

#[cfg(any(not(feature = "engine"), test))]
fn env_key_matches(key: &std::ffi::OsStr, expected: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        key.eq_ignore_ascii_case(expected)
    } else {
        key == expected
    }
}

/// Close the descriptor a snapshot handed over as `/proc/self/fd/<n>` once it
/// is read, so processes a rule starts do not keep the snapshot alive.
#[cfg(all(target_os = "linux", not(feature = "engine")))]
#[allow(unsafe_code)]
fn release_inherited_snapshot_descriptor(path: &std::path::Path) {
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};
    let Some(fd) = path
        .strip_prefix("/proc/self/fd")
        .ok()
        .and_then(|rest| rest.to_str())
        .and_then(|rest| rest.parse::<RawFd>().ok())
        .filter(|&fd| fd > 2)
    else {
        return;
    };
    // SAFETY: the engine passes an inherited descriptor above the standard
    // streams that nothing in this host has opened or wrapped; the snapshot
    // was read through a new open of its `/proc` path.
    drop(unsafe { OwnedFd::from_raw_fd(fd) });
}

#[cfg(all(not(target_os = "linux"), not(feature = "engine")))]
fn release_inherited_snapshot_descriptor(_path: &std::path::Path) {}

#[cfg(feature = "engine")]
fn run_check_command(args: &CheckArgs, rules: &[Rule]) -> Result<u8> {
    crate::golden_cost::run_with_optional_cost(|| check(std::env::current_dir()?, args, rules))
}

#[cfg(not(feature = "engine"))]
fn run_check_command(_args: &CheckArgs, _rules: &[Rule]) -> Result<u8> {
    // `--kind` is passed only by the engine. An engine that starts this host as
    // an embedded one cannot run it; delegating back would only recurse.
    if std::env::args_os()
        .take_while(|arg| arg != "--")
        .any(|arg| arg == "--kind")
    {
        bail!(
            "polint started this thin-SDK rule host as an embedded one, which it cannot run. \
             Either the installed polint predates thin-SDK rule hosts (install polint {sdk}), \
             or the built rule host could not be started directly (for example, it needs a \
             cargo runner or a dynamic loader path that only `cargo run` provides): build the \
             rule pack so its binary runs on its own, or depend on `polint` with a language \
             feature to embed the engine",
            sdk = env!("CARGO_PKG_VERSION"),
        );
    }
    delegate_to_engine("check")
}

/// Hands this command line to the installed engine, which runs this host over
/// the snapshot protocol: a thin host has no engine of its own to check with,
/// or to resolve rule settings and capability support for `inspect rule`.
#[cfg(not(feature = "engine"))]
fn delegate_to_engine(command: &str) -> Result<u8> {
    if std::env::var_os("POLINT_DELEGATED_FROM_HOST").is_some() {
        bail!("thin-SDK rule host must be executed via `polint {command}`");
    }
    let forward_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let polint_bin = std::env::var_os(crate::snapshot_protocol::ENGINE_BIN_ENV)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsString::from("polint"));
    ensure_engine_runs_this_sdk(&polint_bin)?;
    let self_exe =
        std::env::current_exe().context("failed to resolve thin-SDK rule host executable path")?;
    let status = std::process::Command::new(&polint_bin)
        .args(&forward_args)
        .env("POLINT_DELEGATED_FROM_HOST", "1")
        .env("POLINT_DELEGATED_HOST_BIN", &self_exe)
        .status()
        .with_context(|| {
            format!(
                "this rule host uses the thin `polint` SDK (without the embedded engine); \
                 run `polint {command}` instead (could not spawn `{}`)",
                PathBuf::from(&polint_bin).display()
            )
        })?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(2))
}

/// Refuse to delegate to an engine that would not run this host: an older
/// `polint` ignores the delegation and checks the current directory instead,
/// which reports a pass for rules that never ran.
#[cfg(not(feature = "engine"))]
fn ensure_engine_runs_this_sdk(polint_bin: &std::ffi::OsStr) -> Result<()> {
    use crate::snapshot_protocol::{ENGINE_INFO_SUBCOMMAND, EngineInfo, SNAPSHOT_PROTOCOL_VERSION};
    let engine = PathBuf::from(polint_bin);
    let output = std::process::Command::new(polint_bin)
        .arg(ENGINE_INFO_SUBCOMMAND)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .with_context(|| {
            format!(
                "this rule host uses the thin `polint` SDK (without the embedded engine); \
                 run `polint check` instead (could not spawn `{}`)",
                engine.display()
            )
        })?;
    let info = output
        .status
        .success()
        .then(|| serde_json::from_slice::<EngineInfo>(&output.stdout).ok())
        .flatten();
    match info {
        Some(info) if info.runs_this_sdk() => Ok(()),
        found => bail!(
            "this rule host was built with the polint {sdk} SDK (thin-SDK snapshot protocol \
             {protocol}), and `{engine}` {found} cannot run it; install polint {sdk} or set \
             POLINT_ENGINE_BIN to a matching engine",
            sdk = env!("CARGO_PKG_VERSION"),
            protocol = SNAPSHOT_PROTOCOL_VERSION,
            engine = engine.display(),
            found = match found {
                Some(info) => format!(
                    "(polint {}, protocol {})",
                    info.version, info.protocol_version
                ),
                None => "(a polint without thin-SDK support)".to_string(),
            },
        ),
    }
}

#[cfg(feature = "engine")]
fn run_inspect_rule_command(args: &InspectRuleArgs, rules: &[Rule]) -> Result<u8> {
    inspect_rule(std::env::current_dir()?, args, rules)
}

#[cfg(not(feature = "engine"))]
fn run_inspect_rule_command(_args: &InspectRuleArgs, _rules: &[Rule]) -> Result<u8> {
    delegate_to_engine("inspect rule")
}

#[cfg(feature = "engine")]
fn inspect_rule(root: PathBuf, args: &InspectRuleArgs, rules: &[Rule]) -> Result<u8> {
    let loaded = load_config_for_check(&root, &[])?;
    let mut plan_inputs = RulePlanInputs::collect(rules, None);
    plan_inputs.retain_rule_pattern(args.rule.as_deref());
    let selected_rule_ids = plan_inputs.exact_rule_ids();
    if args.rule.is_some() && selected_rule_ids.is_empty() {
        anyhow::bail!(
            "no registered rule matched `{}`",
            args.rule.as_deref().unwrap_or_default()
        );
    }

    let options = plan_inputs.rule_options_from_config(&loaded);
    let plan = AnalysisPlan::from_inputs(&plan_inputs, &options);
    let mut manifests = Vec::new();
    for rule in rules {
        let meta = rule.meta();
        if !selected_rule_ids.contains(&meta.id) {
            continue;
        }
        let manifest = rule.manifest(options.get(&meta.id));
        manifests.push(RuleManifestWire::from_manifest(
            manifest,
            None,
            plan.support_view(),
        ));
    }
    let report = InspectRuleReport::new("polint-local-rules", env!("CARGO_PKG_VERSION"), manifests);
    match args.format {
        InspectFormatArg::Human => print!("{}", render_inspect_rule_human(&report)),
        InspectFormatArg::Json => println!("{}", serde_json::to_string_pretty(&report)?),
    }
    Ok(0)
}

#[cfg(feature = "engine")]
fn render_inspect_rule_human(report: &InspectRuleReport) -> String {
    if report.rules.is_empty() {
        return "No registered local rules.\n".to_string();
    }
    let mut out = String::new();
    for rule in &report.rules {
        let capabilities = if rule.capabilities.is_empty() {
            "none".to_string()
        } else {
            rule.capabilities
                .iter()
                .map(|capability| capability.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!(
            "{} [{}]: {} (capabilities: {})\n",
            rule.rule_id, rule.severity, rule.description, capabilities
        ));
    }
    out
}

#[cfg(feature = "engine")]
fn check(root: PathBuf, args: &CheckArgs, rules: &[Rule]) -> Result<u8> {
    let (mut diagnostics, db, loaded, run_summary) = analyze_and_run(&root, args, rules)?;
    let rule_execution = run_summary.rules.clone();
    if args.ignore_comments {
        diagnostics = apply_ignores(&db, diagnostics, &loaded.config.ignores).diagnostics;
    }
    diagnostics = apply_report_filters(diagnostics, args.only_rule.as_deref());
    let rendered_diagnostics = limit_report_diagnostics(diagnostics.clone(), args.max_diagnostics);
    let source_map = match args.format {
        FormatArg::Human => db.sources_by_relative_path(),
        _ => BTreeMap::new(),
    };

    let format = match args.format {
        FormatArg::Human => OutputFormat::Human,
        FormatArg::Github => OutputFormat::Github,
        FormatArg::Json => OutputFormat::Json,
        FormatArg::Sarif => OutputFormat::Sarif,
        FormatArg::AiFriendly => OutputFormat::AiFriendly,
    };
    let sources = match args.format {
        FormatArg::Human => Some(&source_map),
        _ => None,
    };
    let sarif_map = if loaded.config.sarif.rule_help_uri.is_empty() {
        None
    } else {
        Some(&loaded.config.sarif.rule_help_uri)
    };
    let opts = RenderOpts {
        json: JsonReportMeta {
            tool_name: "polint-local-rules",
            tool_version: env!("CARGO_PKG_VERSION"),
        },
        color: match args.color {
            ColorArg::Auto => ColorChoice::Auto,
            ColorArg::Always => ColorChoice::Always,
            ColorArg::Never => ColorChoice::Never,
        },
        sources,
        rule_execution: &rule_execution,
        run_summary: &run_summary,
        include_timings: args.timings,
    };
    if matches!(args.format, FormatArg::AiFriendly) {
        let report = write_ai_friendly_report(
            &root,
            &diagnostics,
            &rendered_diagnostics,
            &rule_execution,
            &run_summary,
        )?;
        print!(
            "{}",
            render_ai_friendly_stdout(&report, AI_FRIENDLY_LATEST_OUTPUT)
        );
    } else {
        print!(
            "{}",
            render_with_sarif_help(format, &rendered_diagnostics, opts, sarif_map)
        );
    }
    if args.timings && matches!(args.format, FormatArg::Human | FormatArg::AiFriendly) {
        print!("{}", render_rule_timings(&run_summary.rules));
    }

    // The fact database is by far the largest structure in the process, and the
    // report it fed has already been written. Walking millions of facts to free
    // them one at a time is pure latency ahead of an exit that reclaims the whole
    // address space anyway, so hand it to the operating system.
    //
    // This is sound only here, at the end of the command: nothing reads the
    // database afterwards, and everything with a side effect on drop — the cache
    // handles and report writers — is owned elsewhere and still drops normally.
    // A library helper, which the rule host also links, must keep freeing.
    std::mem::forget(db);

    Ok(exit_code_for(&diagnostics, args.fail_on))
}

#[cfg(feature = "engine")]
fn write_ai_friendly_report(
    root: &Path,
    diagnostics: &[crate::diagnostics::Diagnostic],
    persisted_diagnostics: &[crate::diagnostics::Diagnostic],
    rule_execution: &[crate::diagnostics::RuleExecutionRow],
    run_summary: &crate::diagnostics::RunSummary,
) -> Result<crate::diagnostics::AiFriendlyReport> {
    crate::repo_fs::ensure_repo_dir(root, AI_FRIENDLY_OUTPUT_DIR).with_context(|| {
        format!(
            "failed to create {}",
            root.join(AI_FRIENDLY_OUTPUT_DIR).display()
        )
    })?;
    ensure_polint_nested_gitignore(root)?;
    let generated_at = generated_at_label();
    let report = build_ai_friendly_report(
        diagnostics,
        persisted_diagnostics,
        JsonReportMeta {
            tool_name: "polint-local-rules",
            tool_version: env!("CARGO_PKG_VERSION"),
        },
        generated_at.clone(),
        rule_execution,
        run_summary,
    );
    let json = serde_json::to_string_pretty(&report)?;
    let hash = crate::cache::stable_hash(&[&json]);
    let run_name = format!("check-{generated_at}-{}.json", &hash[..12]);
    let run_path = format!("{AI_FRIENDLY_OUTPUT_DIR}/{run_name}");
    crate::repo_fs::write_repo_file_atomic(root, &run_path, &json)
        .with_context(|| format!("failed to write {}", root.join(&run_path).display()))?;
    crate::repo_fs::write_repo_file_atomic(root, AI_FRIENDLY_LATEST_OUTPUT, json).with_context(
        || {
            format!(
                "failed to write {}",
                root.join(AI_FRIENDLY_LATEST_OUTPUT).display()
            )
        },
    )?;
    Ok(report)
}

#[cfg(feature = "engine")]
fn ensure_polint_nested_gitignore(root: &Path) -> Result<()> {
    let path = root.join(".polint/.gitignore");
    const ENTRIES: &[&str] = &["cache/", "output/"];
    if let Ok(existing) =
        crate::repo_fs::read_repo_file_to_string_with_limit(root, ".polint/.gitignore", 1_048_576)
    {
        if ENTRIES.iter().all(|entry| {
            existing
                .lines()
                .any(|line| gitignore_line_covers(line, entry))
        }) {
            return Ok(());
        }
        let mut out = existing;
        if !out.ends_with('\n') {
            out.push('\n');
        }
        for entry in ENTRIES {
            if !out.lines().any(|line| gitignore_line_covers(line, entry)) {
                out.push_str(entry);
                out.push('\n');
            }
        }
        crate::repo_fs::write_repo_file_atomic(root, ".polint/.gitignore", out)
            .with_context(|| format!("failed to update {}", path.display()))?;
    } else {
        let content = "# polint: local cache and agent output (not shared between checkouts)\ncache/\noutput/\n";
        crate::repo_fs::write_repo_file_atomic(root, ".polint/.gitignore", content)
            .with_context(|| format!("failed to write {}", path.display()))?;
    }
    Ok(())
}

#[cfg(feature = "engine")]
fn gitignore_line_covers(line: &str, entry: &str) -> bool {
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') {
        return false;
    }
    t.trim_end_matches('/') == entry.trim_end_matches('/')
}

#[cfg(feature = "engine")]
fn generated_at_label() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    secs.to_string()
}

#[cfg(feature = "engine")]
fn analyze_and_run(
    root: &Path,
    args: &CheckArgs,
    rules: &[Rule],
) -> Result<(
    Vec<crate::diagnostics::Diagnostic>,
    crate::core::AnalysisDb,
    LoadedConfig,
    crate::diagnostics::RunSummary,
)> {
    let loaded = load_config_for_check(root, &args.paths)?;
    let cache = crate::cache::Cache::default_for_repo(root, !args.no_cache);
    let config_digest = crate::cache::keys::config_hash(&loaded);
    let enabled = selected_rule_patterns(&loaded, args.profile.as_deref())?;
    // Run only the requested rule kind. `polint check` runs `Check` rules;
    // `polint review` runs `Review` rules. Filtering here (rather than in the
    // frozen `run_rules_with_capability_support` signature) keeps capability
    // planning honest: only the selected kind's facts are planned and built.
    let wanted_kind: RuleKind = args.kind.into();
    let rules: Vec<Rule> = rules
        .iter()
        .filter(|rule| rule.meta().kind == wanted_kind)
        .cloned()
        .collect();
    let rules: &[Rule] = &rules;
    let mut plan_inputs = RulePlanInputs::collect(rules, enabled.as_ref());
    plan_inputs.retain_rule_pattern(args.only_rule.as_deref());
    let exact_enabled = plan_inputs.exact_rule_ids();
    let options = plan_inputs.rule_options_from_config(&loaded);
    let rule_digest = plan_inputs.rule_digest(&options);
    let plan = AnalysisPlan::from_inputs(&plan_inputs, &options);

    let plan_input_diagnostics = plan_inputs.diagnostics();
    let plan_diagnostics = plan.diagnostics();
    let mut diagnostics = plan_input_diagnostics.clone();
    diagnostics.extend(plan_diagnostics.iter().cloned());

    // Read and validate the `polint review` changeset ahead of the source
    // loader so eligible `ChangedFiles`-only review runs can skip repository
    // discovery while keeping the changeset out of all cache digests.
    let changeset = match &args.changed_files {
        Some(path) => Some(read_changeset(path)?),
        None => None,
    };
    let allow_changed_only_load = wanted_kind == RuleKind::Review
        && std::env::var_os(REVIEW_ALLOW_CHANGED_ONLY_ENV).is_some_and(|value| value == "1")
        && plan_input_diagnostics.is_empty()
        && plan_diagnostics.is_empty()
        && loaded.config.path_contexts.pairs.is_empty()
        && plan.is_exclusively_changed_files();
    let changed_only_changeset = allow_changed_only_load
        .then_some(changeset.as_ref())
        .flatten();

    let kernel_input = KernelInput {
        loaded: &loaded,
        cache: &cache,
        config_digest: &config_digest,
        rule_digest: &rule_digest,
        plan: &plan,
        parallel: true,
    };
    let mut output = if wanted_kind == RuleKind::Review {
        AnalysisKernel::run_for_review(kernel_input, changed_only_changeset)?
    } else {
        AnalysisKernel::run_for_rule_check(kernel_input)?
    };
    diagnostics.extend(std::mem::take(&mut output.diagnostics));
    // Inject the `polint review` changeset (if any) AFTER the kernel runs and
    // BEFORE rules execute, so the `ChangedFiles` fact view sees the diff. The
    // changeset is set post-kernel, so it never participates in cache identity.
    if let Some(changeset) = changeset {
        output.db.set_changeset(changeset);
    }
    let runtime = RuleRuntimeViews::new(
        &output.capability_support,
        &output.completeness,
        &output.runtime_blocked_rules,
    );
    // The previous pass of this rule plan says which rules to start first.
    let timings = read_rule_timings(&cache, &config_digest, &rule_digest);
    let rule_run = crate::core::run_rules_observed(
        &output.db,
        rules,
        &options,
        Some(&exact_enabled),
        true,
        &runtime,
        timings.as_ref(),
    );
    tracing::debug!(
        target: "polint::rules",
        start_order = ?rule_run.start_order,
        "rule pass start order"
    );
    write_rule_timings(&cache, &config_digest, &rule_digest, &rule_run.timings);
    diagnostics.extend(rule_run.diagnostics);
    let file_paths = output
        .db
        .files()
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect::<Vec<_>>();
    let run_summary = crate::diagnostics::RunSummary {
        rules: plan.rule_execution_rows(
            &options,
            &file_paths,
            &diagnostics,
            &rule_run.observed_events,
            &rule_run.timings,
        ),
        providers: crate::analysis_kernel::provider_outcome_rows(
            &output.run_report.provider_outcomes,
            &output.run_report.provider_telemetry,
        ),
        budgets: crate::diagnostics::RunSummary::budget_rows(&diagnostics),
    };
    Ok((diagnostics, output.db, loaded, run_summary))
}

/// Read a `polint review` changeset JSON file injected via `--changed-files`.
///
/// The file is polint-internal (written by the outer `review` command), so a
/// missing or malformed file is a loud error rather than a silent empty diff.
#[cfg(feature = "engine")]
pub(crate) fn read_changeset(path: &Path) -> Result<crate::core::ReviewChangeset> {
    let raw = std::fs::read_to_string(path).with_context(|| {
        format!(
            "failed to read injected changeset file {} (polint review internal)",
            path.display()
        )
    })?;
    serde_json::from_str(&raw).with_context(|| {
        format!(
            "failed to parse injected changeset file {} (polint review internal)",
            path.display()
        )
    })
}

#[cfg(feature = "engine")]
pub(crate) fn selected_rule_patterns(
    config: &LoadedConfig,
    profile: Option<&str>,
) -> Result<Option<BTreeSet<String>>> {
    Ok(config
        .profile_rules(profile)?
        .map(|rules| rules.into_iter().collect()))
}

#[cfg(feature = "engine")]
pub(crate) fn load_config_for_check(root: &Path, paths: &[PathBuf]) -> Result<LoadedConfig> {
    let mut config = load_config(root)?;
    if !paths.is_empty() {
        config.config.workspace.include = paths
            .iter()
            .map(|path| check_path_pattern(root, path))
            .collect();
    }
    Ok(config)
}

#[cfg(feature = "engine")]
fn check_path_pattern(root: &Path, path: &Path) -> String {
    let display_path = if path.is_absolute() {
        path.strip_prefix(root).unwrap_or(path)
    } else {
        path
    };
    let normalized = display_path
        .to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string();
    if normalized.contains(['*', '?', '[', ']', '{', '}']) {
        return normalized;
    }
    if root.join(&normalized).is_dir() || normalized.ends_with('/') {
        format!("{}/**", normalized.trim_end_matches('/'))
    } else {
        normalized
    }
}

#[cfg(feature = "engine")]
fn exit_code_for(diagnostics: &[crate::diagnostics::Diagnostic], fail_on: FailOn) -> u8 {
    let threshold = match fail_on {
        FailOn::Warn => Some(Severity::Warn),
        FailOn::Error => Some(Severity::Error),
        FailOn::None => None,
    };
    if let Some(threshold) = threshold
        && diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity.is_at_least(threshold))
    {
        return 1;
    }
    0
}

#[cfg(test)]
mod parse_cli_tests {
    use super::{Cli, Command, parse_cli};
    use std::ffi::OsString;

    fn parse(args: &[&str]) -> anyhow::Result<Cli> {
        parse_cli(
            std::iter::once("polint-local-rules")
                .chain(args.iter().copied())
                .map(OsString::from),
        )
    }

    fn check(args: &[&str]) -> String {
        let cli = parse(args).unwrap_or_else(|error| panic!("{args:?}: {error:#}"));
        match cli.command {
            Command::Check(check) => format!("jobs={:?} {check:?}", cli.jobs),
            other => panic!("{args:?} parsed as {other:?}"),
        }
    }

    fn error(args: &[&str]) -> String {
        match parse(args) {
            Ok(cli) => panic!("{args:?} should be refused, parsed as {:?}", cli.command),
            Err(error) => format!("{error:#}"),
        }
    }

    #[test]
    fn values_parse_the_same_separated_and_joined() {
        for (separated, joined) in [
            (
                &["check", "--format", "json"][..],
                &["check", "--format=json"][..],
            ),
            (
                &["check", "--fail-on", "warn"],
                &["check", "--fail-on=warn"],
            ),
            (&["check", "--profile", "ci"], &["check", "--profile=ci"]),
            (&["check", "--color", "never"], &["check", "--color=never"]),
            (
                &["check", "--only-rule", "local/*"],
                &["check", "--only-rule=local/*"],
            ),
            (
                &["check", "--max-diagnostics", "3"],
                &["check", "--max-diagnostics=3"],
            ),
            (&["check", "--jobs", "4"], &["check", "--jobs=4"]),
            (&["check", "-j", "4"], &["check", "-j4"]),
            (&["check", "-j", "4"], &["check", "-j=4"]),
            (&["-j", "4", "check"], &["--jobs=4", "check"]),
        ] {
            assert_eq!(
                check(separated),
                check(joined),
                "{separated:?} vs {joined:?}"
            );
        }
        assert!(check(&["check", "-j4"]).starts_with("jobs=Some(\"4\")"));
        assert!(check(&["check", "--format=json"]).contains("format: Json"));
    }

    #[test]
    fn paths_follow_options_and_a_double_dash() {
        let parsed = check(&[
            "check",
            "--no-cache",
            "--timings",
            "src",
            "--",
            "--not-a-flag",
        ]);
        assert!(parsed.contains("no_cache: true"), "{parsed}");
        assert!(parsed.contains("timings: true"), "{parsed}");
        assert!(
            parsed.contains(r#"paths: ["src", "--not-a-flag"]"#),
            "{parsed}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_path_that_is_not_utf8_is_kept() {
        use std::os::unix::ffi::OsStringExt;
        let path = OsString::from_vec(b"bad\xffname".to_vec());
        let cli = parse_cli(
            ["polint-local-rules", "check"]
                .into_iter()
                .map(OsString::from)
                .chain([path.clone()]),
        )
        .expect("parse");
        let Command::Check(check) = cli.command else {
            panic!("not a check");
        };
        assert_eq!(check.paths, vec![std::path::PathBuf::from(path)]);
    }

    #[test]
    fn help_is_answered_at_every_level() {
        for args in [
            &["--help"][..],
            &["-h"],
            &["check", "--help"],
            &["check", "-h"],
            &["inspect", "-h"],
            &["inspect", "rule", "--help"],
        ] {
            let cli = parse(args).expect("help parses");
            assert!(matches!(cli.command, Command::Help(_)), "{args:?}");
        }
    }

    #[test]
    fn inspect_needs_its_rule_subcommand() {
        let cli = parse(&["inspect", "rule", "--format=json", "--rule", "local/*"])
            .expect("inspect rule parses");
        let Command::InspectRule(inspect) = cli.command else {
            panic!("not inspect rule");
        };
        assert!(format!("{inspect:?}").contains("format: Json"));
        assert_eq!(inspect.rule.as_deref(), Some("local/*"));
        assert!(error(&["inspect"]).contains("missing `inspect` subcommand"));
        assert!(error(&["inspect", "rules"]).contains("unrecognized `inspect` subcommand"));
    }

    #[test]
    fn mistakes_are_refused_by_name() {
        assert!(error(&[]).contains("missing subcommand"));
        assert!(error(&["lint"]).contains("unrecognized subcommand `lint`"));
        assert!(error(&["--verbose", "check"]).contains("unexpected argument `--verbose`"));
        assert!(error(&["check", "--verbose"]).contains("unexpected argument `--verbose`"));
        assert!(error(&["check", "--format"]).contains("missing value for `--format`"));
        assert!(error(&["check", "-j"]).contains("missing value for `-j`"));
        assert!(error(&["check", "--format=xml"]).contains("invalid `--format` value `xml`"));
        assert!(error(&["check", "--fail-on", "info"]).contains("invalid `--fail-on`"));
        assert!(error(&["check", "--max-diagnostics=many"]).contains("--max-diagnostics"));
        assert!(error(&["inspect", "rule", "--rule"]).contains("missing value for `--rule`"));
    }

    #[test]
    fn reconcile_host_environment_aligns_rayon_threads_when_polint_jobs_is_valid() {
        let env = |pairs: &[(&str, &str)]| {
            super::reconcile_host_environment(
                pairs
                    .iter()
                    .map(|(k, v)| (OsString::from(k), OsString::from(v))),
                8,
            )
        };
        let aligned = env(&[("POLINT_JOBS", "3"), ("RAYON_NUM_THREADS", "6")]);
        assert!(aligned.contains(&(OsString::from("RAYON_NUM_THREADS"), OsString::from("3"))));

        let pct = env(&[("POLINT_JOBS", "50%")]);
        assert!(pct.contains(&(OsString::from("RAYON_NUM_THREADS"), OsString::from("4"))));

        // Invalid POLINT_JOBS leaves RAYON_NUM_THREADS untouched so the host
        // reports the invalid POLINT_JOBS error on execution.
        let invalid = env(&[("POLINT_JOBS", "nope"), ("RAYON_NUM_THREADS", "6")]);
        assert!(invalid.contains(&(OsString::from("RAYON_NUM_THREADS"), OsString::from("6"))));

        let absent = env(&[("RAYON_NUM_THREADS", "6")]);
        assert!(absent.contains(&(OsString::from("RAYON_NUM_THREADS"), OsString::from("6"))));
    }

    #[test]
    fn reconcile_host_environment_respects_case_sensitivity() {
        let env_with = |pairs: &[(&str, &str)], case_insensitive: bool| {
            super::reconcile_host_environment_with_case_sensitivity(
                pairs
                    .iter()
                    .map(|(k, v)| (OsString::from(k), OsString::from(v))),
                8,
                case_insensitive,
            )
        };

        // Windows-style case-insensitive lookup matches mixed/lower-case
        // POLINT_JOBS and updates an existing mixed-case RAYON_NUM_THREADS in
        // place without introducing a duplicate entry.
        let windows_updated = env_with(&[("polint_jobs", "3"), ("rayon_num_threads", "6")], true);
        assert_eq!(windows_updated.len(), 2);
        assert!(
            windows_updated.contains(&(OsString::from("rayon_num_threads"), OsString::from("3")))
        );

        let windows_inserted = env_with(&[("Polint_Jobs", "50%")], true);
        assert!(
            windows_inserted.contains(&(OsString::from("RAYON_NUM_THREADS"), OsString::from("4")))
        );

        // POSIX case-sensitive lookup ignores lowercase polint_jobs and does
        // not treat lowercase rayon_num_threads as RAYON_NUM_THREADS.
        let posix_ignored = env_with(&[("polint_jobs", "3"), ("RAYON_NUM_THREADS", "6")], false);
        assert!(
            posix_ignored.contains(&(OsString::from("RAYON_NUM_THREADS"), OsString::from("6")))
        );

        let posix_distinct = env_with(&[("POLINT_JOBS", "3"), ("rayon_num_threads", "6")], false);
        assert!(
            posix_distinct.contains(&(OsString::from("rayon_num_threads"), OsString::from("6")))
        );
        assert!(
            posix_distinct.contains(&(OsString::from("RAYON_NUM_THREADS"), OsString::from("3")))
        );

        // Default wrapper follows the active platform's environment semantics.
        let platform = super::reconcile_host_environment(
            [
                (OsString::from("polint_jobs"), OsString::from("3")),
                (OsString::from("RAYON_NUM_THREADS"), OsString::from("6")),
            ]
            .into_iter(),
            8,
        );
        let expected_rayon = if cfg!(windows) { "3" } else { "6" };
        assert!(platform.contains(&(
            OsString::from("RAYON_NUM_THREADS"),
            OsString::from(expected_rayon),
        )));
    }
}
