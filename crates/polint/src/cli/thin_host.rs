//! Engine-side driver for thin-SDK rule hosts (`polint` built without the
//! `engine` feature).
//!
//! Probes a compiled rule host binary once (cached by binary identity), runs
//! analysis inside the prebuilt `polint` engine, writes a selective `PLB1`
//! snapshot containing only the fact families requested by enabled rules, and
//! executes the rule host binary while servicing policy/data-flow RPC queries
//! in-process.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
#[cfg(target_os = "linux")]
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use crate::analysis_kernel::{AnalysisKernel, KernelInput};
use crate::analysis_plan::{AnalysisPlan, RulePlanInputs};
use crate::cache::CacheLayout;
use crate::cache::rule_timings::{read_rule_timings, write_rule_timings};
use crate::cache::rules_store;
use crate::core::{AnalysisDb, RuleKind};
use crate::diagnostics::{Diagnostic, RunSummary, apply_report_filters};
use crate::ignores::apply_ignores;
use crate::rule_manifest::{InspectRuleReport, RuleManifest, RuleManifestWire};
use crate::snapshot_protocol::{
    ChildMessage, EngineQueryRequest, EngineQueryResponse, HOST_INFO_MAGIC, HostExecutionMode,
    HostInfo, HostInfoHeader, HostRuleEntry, SNAPSHOT_PROTOCOL_VERSION, SnapshotFactSelection,
    SnapshotHeader, WireRuleOptions, read_frame, timings_from_nanos, timings_to_nanos, write_frame,
    write_snapshot_to_writer,
};

use super::{CheckArgs, apply_local_rule_host_env, forward_rule_host_stderr, rules_host_error};

static SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedHostProbe {
    canonical_path: String,
    file_len: u64,
    mtime_nanos: u128,
    /// The environment the host was probed with: a host may register rules
    /// by it, so another environment asks the host again.
    environment: String,
    info: Option<HostInfo>,
}

/// A digest of the environment `command` starts its host with: what it
/// inherits, with the variables the command sets or removes applied.
fn host_environment_digest(command: &ProcessCommand) -> String {
    // Windows matches variable names without regard to case, so `PATH` set or
    // removed on the command is the inherited `Path`.
    let name = |key: &std::ffi::OsStr| -> OsString {
        if cfg!(windows) {
            key.to_string_lossy().to_uppercase().into()
        } else {
            key.to_os_string()
        }
    };
    let mut environment = std::env::vars_os()
        .map(|(key, value)| (name(&key), value))
        .collect::<BTreeMap<_, _>>();
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => environment.insert(name(key), value.to_os_string()),
            None => environment.remove(&name(key)),
        };
    }
    let variables = environment
        .iter()
        .map(|(key, value)| format!("{}={}", key.to_string_lossy(), value.to_string_lossy()))
        .collect::<Vec<_>>();
    let parts = variables.iter().map(String::as_str).collect::<Vec<_>>();
    crate::internal_core::stable_hash(&parts)
}

