use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::go::lifecycle::{self, GoAnalysisConfig};
use crate::go::process_runner::GoProcessError;
use crate::go::semantic::budget::semantic_timeout;
use crate::go::semantic::cache_key::go_semantic_sidecar_cache_key;
use crate::go::semantic::diagnostics::GO_SIDECAR_TIMEOUT;
use crate::go::semantic::process::{
    GoSemanticProcessError, command_for_frontend, frontend_digest, local_go_toolchain_version,
    resolve_go_semantic_frontend,
};
use crate::go::semantic::protocol::{GoSemanticOutput, GoSemanticProtocolError, decode_ndjson};
use crate::subprocess::{
    SidecarOutputFamily, prepare_staged_output, publish_staged_output, read_cached,
};

#[derive(Debug)]
pub enum GoSemanticClientError {
    Process(GoSemanticProcessError),
    Protocol(GoSemanticProtocolError),
}

impl std::fmt::Display for GoSemanticClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Process(error) => write!(f, "{error}"),
            Self::Protocol(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for GoSemanticClientError {}

impl From<GoSemanticProcessError> for GoSemanticClientError {
    fn from(error: GoSemanticProcessError) -> Self {
        Self::Process(error)
    }
}

impl From<GoSemanticProtocolError> for GoSemanticClientError {
    fn from(error: GoSemanticProtocolError) -> Self {
        Self::Protocol(error)
    }
}

#[derive(Debug, Clone)]
pub struct GoSemanticClient {
    root: PathBuf,
    timeout: Duration,
}

#[derive(Debug)]
pub struct GoSemanticClientRun {
    pub output: GoSemanticOutput,
    pub frontend_digest: String,
}

impl GoSemanticClient {
    /// Builds a client whose budget is resolved from `config`, the
    /// `POLINT_GO_SEMANTIC_TIMEOUT_MS` environment override, and the shared Go
    /// subprocess default, in that precedence order.
    pub fn new(root: PathBuf, config: &GoAnalysisConfig) -> Self {
        Self {
            root,
            timeout: semantic_timeout(config.semantic_timeout_ms),
        }
    }

    #[cfg(test)]
    pub fn with_timeout(root: PathBuf, timeout: Duration) -> Self {
        Self { root, timeout }
    }

    pub fn run(
        &self,
        config: &GoAnalysisConfig,
    ) -> Result<GoSemanticClientRun, GoSemanticClientError> {
        let frontend = resolve_go_semantic_frontend()?;
        let digest = frontend_digest(&frontend)?;
        let mut command = command_for_frontend(&frontend, &self.root, config.offline)?;
        let request_files = RequestFiles::write(config)?;
        append_request_args(&mut command, &self.root, config, &request_files);
        let stdout = tempfile::tempfile().map_err(|error| {
            GoSemanticClientError::Process(GoSemanticProcessError::CommandFailed(format!(
                "could not create the go semantic frontend output file: {error}"
            )))
        })?;
        let mut reader = stdout.try_clone().map_err(|error| {
            GoSemanticClientError::Process(GoSemanticProcessError::CommandFailed(format!(
                "could not reopen the go semantic frontend output file: {error}"
            )))
        })?;
        run_with_timeout_to_file(command, self.timeout, stdout)?;
        tracing::debug!(
            target: "polint::kernel::stage",
            provider = "polint.go.semantic",
            timeout_ms = self.timeout.as_millis() as u64,
            "go semantic sidecar returned"
        );
        let bytes = read_from_start(&mut reader)?;
        let output = decode_ndjson(&bytes).map_err(GoSemanticClientError::from)?;
        Ok(GoSemanticClientRun {
            output,
            frontend_digest: digest,
        })
    }

    pub fn run_cached(
        &self,
        config: &GoAnalysisConfig,
        cache_dir: &Path,
        upstream_digest: &str,
    ) -> Result<GoSemanticClientRun, GoSemanticClientError> {
        let frontend = resolve_go_semantic_frontend()?;
        let digest = frontend_digest(&frontend)?;
        let go_version = local_go_toolchain_version().unwrap_or_default();
        let cache_key =
            go_semantic_sidecar_cache_key(&digest, &go_version, upstream_digest, config);

        run_cached_with_invoker(cache_dir, &cache_key, digest, |writer| {
            let mut command = command_for_frontend(&frontend, &self.root, config.offline)?;
            let request_files = RequestFiles::write(config)?;
            append_request_args(&mut command, &self.root, config, &request_files);
            run_with_timeout_to_file(command, self.timeout, writer)?;
            tracing::debug!(
                target: "polint::kernel::stage",
                provider = "polint.go.semantic",
                timeout_ms = self.timeout.as_millis() as u64,
                "go semantic sidecar returned"
            );
            Ok(())
        })
    }
}

fn run_cached_with_invoker<F>(
    cache_dir: &Path,
    cache_key: &str,
    frontend_digest: String,
    invoke: F,
) -> Result<GoSemanticClientRun, GoSemanticClientError>
where
    F: FnOnce(std::fs::File) -> Result<(), GoSemanticClientError>,
{
    if let Some(output) = read_cached(
        cache_dir,
        SidecarOutputFamily::GoSemantic,
        cache_key,
        decode_ndjson,
    ) {
        tracing::info!(
            target: "polint::kernel::stage",
            provider = "polint.go.semantic",
            "sidecar cache hit"
        );
        return Ok(GoSemanticClientRun {
            output,
            frontend_digest,
        });
    }

    // The sidecar writes straight into a staged file inside the Go cache
    // family directory, which only becomes a finalized entry after the run
    // succeeds and decodes: a failed or truncated run never publishes an entry
    // or evicts existing valid entries.
    let mut staged =
        prepare_staged_output(cache_dir, SidecarOutputFamily::GoSemantic).map_err(|error| {
            GoSemanticClientError::Process(GoSemanticProcessError::CommandFailed(format!(
                "could not create the go semantic frontend output file: {error}"
            )))
        })?;
    let writer = staged.reopen_writer().map_err(|error| {
        GoSemanticClientError::Process(GoSemanticProcessError::CommandFailed(format!(
            "could not reopen the go semantic frontend output file: {error}"
        )))
    })?;
    invoke(writer)?;

    let bytes = staged.read_all().map_err(|error| {
        GoSemanticClientError::Process(GoSemanticProcessError::CommandFailed(format!(
            "could not read the go semantic frontend output: {error}"
        )))
    })?;
    let output = decode_ndjson(&bytes).map_err(GoSemanticClientError::from)?;
    publish_staged_output(cache_key, staged);
    Ok(GoSemanticClientRun {
        output,
        frontend_digest,
    })
}

/// Reads a file the sidecar wrote through another handle, from its start.
fn read_from_start(file: &mut std::fs::File) -> Result<Vec<u8>, GoSemanticClientError> {
    use std::io::{Read, Seek, SeekFrom};
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))
        .and_then(|_| file.read_to_end(&mut bytes))
        .map_err(|error| {
            GoSemanticClientError::Process(GoSemanticProcessError::CommandFailed(format!(
                "could not read the go semantic frontend output: {error}"
            )))
        })?;
    Ok(bytes)
}

