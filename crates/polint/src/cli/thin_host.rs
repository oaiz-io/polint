//! Engine-side driver for thin-SDK rule hosts (`polint` built without the
//! `engine` feature).
//!
//! Asks a compiled rule host binary for its rules on every run, runs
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
use std::time::Instant;

use anyhow::{Context, Result, bail};

use crate::analysis_kernel::{AnalysisKernel, KernelInput};
use crate::analysis_plan::{AnalysisPlan, RulePlanInputs};
use crate::cache::CacheLayout;
use crate::cache::rule_timings::{read_rule_timings, write_rule_timings};
use crate::core::{AnalysisDb, RuleKind};
use crate::diagnostics::{RunSummary, apply_report_filters};
use crate::ignores::{apply_ignores, apply_ignores_diagnostics};
use crate::rule_manifest::{InspectRuleReport, RuleManifest, RuleManifestWire};
use crate::snapshot_protocol::{
    ChildMessage, EngineQueryRequest, EngineQueryResponse, HOST_INFO_MAGIC, HostExecutionMode,
    HostInfo, HostInfoHeader, HostRuleEntry, SNAPSHOT_PROTOCOL_VERSION, SnapshotFactSelection,
    SnapshotHeader, SnapshotSourcePlan, WireRuleOptions, read_frame, timings_from_nanos,
    timings_to_nanos, write_frame, write_snapshot_to_writer_with_plan,
};

use super::{
    HostReuseData, HostReuseMode, HostRunOptions, LocalRuleHostOutput, apply_local_rule_host_env,
    backfill_diagnostic_files, file_counts_from_db, forward_rule_host_stderr, rules_host_error,
};

static SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(0);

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
) -> Result<Option<HostInfo>> {
    // Asked on every run, as an embedded host registers its rules on every run:
    // a host may register rules by anything it reads (its environment, a file
    // in the repository), and starting it to ask costs a few milliseconds.
    let mut command = host_command(root, binary, cargo_env, cache_layout);
    command
        .arg("__polint-host-info")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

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

    Ok(probed.filter(|info| info.mode == HostExecutionMode::ThinSdk))
}

/// Runs analysis in-process inside the prebuilt `polint` engine and executes
/// the compiled thin-SDK rule host against the resulting snapshot.
pub(super) fn run_thin_sdk_rule_host(
    root: &Path,
    manifest: &Path,
    binary: &Path,
    cache_layout: &CacheLayout,
    host_info: &HostInfo,
    run: HostRunOptions<'_>,
    cargo_env: Option<&[(OsString, OsString)]>,
) -> Result<LocalRuleHostOutput> {
    crate::golden_cost::run_with_optional_cost(|| {
        run_thin_sdk_rule_host_inner(
            root,
            manifest,
            binary,
            cache_layout,
            host_info,
            run,
            cargo_env,
        )
    })
}