/// Probes whether `binary` is a thin-SDK rule host, returning its [`HostInfo`]
/// when it speaks the current snapshot protocol in [`HostExecutionMode::ThinSdk`].
///
/// Static mock binaries and embedded-engine hosts return `Ok(None)` so callers
/// fall through to direct embedded execution. A thin-SDK host built for another
/// snapshot protocol is an error naming both versions: this engine cannot run
/// it, and no other execution path can either.
pub(super) fn probe_thin_sdk_host(
    root: &Path,
    binary: &Path,
    cache_layout: &CacheLayout,
    cargo_env: Option<&[(OsString, OsString)]>,
    use_probe_cache: bool,
) -> Result<Option<HostInfo>> {
    // A host given cargo's environment may register rules by it; it is probed
    // with that environment, and not cached by binary identity alone. A run
    // without caches (`--no-cache`) asks the host itself too.
    let identity = (use_probe_cache && cargo_env.is_none())
        .then(|| binary_identity(binary))
        .flatten();
    let mut command = host_command(root, binary, cargo_env, cache_layout);
    command
        .arg("__polint-host-info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let environment = host_environment_digest(&command);
    if let Some((ref canonical, len, mtime_nanos)) = identity
        && let Some(cached) =
            read_cached_probe(cache_layout, canonical, len, mtime_nanos, &environment)
    {
        return Ok(cached.filter(|info| info.mode == HostExecutionMode::ThinSdk));
    }

    let Ok(output) = command.output() else {
        return Ok(None);
    };
    if !output.status.success() {
        return Ok(None);
    }

    if let Ok(header) = serde_json::from_slice::<HostInfoHeader>(&output.stdout)
        && header.magic == HOST_INFO_MAGIC
        && header.protocol_version != SNAPSHOT_PROTOCOL_VERSION
        && header.mode != serde_json::to_value(HostExecutionMode::Embedded).ok()
    {
        bail!(
            "rule host {} was built with the polint {} SDK, which speaks thin-SDK snapshot \
             protocol {}; this polint {} engine speaks protocol {}. Build the rule pack against \
             polint {} or install the polint engine matching its SDK",
            binary.display(),
            if header.sdk_version.is_empty() {
                "(unknown)"
            } else {
                header.sdk_version.as_str()
            },
            header.protocol_version,
            env!("CARGO_PKG_VERSION"),
            SNAPSHOT_PROTOCOL_VERSION,
            env!("CARGO_PKG_VERSION"),
        );
    }

    let probed = serde_json::from_slice::<HostInfo>(&output.stdout)
        .ok()
        .filter(|info| {
            info.magic == HOST_INFO_MAGIC && info.protocol_version == SNAPSHOT_PROTOCOL_VERSION
        });

    if let Some((canonical, len, mtime_nanos)) = identity {
        write_cached_probe(
            cache_layout,
            canonical,
            len,
            mtime_nanos,
            &environment,
            probed.as_ref(),
        );
    }

    Ok(probed.filter(|info| info.mode == HostExecutionMode::ThinSdk))
}

fn binary_identity(binary: &Path) -> Option<(String, u64, u128)> {
    let canonical = fs::canonicalize(binary).ok()?;
    let meta = fs::metadata(&canonical).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((canonical.to_string_lossy().into_owned(), meta.len(), mtime))
}

fn probe_cache_path(cache_layout: &CacheLayout, canonical_path: &str) -> PathBuf {
    let key = crate::internal_core::stable_hash(&[
        HOST_INFO_MAGIC,
        env!("CARGO_PKG_VERSION"),
        canonical_path,
    ]);
    cache_layout
        .rules_target_dir()
        .join("host-info")
        .join(format!("{key}.bin"))
}

fn read_cached_probe(
    cache_layout: &CacheLayout,
    canonical_path: &str,
    file_len: u64,
    mtime_nanos: u128,
    environment: &str,
) -> Option<Option<HostInfo>> {
    let path = probe_cache_path(cache_layout, canonical_path);
    let bytes = fs::read(path).ok()?;
    let cached: CachedHostProbe = crate::bin_codec::from_slice(&bytes).ok()?;
    if cached.canonical_path == canonical_path
        && cached.file_len == file_len
        && cached.mtime_nanos == mtime_nanos
        && cached.environment == environment
    {
        if let Some(info) = &cached.info
            && (info.magic != HOST_INFO_MAGIC || info.protocol_version != SNAPSHOT_PROTOCOL_VERSION)
        {
            return None;
        }
        return Some(cached.info);
    }
    None
}

fn write_cached_probe(
    cache_layout: &CacheLayout,
    canonical_path: String,
    file_len: u64,
    mtime_nanos: u128,
    environment: &str,
    info: Option<&HostInfo>,
) {
    let path = probe_cache_path(cache_layout, &canonical_path);
    if let Some(parent) = path.parent() {
        let _ = rules_store::create_dir_all_private(parent);
    }
    let record = CachedHostProbe {
        canonical_path,
        file_len,
        mtime_nanos,
        environment: environment.to_string(),
        info: info.cloned(),
    };
    let Ok(bytes) = crate::bin_codec::to_vec(&record) else {
        return;
    };
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if fs::write(&tmp, bytes).is_ok() {
        let _ = fs::rename(&tmp, &path);
    } else {
        let _ = fs::remove_file(&tmp);
    }
}

/// Runs analysis in-process inside the prebuilt `polint` engine and executes
/// the compiled thin-SDK rule host against the resulting snapshot.
#[allow(clippy::too_many_arguments)]
pub(super) fn run_thin_sdk_rule_host(
    root: &Path,
    manifest: &Path,
    binary: &Path,
    cache_layout: &CacheLayout,
    host_info: &HostInfo,
    args: &CheckArgs,
    apply_ignore_comments: bool,
    kind: &str,
    changed_files: Option<&Path>,
    cargo_env: Option<&[(OsString, OsString)]>,
) -> Result<(Vec<Diagnostic>, RunSummary)> {
    crate::golden_cost::run_with_optional_cost(|| {
        run_thin_sdk_rule_host_inner(
            root,
            manifest,
            binary,
            cache_layout,
            host_info,
            args,
            apply_ignore_comments,
            kind,
            changed_files,
            cargo_env,
        )
    })
}

#[allow(clippy::too_many_arguments)]
fn run_thin_sdk_rule_host_inner(
    root: &Path,
    manifest: &Path,
    binary: &Path,
    cache_layout: &CacheLayout,
    host_info: &HostInfo,
    args: &CheckArgs,
    apply_ignore_comments: bool,
    kind: &str,
    changed_files: Option<&Path>,
    cargo_env: Option<&[(OsString, OsString)]>,
) -> Result<(Vec<Diagnostic>, RunSummary)> {
    let loaded = crate::runner::load_config_for_check(root, &args.paths)?;
    let cache = crate::cache::Cache::default_for_repo(root, !args.no_cache);
    let config_digest = crate::cache::keys::config_hash(&loaded);
    let enabled = crate::runner::selected_rule_patterns(&loaded, args.profile.as_deref())?;
    let wanted_kind = match kind {
        "check" => RuleKind::Check,
        "review" => RuleKind::Review,
        other => bail!("unsupported rule host kind `{other}`"),
    };

    let entries: Vec<HostRuleEntry> = host_info
        .entries
        .iter()
        .filter(|entry| match entry {
            HostRuleEntry::Rule { meta, .. } | HostRuleEntry::CapabilitiesPanic { meta, .. } => {
                meta.kind == wanted_kind
            }
            HostRuleEntry::MetaPanic => true,
        })
        .cloned()
        .collect();

    let mut plan_inputs = RulePlanInputs::collect_host_rules(&entries, enabled.as_ref());
    plan_inputs.retain_rule_pattern(args.only_rule.as_deref());
    let exact_enabled = plan_inputs.exact_rule_ids();
    let options = plan_inputs.rule_options_from_config(&loaded);
    let rule_digest = plan_inputs.rule_digest(&options);
    let plan = AnalysisPlan::from_inputs(&plan_inputs, &options);

    let mut diagnostics = plan_inputs.diagnostics();
    diagnostics.extend(plan.diagnostics());

    let mut output = AnalysisKernel::run_for_rule_check(KernelInput {
        loaded: &loaded,
        cache: &cache,
        config_digest: &config_digest,
        rule_digest: &rule_digest,
        plan: &plan,
        parallel: true,
    })?;
    diagnostics.extend(std::mem::take(&mut output.diagnostics));

    if let Some(path) = changed_files {
        let changeset = crate::runner::read_changeset(path)?;
        output.db.set_changeset(changeset);
    }

    let timings = read_rule_timings(&cache, &config_digest, &rule_digest);

    let mut blocked = output.runtime_blocked_rules.clone();
    for entry in output.capability_support.entries() {
        if entry.status != crate::core::CapabilitySupportStatus::Supported {
            blocked.extend(entry.rules.iter().cloned());
        }
    }

    let selection = SnapshotFactSelection::from_host_rules(&entries, &exact_enabled, &blocked);
    let mut wire_options = BTreeMap::new();
    for (id, opt) in &options {
        wire_options.insert(id.clone(), WireRuleOptions::from_options(opt)?);
    }

    let snapshot_header = SnapshotHeader {
        jobs_threads: crate::jobs::resolved_job_count(),
        parallel: true,
        kind: wanted_kind,
        exact_enabled,
        options: wire_options,
        capability_support: output.capability_support.clone(),
        completeness: output.completeness.clone(),
        runtime_blocked_rules: output.runtime_blocked_rules.clone(),
        unavailable_capabilities: output.db.unavailable_capabilities().clone(),
        timings_nanos: timings.as_ref().map(timings_to_nanos),
        go_semantic_route_budget_steps: if selection.routes {
            output.db.go_semantic_route_budget_steps()
        } else {
            None
        },
        has_source_text: selection.source_text,
    };
    let snap_t0 = Instant::now();
    let snapshot_file = SnapshotTempFile::write_streaming(&snapshot_header, &output.db, selection)?;
    let snap_ms = snap_t0.elapsed().as_millis();

    let child_t0 = Instant::now();
    let wire_response = execute_snapshot_child(
        root,
        manifest,
        binary,
        cache_layout,
        snapshot_file.path(),
        &output.db,
        cargo_env,
    )?;
    let child_ms = child_t0.elapsed().as_millis();
    drop(snapshot_file);
    tracing::debug!(
        target: "polint::thin_host",
        snapshot_write_ms = snap_ms,
        child_exec_ms = child_ms,
        "thin-SDK snapshot round-trip complete"
    );

    let recorded_timings = timings_from_nanos(&wire_response.timings_nanos);
    write_rule_timings(&cache, &config_digest, &rule_digest, &recorded_timings);

    diagnostics.extend(wire_response.diagnostics);
    let file_paths = output
        .db
        .files()
        .iter()
        .map(|file| file.relative_path.as_str())
        .collect::<Vec<_>>();
    let run_summary = RunSummary {
        rules: plan.rule_execution_rows(
            &options,
            &file_paths,
            &diagnostics,
            &wire_response.observed_events,
        ),
        providers: crate::analysis_kernel::provider_outcome_rows(
            &output.run_report.provider_outcomes,
            &output.run_report.provider_telemetry,
        ),
        budgets: RunSummary::budget_rows(&diagnostics),
    };
    if apply_ignore_comments {
        diagnostics = apply_ignores(&output.db, diagnostics, &loaded.config.ignores).diagnostics;
    }
    diagnostics = apply_report_filters(diagnostics, args.only_rule.as_deref());

    Ok((diagnostics, run_summary))
}

#[allow(clippy::too_many_arguments)]
fn execute_snapshot_child(
    root: &Path,
    manifest: &Path,
    binary: &Path,
    cache_layout: &CacheLayout,
    snapshot_path: &Path,
    db: &AnalysisDb,
    cargo_env: Option<&[(OsString, OsString)]>,
) -> Result<crate::snapshot_protocol::RuleRunWireResponse> {
    // Replies travel on a pipe of their own, so the host's standard input stays
    // empty for its rules and the processes they start, as an embedded host's is.
    let (reply_reader, reply_writer) =
        std::io::pipe().context("failed to create the thin-SDK reply pipe")?;
    let mut command = host_command(root, binary, cargo_env, cache_layout);
    command
        .arg("__polint-run-snapshot")
        .arg(snapshot_path)
        .arg(inheritable_reply_handle(&reply_reader)?.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let spawned = command.spawn();
    // The host holds its own copy now; the engine keeps only the write end.
    drop(reply_reader);
    let mut child = spawned.with_context(|| {
        format!(
            "failed to spawn thin-SDK rule host {} ({})",
            binary.display(),
            manifest.display()
        )
    })?;

    let child_stdout = child
        .stdout
        .take()
        .context("thin-SDK rule host stdout pipe missing")?;
    let mut child_stderr = child
        .stderr
        .take()
        .context("thin-SDK rule host stderr pipe missing")?;

    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = child_stderr.read_to_end(&mut buf);
        buf
    });

    let mut writer = BufWriter::new(reply_writer);
    let mut reader = BufReader::new(child_stdout);

    let mut final_response = None;
    let mut protocol_error: Option<anyhow::Error> = None;

    loop {
        match read_frame::<_, ChildMessage>(&mut reader) {
            Ok(ChildMessage::Query(query)) => {
                let response = handle_engine_query(db, query);
                if let Err(error) = write_frame(&mut writer, &response) {
                    protocol_error = Some(error);
                    break;
                }
            }
            Ok(ChildMessage::Done(response)) => {
                final_response = Some(response);
                break;
            }
            // The host closed its output before a whole frame: it exited
            // without reporting, which the missing result below names.
            Err(error) if ends_at_closed_stream(&error) => break,
            Err(error) => {
                protocol_error = Some(error);
                break;
            }
        }
    }

    drop(writer);
    drop(reader);

    let status = child.wait().with_context(|| {
        format!(
            "failed to wait on thin-SDK rule host {}",
            manifest.display()
        )
    })?;
    let stderr = stderr_handle.join().unwrap_or_default();

    // A broken reply stream is the cause when there is one: the host then fails
    // only because the engine stopped answering it.
    if let Some(error) = protocol_error {
        return Err(error).with_context(|| {
            format!(
                "thin-SDK rule host protocol failed for {} (host {status}); standard output \
                 carries engine replies, so a rule must not print to it\nhost stderr:\n{}",
                manifest.display(),
                String::from_utf8_lossy(&stderr).trim_end()
            )
        });
    }

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr);
        bail!(rules_host_error::rules_host_error_message(
            &manifest.display().to_string(),
            status,
            "",
            stderr_text.as_ref(),
        ));
    }

    forward_rule_host_stderr(&stderr);

    final_response.with_context(|| {
        format!(
            "thin-SDK rule host {} exited without sending results",
            manifest.display()
        )
    })
}