/// The identity of the sidecar run `config` describes over sources whose Go
/// syntax has `upstream_digest`: the key its output is cached under, which
/// changes with the frontend, the Go toolchain, the lifecycle configuration
/// and the sources.
pub(crate) fn sidecar_run_identity(
    config: &GoAnalysisConfig,
    upstream_digest: &str,
) -> Option<String> {
    let frontend = resolve_go_semantic_frontend().ok()?;
    let digest = frontend_digest(&frontend).ok()?;
    let go_version = local_go_toolchain_version().unwrap_or_default();
    Some(go_semantic_sidecar_cache_key(
        &digest,
        &go_version,
        upstream_digest,
        config,
    ))
}

/// Writes the discovered-file list for `--scope-files`.
///
/// The returned handle must outlive the sidecar process: dropping it deletes the file
/// the child is about to read.
///
/// A failure here is not a correctness problem — without the list the sidecar emits
/// the rows it always emitted and the kernel drops the out-of-scope ones on receipt —
/// but it silently restores the old cost, so say so rather than degrade quietly.
fn write_scope_file(config: &GoAnalysisConfig) -> Option<tempfile::NamedTempFile> {
    if config.scope_files.is_empty() {
        return None;
    }
    match write_scope_file_inner(config) {
        Ok(file) => Some(file),
        Err(error) => {
            tracing::warn!(
                target: "polint::kernel::stage",
                provider = "polint.go.semantic",
                %error,
                "could not write the sidecar scope list; the sidecar will emit every row"
            );
            None
        }
    }
}