fn run_thin_sdk_rule_host_inner(
    root: &Path,
    manifest: &Path,
    binary: &Path,
    cache_layout: &CacheLayout,
    host_info: &HostInfo,
    run: HostRunOptions<'_>,
    cargo_env: Option<&[(OsString, OsString)]>,
) -> Result<LocalRuleHostOutput> {
    debug_assert!(
        !(run.apply_ignore_comments && run.reuse_request.is_some()),
        "thin-SDK host callers must not request both child ignore application and host reuse"
    );
    let args = run.args;
    let loaded = crate::runner::load_config_for_check(root, &args.paths)?;
    let cache = crate::cache::Cache::default_for_repo(root, !args.no_cache);
    let config_digest = crate::cache::keys::config_hash(&loaded);
    let enabled = crate::runner::selected_rule_patterns(&loaded, args.profile.as_deref())?;
    let wanted_kind = match run.kind {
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

    let plan_input_diagnostics = plan_inputs.diagnostics();
    let plan_diagnostics = plan.diagnostics();
    let mut diagnostics = plan_input_diagnostics.clone();
    diagnostics.extend(plan_diagnostics.iter().cloned());

    // Resolve and validate the review changeset ahead of the source loader so
    // eligible `ChangedFiles`-only review runs can skip repository discovery.
    let changeset = match (run.changeset, run.changed_files) {
        (Some(changeset), _) => Some(changeset.clone()),
        (None, Some(path)) => Some(crate::runner::read_changeset(path)?),
        (None, None) => None,
    };
    let allow_changed_only_load = wanted_kind == RuleKind::Review
        && run.allow_changed_only_load
        && run.reuse_request.is_none()
        && plan_input_diagnostics.is_empty()
        && plan_diagnostics.is_empty()
        && loaded.config.path_contexts.pairs.is_empty()
        && plan.is_exclusively_changed_files();
    let changed_only_changeset = allow_changed_only_load
        .then_some(changeset.as_ref())
        .flatten();

    let kernel_scope = AnalysisKernel::rule_discovery_scope(&plan).map(|scope| scope.pattern_set());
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

    if let Some(changeset) = changeset {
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
    let source_plan = selection.source_plan(&output.db);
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
        has_source_text: source_plan.has_source_text,
    };
    let snap_t0 = Instant::now();
    let snapshot_file = SnapshotTempFile::write_streaming_with_plan(
        &snapshot_header,
        &output.db,
        selection,
        &source_plan,
    )?;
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
    if tracing::enabled!(target: "polint::thin_host", tracing::Level::DEBUG) {
        let snapshot_bytes = fs::metadata(snapshot_file.path())
            .map(|meta| meta.len())
            .unwrap_or(0);
        tracing::debug!(
            target: "polint::thin_host",
            snapshot_write_ms = snap_ms,
            child_exec_ms = child_ms,
            snapshot_bytes,
            source_files = source_plan.streamed_source_files,
            source_bytes = source_plan.streamed_source_bytes,
            "thin-SDK snapshot round-trip complete"
        );
    }
    drop(snapshot_file);

    let recorded_timings = timings_from_nanos(&wire_response.timings_nanos);
    write_rule_timings(&cache, &config_digest, &rule_digest, &recorded_timings);

    diagnostics.extend(wire_response.diagnostics);
    let run_summary = if run.need_run_summary {
        let file_paths = output
            .db
            .files()
            .iter()
            .map(|file| file.relative_path.as_str())
            .collect::<Vec<_>>();
        RunSummary {
            rules: plan.rule_execution_rows(
                &options,
                &file_paths,
                &diagnostics,
                &wire_response.observed_events,
                &recorded_timings,
            ),
            providers: crate::analysis_kernel::provider_outcome_rows(
                &output.run_report.provider_outcomes,
                &output.run_report.provider_telemetry,
            ),
            budgets: RunSummary::budget_rows(&diagnostics),
        }
    } else {
        RunSummary::default()
    };

    let reuse = if let Some(request) = run.reuse_request
        && kernel_scope.as_ref() == request.expected_scope
    {
        // Match the outer CLI sequence identically: filter host diagnostics,
        // backfill any diagnostic files missing from the analyzed DB, compute
        // language counts and/or apply ignore comments on the exact same
        // population, then apply report filters.
        diagnostics = apply_report_filters(diagnostics, args.only_rule.as_deref());
        backfill_diagnostic_files(&mut output.db, &diagnostics, root);
        let data = match request.mode {
            HostReuseMode::FileCountsOnly => {
                HostReuseData::FileCountsOnly(file_counts_from_db(&output.db))
            }
            HostReuseMode::ApplyIgnoresOnly => {
                diagnostics =
                    apply_ignores_diagnostics(&output.db, diagnostics, &loaded.config.ignores);
                HostReuseData::IgnoresApplied
            }
            HostReuseMode::IgnoreReportOnly => {
                let applied = apply_ignores(&output.db, diagnostics, &loaded.config.ignores);
                diagnostics = applied.diagnostics;
                HostReuseData::IgnoreReport(applied.report)
            }
            HostReuseMode::FileCountsAndIgnoreReport => {
                let file_counts = file_counts_from_db(&output.db);
                let applied = apply_ignores(&output.db, diagnostics, &loaded.config.ignores);
                diagnostics = applied.diagnostics;
                HostReuseData::FileCountsAndIgnoreReport {
                    file_counts,
                    ignore_report: applied.report,
                }
            }
        };
        diagnostics = apply_report_filters(diagnostics, args.only_rule.as_deref());
        Some(data)
    } else {
        if run.apply_ignore_comments {
            diagnostics =
                apply_ignores_diagnostics(&output.db, diagnostics, &loaded.config.ignores);
        }
        diagnostics = apply_report_filters(diagnostics, args.only_rule.as_deref());
        None
    };
    if run.reuse_request.is_some() {
        tracing::debug!(
            target: "polint::thin_host",
            reused = reuse.is_some(),
            "thin-SDK host reuse decision"
        );
    }

    Ok(LocalRuleHostOutput {
        diagnostics,
        run_summary,
        reuse,
    })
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
    #[cfg(test)]
    fn write_streaming(
        header: &SnapshotHeader,
        db: &AnalysisDb,
        selection: SnapshotFactSelection,
    ) -> Result<Self> {
        let source_plan = selection.source_plan(db);
        Self::write_streaming_with_plan(header, db, selection, &source_plan)
    }

    fn write_streaming_with_plan(
        header: &SnapshotHeader,
        db: &AnalysisDb,
        selection: SnapshotFactSelection,
        source_plan: &SnapshotSourcePlan<'_>,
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
            write_snapshot_to_writer_with_plan(&mut writer, header, db, selection, source_plan)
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

        Self::write_temp_file_with_plan(header, db, selection, source_plan)
    }

    /// Writes the snapshot to a private file under `std::env::temp_dir()`,
    /// the path taken where no anonymous memory file is available.
    #[cfg(test)]
    fn write_temp_file(
        header: &SnapshotHeader,
        db: &AnalysisDb,
        selection: SnapshotFactSelection,
    ) -> Result<Self> {
        let source_plan = selection.source_plan(db);
        Self::write_temp_file_with_plan(header, db, selection, &source_plan)
    }

    fn write_temp_file_with_plan(
        header: &SnapshotHeader,
        db: &AnalysisDb,
        selection: SnapshotFactSelection,
        source_plan: &SnapshotSourcePlan<'_>,
    ) -> Result<Self> {
        let dir = std::env::temp_dir();
        let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!("polint-snap-{}-{seq}.bin", std::process::id());
        let path = dir.join(name);
        let file = open_private_file(&path)
            .with_context(|| format!("failed to create snapshot {}", path.display()))?;
        let guard = Self::TempFile { path };
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        write_snapshot_to_writer_with_plan(&mut writer, header, db, selection, source_plan)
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
    use super::SnapshotTempFile;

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