/// The command that starts the host binary, with the environment `cargo run`
/// would give it when a cargo config shapes that environment.
fn host_command(
    root: &Path,
    binary: &Path,
    cargo_env: Option<&[(OsString, OsString)]>,
    cache_layout: &CacheLayout,
) -> ProcessCommand {
    let mut command = ProcessCommand::new(binary);
    command.current_dir(root);
    match cargo_env {
        // Cargo's environment already holds what polint set for the host, as
        // the cargo config left it: a value the config forces stays forced.
        Some(environment) => {
            command
                .env_clear()
                .envs(environment.iter().map(|(key, value)| (key, value)));
        }
        None => apply_local_rule_host_env(&mut command, cache_layout),
    }
    command
}

/// The reply pipe's read end made inheritable by the host, as the number the
/// host names it by.
#[cfg(unix)]
fn inheritable_reply_handle(reader: &std::io::PipeReader) -> Result<i64> {
    use std::os::fd::AsRawFd;
    rustix::io::fcntl_setfd(reader, rustix::io::FdFlags::empty())
        .context("failed to pass the thin-SDK reply pipe to the rule host")?;
    Ok(i64::from(reader.as_raw_fd()))
}

#[cfg(windows)]
#[allow(unsafe_code)]
fn inheritable_reply_handle(reader: &std::io::PipeReader) -> Result<i64> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    let handle = reader.as_raw_handle();
    // SAFETY: `handle` is the live pipe handle `reader` owns for this call.
    let ok = unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to pass the thin-SDK reply pipe to the rule host");
    }
    Ok(handle as usize as i64)
}