fn write_scope_file_inner(config: &GoAnalysisConfig) -> std::io::Result<tempfile::NamedTempFile> {
    use std::io::Write;
    let mut file = tempfile::Builder::new()
        .prefix("polint-go-scope-")
        .suffix(".txt")
        .tempfile()?;
    for path in &config.scope_files {
        writeln!(file, "{path}")?;
    }
    file.flush()?;
    Ok(file)
}

/// The temporary files a sidecar run reads its inputs from. They must outlive
/// the process: dropping one deletes a file the child is about to read.
struct RequestFiles {
    scope: Option<tempfile::NamedTempFile>,
    route_models: Option<tempfile::NamedTempFile>,
}

impl RequestFiles {
    fn write(config: &GoAnalysisConfig) -> Result<Self, GoSemanticClientError> {
        Ok(Self {
            scope: write_scope_file(config),
            route_models: write_route_models_file(config)?,
        })
    }
}

/// Writes the repository's route models for `--route-models`. Unlike the scope
/// list, the models change what the sidecar emits, so a file that cannot be
/// written fails the run instead of silently dropping them.
fn write_route_models_file(
    config: &GoAnalysisConfig,
) -> Result<Option<tempfile::NamedTempFile>, GoSemanticClientError> {
    let Some(models) = config.route_models.as_deref() else {
        return Ok(None);
    };
    let write = || -> std::io::Result<tempfile::NamedTempFile> {
        use std::io::Write;
        let mut file = tempfile::Builder::new()
            .prefix("polint-go-route-models-")
            .suffix(".json")
            .tempfile()?;
        file.write_all(models.as_bytes())?;
        file.flush()?;
        Ok(file)
    };
    write().map(Some).map_err(|error| {
        GoSemanticClientError::Process(GoSemanticProcessError::CommandFailed(format!(
            "could not write the route models for the go semantic frontend: {error}"
        )))
    })
}

fn append_request_args(
    command: &mut std::process::Command,
    root: &Path,
    config: &GoAnalysisConfig,
    files: &RequestFiles,
) {
    command
        .arg("semantic")
        .arg("--root")
        .arg(root.as_os_str())
        .arg("--module-roots")
        .arg(config.module_roots.join(","))
        .arg("--patterns")
        .arg(config.package_patterns.join(","))
        .arg("--tests")
        .arg(config.semantic_include_tests.to_string())
        .arg("--build-tags")
        .arg(config.build_tags.join(","));
    if config.semantic_call_graph {
        command.arg("--call-graph");
    }
    if config.semantic_dataflow {
        command.arg("--dataflow");
    }
    if config.semantic_routes {
        command.arg("--routes");
        if let Some(models) = &files.route_models {
            command.arg("--route-models").arg(models.path());
        }
    }
    if config.emit_rta_edges {
        command.arg("--rta-edges");
    }
    if let Some(scope_file) = &files.scope {
        command.arg("--scope-files").arg(scope_file.path());
    }
    command.arg("--ndjson");
    lifecycle::apply_go_offline_env(command, config.offline);
    apply_sidecar_memory_limit(command);
}

/// Name of the Go runtime's soft memory limit variable.
const GO_MEMORY_LIMIT_ENV: &str = "GOMEMLIMIT";

/// Starts the sidecar with a soft memory limit of a quarter of the memory
/// available to polint, and at most [`SIDECAR_MEMORY_LIMIT_CEILING`], unless
/// polint's own environment already sets one, which the sidecar then inherits
/// unchanged.
///
/// Without a limit the sidecar's collector paces itself on heap growth alone,
/// and the kernel's memory ceiling cannot see the child: it samples polint's own
/// resident set. The limit is soft, so it only makes the collector work harder
/// near it; it never changes what the sidecar emits.
fn apply_sidecar_memory_limit(command: &mut std::process::Command) {
    if std::env::var_os(GO_MEMORY_LIMIT_ENV).is_some() {
        return;
    }
    if let Some(limit) =
        sidecar_memory_limit_bytes(crate::analysis_kernel::resource::available_memory_bytes())
    {
        command.env(GO_MEMORY_LIMIT_ENV, limit.to_string());
    }
}