fn ends_at_closed_stream(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof)
    })
}

fn handle_engine_query(db: &AnalysisDb, request: EngineQueryRequest) -> EngineQueryResponse {
    match request {
        EngineQueryRequest::EventsMatching(query) => {
            let _ = crate::policy_queries::take_observed_events();
            let items = crate::policy_queries::matching_events(db, query);
            let observed_events = crate::policy_queries::take_observed_events();
            EngineQueryResponse::Violations {
                items,
                observed_events,
            }
        }
        EngineQueryRequest::CallsForbiddenReachable(query) => {
            let _ = crate::policy_queries::take_observed_events();
            let items = crate::policy_queries::forbidden_reachable(db, query);
            let observed_events = crate::policy_queries::take_observed_events();
            EngineQueryResponse::Violations {
                items,
                observed_events,
            }
        }
        EngineQueryRequest::ControlFlowMissingGuard(query) => {
            let _ = crate::policy_queries::take_observed_events();
            let items = crate::policy_queries::missing_guards(db, query);
            let observed_events = crate::policy_queries::take_observed_events();
            EngineQueryResponse::Violations {
                items,
                observed_events,
            }
        }
        EngineQueryRequest::ControlFlowGuardOutcomes(query) => {
            let _ = crate::policy_queries::take_observed_events();
            let items = crate::policy_queries::guard_outcomes(db, query);
            let observed_events = crate::policy_queries::take_observed_events();
            EngineQueryResponse::Outcomes {
                items,
                observed_events,
            }
        }
        EngineQueryRequest::ControlFlowMissingCleanup(query) => {
            let _ = crate::policy_queries::take_observed_events();
            let items = crate::policy_queries::missing_cleanup(db, query);
            let observed_events = crate::policy_queries::take_observed_events();
            EngineQueryResponse::Violations {
                items,
                observed_events,
            }
        }
        EngineQueryRequest::DataFlowForbidden(query) => {
            let _ = crate::policy_queries::take_observed_events();
            let items = crate::policy_queries::forbidden_flows(db, query);
            let observed_events = crate::policy_queries::take_observed_events();
            EngineQueryResponse::Violations {
                items,
                observed_events,
            }
        }
        EngineQueryRequest::DataFlowFlows(spec) => {
            let answer = crate::flow_queries::flows(db, &spec);
            EngineQueryResponse::Flows { answer }
        }
    }
}

/// Builds an [`InspectRuleReport`] inside the prebuilt engine for a thin-SDK
/// rule host so `capability_support` and resolved config options match an
/// embedded host verbatim.
pub(super) fn inspect_thin_sdk_rule_host(
    root: &Path,
    host_info: &HostInfo,
) -> Result<InspectRuleReport> {
    let loaded = crate::runner::load_config_for_check(root, &[])?;
    let plan_inputs = RulePlanInputs::collect_host_rules(&host_info.entries, None);
    let options = plan_inputs.rule_options_from_config(&loaded);
    let plan = AnalysisPlan::from_inputs(&plan_inputs, &options);
    let mut manifests = Vec::new();
    for entry in &host_info.entries {
        if let HostRuleEntry::Rule {
            meta,
            capabilities,
            fact_views,
        } = entry
        {
            let manifest = RuleManifest::from_parts(
                meta.clone(),
                *capabilities,
                fact_views.clone(),
                options.get(&meta.id),
            );
            manifests.push(RuleManifestWire::from_manifest(
                manifest,
                None,
                plan.support_view(),
            ));
        }
    }
    Ok(InspectRuleReport::new(
        "polint-local-rules",
        &host_info.sdk_version,
        manifests,
    ))
}

enum SnapshotTempFile {
    /// Anonymous RAM-backed file inherited across `exec` on Linux and read by
    /// the child via `/proc/self/fd/<fd>`. Avoids `/dev/shm` (which
    /// `systemd-logind` `RemoveIPC=yes` can sweep mid-run) and leaks zero
    /// files on `SIGKILL`.
    #[cfg(target_os = "linux")]
    Memfd { _file: fs::File, fd_path: PathBuf },
    /// Private file under `std::env::temp_dir()`, removed on drop.
    TempFile { path: PathBuf },
}