/// The ceiling on the sidecar's soft memory limit.
///
/// Paced on heap growth alone, the collector lets the heap reach about twice
/// what is live before it runs, and the sidecar runs while polint lowers the
/// same sources, so on a large machine that headroom is mostly garbage held at
/// the moment the two processes together peak. On a module of about four
/// hundred packages the sidecar's live heap is 1.3 to 1.6 GB: under a 2 GiB
/// limit its resident set peaks near 2 GB instead of 2.6 GB at no measurable
/// cost in CPU, and a larger module whose live heap exceeds the limit only
/// makes the collector run more often.
const SIDECAR_MEMORY_LIMIT_CEILING: u64 = 2 * 1024 * 1024 * 1024;

fn sidecar_memory_limit_bytes(available: Option<u64>) -> Option<u64> {
    available
        .map(|bytes| (bytes / 4).min(SIDECAR_MEMORY_LIMIT_CEILING))
        .filter(|limit| *limit > 0)
}

/// Runs the sidecar with its standard output written to `stdout_file`.
///
/// The sidecar's NDJSON runs to hundreds of megabytes on a large module, and
/// the run that produced it is persisted anyway. Collecting it through a pipe
/// would hold all of it in this process while the sidecar, at its own memory
/// peak, is still running; writing it to the file it is persisted in keeps the
/// two peaks apart.
fn run_with_timeout_to_file(
    command: std::process::Command,
    timeout: Duration,
    stdout_file: std::fs::File,
) -> Result<(), GoSemanticProcessError> {
    let output = crate::go::process_runner::run_bounded_to_file(
        command,
        timeout,
        "go semantic frontend",
        stdout_file,
    )
    .map_err(process_error)?;
    check_status(&output)
}

fn process_error(error: GoProcessError) -> GoSemanticProcessError {
    match error {
        GoProcessError::Unavailable(reason) => GoSemanticProcessError::CommandUnavailable(reason),
        GoProcessError::Failed(reason) => GoSemanticProcessError::CommandFailed(reason),
        GoProcessError::Timeout(reason) => {
            GoSemanticProcessError::Timeout(format!("{GO_SIDECAR_TIMEOUT}: {reason}"))
        }
    }
}

#[cfg(test)]
fn run_with_timeout(
    command: std::process::Command,
    timeout: Duration,
    root: &Path,
) -> Result<Vec<u8>, GoSemanticProcessError> {
    let _ = root;
    let output = crate::go::process_runner::run_bounded(command, timeout, "go semantic frontend")
        .map_err(process_error)?;
    check_status(&output)?;
    Ok(output.stdout)
}