impl SnapshotTempFile {
    fn write_streaming(
        header: &SnapshotHeader,
        db: &AnalysisDb,
        selection: SnapshotFactSelection,
    ) -> Result<Self> {
        #[cfg(target_os = "linux")]
        if Path::new("/proc/self/fd").is_dir()
            && let Ok(fd) =
                rustix::fs::memfd_create(c"polint-snap", rustix::fs::MemfdFlags::empty())
        {
            use std::os::fd::AsRawFd;

            let file = fs::File::from(fd);
            let fd_path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
            let mut writer = BufWriter::with_capacity(256 * 1024, file);
            write_snapshot_to_writer(&mut writer, header, db, selection)
                .with_context(|| format!("failed to write snapshot {}", fd_path.display()))?;
            writer
                .flush()
                .with_context(|| format!("failed to flush snapshot {}", fd_path.display()))?;
            let mut file = writer
                .into_inner()
                .map_err(|error| error.into_error())
                .with_context(|| format!("failed to flush snapshot {}", fd_path.display()))?;
            file.seek(SeekFrom::Start(0))
                .with_context(|| format!("failed to rewind snapshot {}", fd_path.display()))?;
            return Ok(Self::Memfd {
                _file: file,
                fd_path,
            });
        }

        Self::write_temp_file(header, db, selection)
    }

    /// Writes the snapshot to a private file under `std::env::temp_dir()`,
    /// the path taken where no anonymous memory file is available.
    fn write_temp_file(
        header: &SnapshotHeader,
        db: &AnalysisDb,
        selection: SnapshotFactSelection,
    ) -> Result<Self> {
        let dir = std::env::temp_dir();
        let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("polint-snap-{}-{seq}.bin", std::process::id());
        let path = dir.join(name);
        let file = open_private_file(&path)
            .with_context(|| format!("failed to create snapshot {}", path.display()))?;
        let guard = Self::TempFile { path };
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        write_snapshot_to_writer(&mut writer, header, db, selection)
            .with_context(|| format!("failed to write snapshot {}", guard.path().display()))?;
        writer
            .flush()
            .with_context(|| format!("failed to flush snapshot {}", guard.path().display()))?;
        Ok(guard)
    }

    fn path(&self) -> &Path {
        match self {
            #[cfg(target_os = "linux")]
            Self::Memfd { fd_path, .. } => fd_path,
            Self::TempFile { path } => path,
        }
    }
}

impl Drop for SnapshotTempFile {
    fn drop(&mut self) {
        match self {
            Self::TempFile { path } => {
                let _ = fs::remove_file(path);
            }
            #[cfg(target_os = "linux")]
            Self::Memfd { .. } => {}
        }
    }
}

fn open_private_file(path: &Path) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

#[cfg(test)]
mod tests {
    use super::{SnapshotTempFile, host_environment_digest, read_cached_probe, write_cached_probe};
    use crate::cache::CacheLayout;
    use crate::snapshot_protocol::{HostExecutionMode, HostInfo};

    /// The probe cache is keyed by the environment the host is started with,
    /// including what polint sets for it (such as the job count), not only by
    /// what polint inherited.
    #[test]
    fn the_probe_environment_includes_what_polint_sets_for_the_host() {
        let host = |jobs: Option<&str>| {
            let mut command = std::process::Command::new("host");
            if let Some(jobs) = jobs {
                command.env("POLINT_TEST_PROBE_JOBS", jobs);
            }
            host_environment_digest(&command)
        };
        assert_eq!(host(Some("2")), host(Some("2")));
        assert_ne!(host(Some("1")), host(Some("2")));
        assert_ne!(host(None), host(Some("1")));
        let mut removed = std::process::Command::new("host");
        removed.env_remove("PATH");
        assert_ne!(host_environment_digest(&removed), host(None));
    }