fn check_status(
    output: &crate::go::process_runner::SubprocessOutput,
) -> Result<(), GoSemanticProcessError> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let reason = if stderr.is_empty() {
            format!("go semantic frontend exited with status {}.", output.status)
        } else {
            format!(
                "go semantic frontend exited with status {}: {stderr}",
                output.status
            )
        };
        return Err(GoSemanticProcessError::CommandFailed(reason));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    static FAKE_STDOUT_FILE_COUNTER: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn sidecar_memory_limit_is_a_quarter_of_available_memory_up_to_its_ceiling() {
        assert_eq!(
            sidecar_memory_limit_bytes(Some(4 * 1024 * 1024 * 1024)),
            Some(1024 * 1024 * 1024)
        );
        assert_eq!(
            sidecar_memory_limit_bytes(Some(22 * 1024 * 1024 * 1024)),
            Some(SIDECAR_MEMORY_LIMIT_CEILING)
        );
        assert_eq!(sidecar_memory_limit_bytes(Some(3)), None);
        assert_eq!(sidecar_memory_limit_bytes(None), None);
    }

    #[test]
    fn sidecar_command_carries_a_memory_limit_unless_the_environment_sets_one() {
        let config = crate::go::lifecycle::GoAnalysisConfig::from_settings_files(
            Path::new("/repo"),
            &std::collections::BTreeMap::new(),
            &[],
        )
        .expect("default lifecycle");
        let mut command = std::process::Command::new("true");
        let files = RequestFiles {
            scope: None,
            route_models: None,
        };
        append_request_args(&mut command, Path::new("/repo"), &config, &files);
        let limit = command
            .get_envs()
            .find(|(key, _)| *key == GO_MEMORY_LIMIT_ENV)
            .and_then(|(_, value)| value.map(|value| value.to_os_string()));
        if std::env::var_os(GO_MEMORY_LIMIT_ENV).is_some()
            || crate::analysis_kernel::resource::available_memory_bytes().is_none()
        {
            assert_eq!(limit, None);
        } else {
            let limit = limit.expect("the sidecar is started with GOMEMLIMIT");
            let bytes = limit
                .to_str()
                .and_then(|text| text.parse::<u64>().ok())
                .expect("GOMEMLIMIT is a byte count");
            assert!(bytes > 0);
        }
    }

    #[test]
    fn timeout_error_uses_go_sidecar_timeout_category() {
        let command = if cfg!(windows) {
            let mut command = std::process::Command::new("cmd");
            command.args(["/C", "ping -n 3 127.0.0.1 > nul"]);
            command
        } else {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "sleep 2"]);
            command
        };
        let err = run_with_timeout(command, Duration::from_millis(1), Path::new(".")).unwrap_err();
        assert!(err.to_string().contains("GoSidecarTimeout"));
    }

    #[test]
    fn command_failure_captures_stderr() {
        let command = if cfg!(windows) {
            let mut command = std::process::Command::new("cmd");
            command.args(["/C", "echo semantic boom 1>&2 && exit /B 7"]);
            command
        } else {
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "echo semantic boom >&2; exit 7"]);
            command
        };
        let err = run_with_timeout(command, Duration::from_secs(5), Path::new(".")).unwrap_err();
        assert!(err.to_string().contains("semantic boom"));
    }

    #[test]
    fn schema_mismatch_from_fake_sidecar_is_typed_protocol_error() {
        let command = fake_stdout_command("{\"schema\":\"wrong\",\"kind\":\"session_begin\"}\n");
        let stdout = run_with_timeout(command, Duration::from_secs(5), Path::new("."))
            .expect("fake sidecar exits");
        let err = decode_ndjson(&stdout).unwrap_err();
        assert!(matches!(err, GoSemanticProtocolError::UnsupportedSchema(_)));
    }

    #[test]
    fn missing_terminator_from_fake_sidecar_is_typed_protocol_error() {
        let command = fake_stdout_command(
            "{\"schema\":\"polint-go-semantic-4\",\"kind\":\"session_begin\"}\n",
        );
        let stdout = run_with_timeout(command, Duration::from_secs(5), Path::new("."))
            .expect("fake sidecar exits");
        let err = decode_ndjson(&stdout).unwrap_err();
        assert_eq!(err, GoSemanticProtocolError::MissingEnd);
    }

    #[test]
    fn no_surviving_go_frontend_process_after_timeout() {
        let command = if cfg!(windows) {
            let mut command = std::process::Command::new("cmd");
            command.args(["/C", "ping -n 10 127.0.0.1 > nul"]);
            command
        } else {
            let mut command = std::process::Command::new("sleep");
            command.arg("10");
            command
        };
        let started = Instant::now();
        let err = run_with_timeout(command, Duration::from_millis(1), Path::new(".")).unwrap_err();
        assert!(err.to_string().contains("GoSidecarTimeout"));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "timeout cleanup should not wait for the fake frontend to finish naturally"
        );
    }

    #[cfg(unix)]
    #[test]
    fn timeout_terminates_descendant_processes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pid_file = temp.path().join("sleep.pid");
        let mut command = std::process::Command::new("sh");
        command.arg("-c").arg(format!(
            "sleep 10 & echo $! > {}; wait",
            shell_quote(pid_file.to_string_lossy().as_ref())
        ));

        let err = run_with_timeout(command, Duration::from_millis(25), Path::new(".")).unwrap_err();

        assert!(err.to_string().contains("GoSidecarTimeout"));
        if let Ok(pid) = std::fs::read_to_string(pid_file)
            && let Ok(pid) = pid.trim().parse::<i32>()
        {
            assert_process_exits(pid);
        }
    }

    #[cfg(unix)]
    #[test]
    fn large_stdout_is_drained_while_child_runs() {
        let mut command = std::process::Command::new("sh");
        command.arg("-c").arg(
            "i=0; while [ $i -lt 5000 ]; do printf 0123456789abcdef0123456789abcdef; i=$((i + 1)); done",
        );

        let stdout = run_with_timeout(command, Duration::from_secs(2), Path::new("."))
            .expect("large stdout exits");

        assert_eq!(stdout.len(), 160_000);
    }

    fn fake_stdout_command(stdout: &str) -> std::process::Command {
        let path = std::env::temp_dir().join(format!(
            "polint-fake-sidecar-{}-{}.ndjson",
            std::process::id(),
            FAKE_STDOUT_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, stdout).expect("write fake sidecar stdout fixture");
        if cfg!(windows) {
            let mut command = std::process::Command::new("cmd");
            command.arg("/C").arg("type").arg(path);
            command
        } else {
            let mut command = std::process::Command::new("cat");
            command.arg(path);
            command
        }
    }

    #[cfg(unix)]
    fn shell_quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    #[cfg(unix)]
    fn assert_process_exits(pid: i32) {
        for _ in 0..20 {
            if !process_exists(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = std::process::Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        panic!("descendant process {pid} was still running after Go semantic timeout");
    }

    #[cfg(unix)]
    fn process_exists(pid: i32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn valid_go_ndjson(package_id: &str) -> String {
        format!(
            "{{\"schema\":\"polint-go-semantic-4\",\"kind\":\"session_begin\"}}\n\
             {{\"schema\":\"polint-go-semantic-4\",\"kind\":\"package\",\"package_id\":\"{package_id}\"}}\n\
             {{\"schema\":\"polint-go-semantic-4\",\"kind\":\"session_end\"}}\n"
        )
    }

    fn go_cache_entries(cache_dir: &Path) -> Vec<String> {
        let mut names = std::fs::read_dir(SidecarOutputFamily::GoSemantic.family_dir(cache_dir))
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| entry.file_name().into_string().ok())
                    .filter(|name| name.ends_with(".ndjson"))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn run_cached_retains_two_go_entries_and_hits_without_reinvoking() {
        use std::io::Write;

        let temp = tempfile::tempdir().expect("tempdir");
        let keys = ["1111111111111111", "2222222222222222", "3333333333333333"];

        for (index, key) in keys.iter().enumerate() {
            let payload = valid_go_ndjson(&format!("pkg-{index}"));
            let run = run_cached_with_invoker(temp.path(), key, "digest".to_string(), |mut out| {
                out.write_all(payload.as_bytes()).expect("write payload");
                Ok(())
            })
            .expect("valid Go sidecar run");
            assert_eq!(run.output.rows.len(), 1);
        }

        assert_eq!(
            go_cache_entries(temp.path()),
            vec![format!("{}.ndjson", keys[1]), format!("{}.ndjson", keys[2]),]
        );

        let mut invoked = false;
        let hit = run_cached_with_invoker(temp.path(), keys[2], "digest".to_string(), |_| {
            invoked = true;
            Ok(())
        })
        .expect("cached hit");
        assert!(!invoked, "cache hit must not reinvoke the Go sidecar");
        assert_eq!(hit.output.rows.len(), 1);
    }

    #[test]
    fn run_cached_failed_or_truncated_go_run_does_not_publish_or_evict_valid_entries() {
        use std::io::Write;

        let temp = tempfile::tempdir().expect("tempdir");
        let k1 = "aaaaaaaaaaaaaaaa";
        let k2 = "bbbbbbbbbbbbbbbb";
        let k3 = "cccccccccccccccc";

        for (key, pkg) in [(k1, "pkg-a"), (k2, "pkg-b")] {
            let payload = valid_go_ndjson(pkg);
            run_cached_with_invoker(temp.path(), key, "digest".to_string(), |mut out| {
                out.write_all(payload.as_bytes()).expect("write payload");
                Ok(())
            })
            .expect("seed valid entry");
        }

        // Failed invocation must not publish or evict.
        let failed = run_cached_with_invoker(temp.path(), k3, "digest".to_string(), |mut out| {
            out.write_all(b"partial output").expect("write partial");
            Err(GoSemanticClientError::Process(
                GoSemanticProcessError::CommandFailed("sidecar boom".to_string()),
            ))
        });
        assert!(matches!(failed, Err(GoSemanticClientError::Process(_))));

        // Truncated output missing session_end must fail decode and not publish or evict.
        let truncated =
            run_cached_with_invoker(temp.path(), k3, "digest".to_string(), |mut out| {
                out.write_all(
                    b"{\"schema\":\"polint-go-semantic-4\",\"kind\":\"session_begin\"}\n",
                )
                .expect("write truncated");
                Ok(())
            });
        assert!(matches!(
            truncated,
            Err(GoSemanticClientError::Protocol(
                GoSemanticProtocolError::MissingEnd
            ))
        ));

        assert_eq!(
            go_cache_entries(temp.path()),
            vec![format!("{k1}.ndjson"), format!("{k2}.ndjson")]
        );
        let leftovers = std::fs::read_dir(SidecarOutputFamily::GoSemantic.family_dir(temp.path()))
            .expect("read go dir")
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.ends_with(".part"))
            .collect::<Vec<_>>();
        assert!(
            leftovers.is_empty(),
            "expected no leftover staged files, found {}",
            leftovers.len()
        );
    }

    #[test]
    fn run_cached_falls_back_to_system_temp_file_when_cache_dir_is_unwritable_or_untrusted() {
        use std::io::Write;

        let temp = tempfile::tempdir().expect("tempdir");
        let blocked_cache = temp.path().join("blocked");
        std::fs::create_dir_all(&blocked_cache).expect("create blocked cache root");
        // A regular file at `go` prevents creating the Go family directory on
        // every platform; the client must still succeed via system temp fallback.
        std::fs::write(blocked_cache.join("go"), b"not a directory").expect("block go dir");

        let payload = valid_go_ndjson("pkg-fallback");
        let run = run_cached_with_invoker(
            &blocked_cache,
            "4444444444444444",
            "digest".to_string(),
            |mut out| {
                out.write_all(payload.as_bytes()).expect("write payload");
                Ok(())
            },
        )
        .expect("fallback run succeeds");
        assert_eq!(run.output.rows.len(), 1);
        assert_eq!(
            std::fs::read(blocked_cache.join("go")).expect("blocker untouched"),
            b"not a directory"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let outside = temp.path().join("outside-go");
            std::fs::create_dir_all(&outside).expect("create outside dir");
            let symlinked_cache = temp.path().join("symlinked");
            std::fs::create_dir_all(&symlinked_cache).expect("create symlinked cache root");
            symlink(&outside, symlinked_cache.join("go")).expect("symlink go family dir");

            let run = run_cached_with_invoker(
                &symlinked_cache,
                "5555555555555555",
                "digest".to_string(),
                |mut out| {
                    out.write_all(payload.as_bytes()).expect("write payload");
                    Ok(())
                },
            )
            .expect("symlinked cache falls back cleanly");
            assert_eq!(run.output.rows.len(), 1);
            assert!(
                std::fs::read_dir(&outside)
                    .expect("read outside")
                    .next()
                    .is_none(),
                "fallback must never publish into a symlinked family directory"
            );
        }
    }

    #[test]
    fn run_cached_go_family_does_not_evict_ts_entries() {
        use std::io::Write;

        let temp = tempfile::tempdir().expect("tempdir");
        let ts_key = "1111111111111111";
        crate::subprocess::publish_bytes(
            temp.path(),
            SidecarOutputFamily::TsTypes,
            ts_key,
            b"{\"schema\":\"polint-ts-types-1\",\"kind\":\"session_begin\"}\n\
              {\"schema\":\"polint-ts-types-1\",\"kind\":\"session_end\"}\n",
        );

        for key in ["1111111111111111", "2222222222222222", "3333333333333333"] {
            let payload = valid_go_ndjson(key);
            run_cached_with_invoker(temp.path(), key, "digest".to_string(), |mut out| {
                out.write_all(payload.as_bytes()).expect("write payload");
                Ok(())
            })
            .expect("publish go entry");
        }

        assert!(
            SidecarOutputFamily::TsTypes
                .family_dir(temp.path())
                .join(format!("{ts_key}.ndjson"))
                .is_file(),
            "Go sidecar eviction must leave TS sidecar entries untouched"
        );
    }
}