    /// A probe is reused only for the binary it was taken of: a rebuilt host
    /// (another length or modification time) is probed again, so a rule added
    /// to the pack is planned.
    #[test]
    fn a_cached_probe_answers_only_for_the_same_binary_identity() {
        let temp = tempfile::tempdir().expect("tempdir");
        let layout = CacheLayout::from_root(temp.path());
        let info = HostInfo::collect(&[], HostExecutionMode::ThinSdk);
        let path = "/repo/.polint/cache/rules-target/release/host";
        write_cached_probe(&layout, path.to_string(), 100, 7, "env", Some(&info));

        let cached = read_cached_probe(&layout, path, 100, 7, "env").expect("same binary hits");
        assert_eq!(
            cached.map(|info| info.protocol_version),
            Some(info.protocol_version)
        );
        assert!(
            read_cached_probe(&layout, path, 101, 7, "env").is_none(),
            "length changed"
        );
        assert!(
            read_cached_probe(&layout, path, 100, 8, "env").is_none(),
            "mtime changed"
        );
        assert!(
            read_cached_probe(&layout, path, 100, 7, "another env").is_none(),
            "a host may register rules by its environment, so another one probes again"
        );
        assert!(
            read_cached_probe(&layout, "/other/host", 100, 7, "env").is_none(),
            "another binary"
        );

        write_cached_probe(&layout, path.to_string(), 100, 9, "env", None);
        assert_eq!(
            read_cached_probe(&layout, path, 100, 9, "env").map(|info| info.is_some()),
            Some(false),
            "a binary that is not a thin host is remembered as such"
        );
    }

    use crate::core::AnalysisDb;
    use crate::snapshot_protocol::snapshot_layout;
    use crate::snapshot_protocol::{SnapshotFactSelection, write_snapshot_to_writer};

    fn db() -> AnalysisDb {
        let mut db = AnalysisDb::new();
        db.add_file(
            "/repo/a.ts".into(),
            "a.ts".to_string(),
            "export const a = 1;\n".to_string(),
        );
        db
    }

    fn selection() -> SnapshotFactSelection {
        SnapshotFactSelection {
            source_text: true,
            ..SnapshotFactSelection::default()
        }
    }

    fn expected_bytes(db: &AnalysisDb) -> Vec<u8> {
        let mut bytes = Vec::new();
        write_snapshot_to_writer(&mut bytes, &snapshot_layout::header(true), db, selection())
            .expect("encode snapshot");
        bytes
    }

    #[test]
    fn temp_file_snapshot_holds_the_full_snapshot_and_is_removed_on_drop() {
        let db = db();
        let snapshot =
            SnapshotTempFile::write_temp_file(&snapshot_layout::header(true), &db, selection())
                .expect("write snapshot file");
        let path = snapshot.path().to_path_buf();
        assert!(matches!(snapshot, SnapshotTempFile::TempFile { .. }));
        assert!(path.starts_with(std::env::temp_dir()), "{}", path.display());

        let bytes = std::fs::read(&path).expect("the host reads the snapshot by path");
        assert_eq!(
            bytes,
            expected_bytes(&db),
            "the file is complete and flushed"
        );
        snapshot_layout::parse(&bytes);

        drop(snapshot);
        assert!(!path.exists(), "{} survived drop", path.display());
    }

    #[cfg(unix)]
    #[test]
    fn temp_file_snapshot_is_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;

        let snapshot =
            SnapshotTempFile::write_temp_file(&snapshot_layout::header(true), &db(), selection())
                .expect("write snapshot file");
        let mode = std::fs::metadata(snapshot.path())
            .expect("snapshot metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "mode {mode:o}");
    }

    #[test]
    fn temp_file_snapshots_written_together_get_distinct_paths() {
        let db = db();
        let header = snapshot_layout::header(true);
        let first = SnapshotTempFile::write_temp_file(&header, &db, selection()).expect("first");
        let second = SnapshotTempFile::write_temp_file(&header, &db, selection()).expect("second");
        assert_ne!(first.path(), second.path());
        let second_path = second.path().to_path_buf();
        drop(first);
        assert!(
            second_path.exists(),
            "dropping one snapshot keeps the other"
        );
    }

    #[test]
    fn streamed_snapshot_is_readable_by_path_from_the_start() {
        let db = db();
        let snapshot =
            SnapshotTempFile::write_streaming(&snapshot_layout::header(true), &db, selection())
                .expect("write snapshot");
        let bytes = std::fs::read(snapshot.path()).expect("read snapshot by path");
        assert_eq!(bytes, expected_bytes(&db));
    }
}
