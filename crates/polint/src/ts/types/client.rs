use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::subprocess::{
    SidecarOutputFamily, SubprocessError, publish_bytes, read_cached, run_bounded,
};
use crate::ts::types::cache_key::ts_types_sidecar_cache_key;
use crate::ts::types::diagnostics::TsTypesDiagnosticCategory;
use crate::ts::types::lifecycle::TsTypesConfig;
use crate::ts::types::process::{
    ResolvedTypeScript, TsTypesProcessError, node_command, resolve_sidecar_script,
    resolve_typescript, sidecar_digest, ts_types_timeout,
};
use crate::ts::types::protocol::{TsTypesOutput, TsTypesProtocolError, decode_ndjson};

#[derive(Debug)]
pub(crate) enum TsTypesClientError {
    Process(TsTypesProcessError),
    Protocol(TsTypesProtocolError),
}

impl std::fmt::Display for TsTypesClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Process(error) => write!(f, "{error}"),
            Self::Protocol(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for TsTypesClientError {}

impl From<TsTypesProcessError> for TsTypesClientError {
    fn from(error: TsTypesProcessError) -> Self {
        Self::Process(error)
    }
}

impl From<TsTypesProtocolError> for TsTypesClientError {
    fn from(error: TsTypesProtocolError) -> Self {
        Self::Protocol(error)
    }
}

#[derive(Debug)]
pub(crate) struct TsTypesClientRun {
    pub(crate) output: TsTypesOutput,
    pub(crate) sidecar_digest: String,
    pub(crate) typescript: ResolvedTypeScript,
}

#[derive(Debug, Clone)]
pub(crate) struct TsTypesClient {
    root: PathBuf,
    timeout: Duration,
}

impl TsTypesClient {
    pub(crate) fn new(root: PathBuf, config: &TsTypesConfig) -> Self {
        Self {
            root,
            timeout: ts_types_timeout(config.timeout_ms),
        }
    }

    pub(crate) fn run(
        &self,
        config: &TsTypesConfig,
    ) -> Result<TsTypesClientRun, TsTypesClientError> {
        let prepared = self.prepare(config)?;
        let stdout = self.invoke(config, &prepared)?;
        Ok(TsTypesClientRun {
            output: decode_ndjson(&stdout).map_err(TsTypesClientError::from)?,
            sidecar_digest: prepared.digest,
            typescript: prepared.typescript,
        })
    }

    /// Runs the sidecar, reusing stored output whose inputs are identical.
    ///
    /// The cached artifact is the raw NDJSON, not the lowered facts: replaying
    /// the wire keeps the decode, validation and lowering on the warm path, so
    /// a cache hit cannot skip a check a cold run would make.
    pub(crate) fn run_cached(
        &self,
        config: &TsTypesConfig,
        cache_dir: &Path,
        upstream_digest: &str,
    ) -> Result<TsTypesClientRun, TsTypesClientError> {
        let prepared = self.prepare(config)?;
        let cache_key = ts_types_sidecar_cache_key(
            &prepared.digest,
            &prepared.typescript.version,
            upstream_digest,
            config,
        );
        let sidecar_digest = prepared.digest.clone();
        let typescript = prepared.typescript.clone();

        run_cached_with_invoker(cache_dir, &cache_key, sidecar_digest, typescript, || {
            self.invoke(config, &prepared)
        })
    }

    fn prepare(&self, config: &TsTypesConfig) -> Result<PreparedRun, TsTypesProcessError> {
        let project_directories = config
            .projects
            .iter()
            .filter_map(|project| {
                self.root
                    .join(project)
                    .parent()
                    .map(std::path::Path::to_path_buf)
            })
            .collect::<Vec<_>>();
        let typescript = resolve_typescript(
            &self.root,
            config.typescript_path.as_deref(),
            &project_directories,
        )?;
        let script = resolve_sidecar_script()?;
        let digest = sidecar_digest(&script, &typescript)?;
        Ok(PreparedRun {
            script,
            typescript,
            digest,
        })
    }

    fn invoke(
        &self,
        config: &TsTypesConfig,
        prepared: &PreparedRun,
    ) -> Result<Vec<u8>, TsTypesProcessError> {
        let mut command = node_command(&self.root, &prepared.script);
        let scope_file = write_scope_file(config);
        command
            .arg("--root")
            .arg(self.root.as_os_str())
            .arg("--projects")
            .arg(config.projects.join(","))
            .arg("--typescript")
            .arg(prepared.typescript.directory.as_os_str());
        if let Some(scope_file) = scope_file.as_ref() {
            command.arg("--scope-files").arg(scope_file.path());
        }
        command.arg("--ndjson");

        let output = run_bounded(
            command,
            self.timeout,
            "TypeScript type sidecar",
            TsTypesDiagnosticCategory::Timeout.as_str(),
        )
        .map_err(|error| match error {
            SubprocessError::Unavailable(reason) => TsTypesProcessError::SetupMissing(format!(
                "{reason} Node is required for type-directed TypeScript analysis."
            )),
            SubprocessError::Failed(reason) => TsTypesProcessError::CommandFailed(reason),
            SubprocessError::Timeout(reason) => TsTypesProcessError::Timeout(reason),
        })?;
        tracing::debug!(
            target: "polint::kernel::stage",
            provider = "polint.ts.types",
            timeout_ms = self.timeout.as_millis() as u64,
            typescript_version = prepared.typescript.version.as_str(),
            typescript_source = prepared.typescript.source.as_str(),
            "ts type sidecar returned"
        );
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let reason = if stderr.is_empty() {
                format!(
                    "TypeScript type sidecar exited with status {}.",
                    output.status
                )
            } else {
                format!(
                    "TypeScript type sidecar exited with status {}: {stderr}",
                    output.status
                )
            };
            return Err(TsTypesProcessError::CommandFailed(reason));
        }
        Ok(output.stdout)
    }
}

struct PreparedRun {
    script: PathBuf,
    typescript: ResolvedTypeScript,
    digest: String,
}

fn run_cached_with_invoker<F>(
    cache_dir: &Path,
    cache_key: &str,
    sidecar_digest: String,
    typescript: ResolvedTypeScript,
    invoke: F,
) -> Result<TsTypesClientRun, TsTypesClientError>
where
    F: FnOnce() -> Result<Vec<u8>, TsTypesProcessError>,
{
    if let Some(output) = read_cached(
        cache_dir,
        SidecarOutputFamily::TsTypes,
        cache_key,
        decode_ndjson,
    ) {
        tracing::info!(
            target: "polint::kernel::stage",
            provider = "polint.ts.types",
            "sidecar cache hit"
        );
        return Ok(TsTypesClientRun {
            output,
            sidecar_digest,
            typescript,
        });
    }

    let stdout = invoke()?;
    // Decode and validate before atomically publishing so truncated or corrupt
    // sidecar output never lands in the cache or evicts valid entries.
    let output = decode_ndjson(&stdout).map_err(TsTypesClientError::from)?;
    publish_bytes(cache_dir, SidecarOutputFamily::TsTypes, cache_key, &stdout);

    Ok(TsTypesClientRun {
        output,
        sidecar_digest,
        typescript,
    })
}

/// Writes the discovered-file list for `--scope-files`.
///
/// The returned handle must outlive the sidecar process: dropping it deletes
/// the file the child is about to read.
///
/// A failure here is not a correctness problem — without the list the sidecar
/// emits every row it can and the kernel drops the out-of-scope ones on
/// receipt — but it silently restores the old cost, so say so rather than
/// degrade quietly.
fn write_scope_file(config: &TsTypesConfig) -> Option<tempfile::NamedTempFile> {
    if config.scope_files.is_empty() {
        return None;
    }
    match write_scope_file_inner(config) {
        Ok(file) => Some(file),
        Err(error) => {
            tracing::warn!(
                target: "polint::kernel::stage",
                provider = "polint.ts.types",
                %error,
                "could not write the sidecar scope list; the sidecar will emit every row"
            );
            None
        }
    }
}

fn write_scope_file_inner(config: &TsTypesConfig) -> std::io::Result<tempfile::NamedTempFile> {
    use std::io::Write;
    let mut file = tempfile::Builder::new()
        .prefix("polint-ts-types-scope-")
        .suffix(".txt")
        .tempfile()?;
    for path in &config.scope_files {
        writeln!(file, "{path}")?;
    }
    file.flush()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> TsTypesConfig {
        TsTypesConfig {
            enabled: true,
            projects: vec!["tsconfig.json".to_string()],
            typescript_path: None,
            timeout_ms: None,
            scope_files: vec!["src/app.ts".to_string(), "src/other.ts".to_string()],
            files_without_project: Vec::new(),
            project_digests: vec!["tsconfig.json=digest".to_string()],
            explicitly_requested: false,
        }
    }

    #[test]
    fn the_scope_file_lists_every_discovered_path_on_its_own_line() {
        let file = write_scope_file(&config()).expect("scope file");
        let contents = std::fs::read_to_string(file.path()).expect("read scope file");

        assert_eq!(contents, "src/app.ts\nsrc/other.ts\n");
    }

    #[test]
    fn an_empty_scan_writes_no_scope_file_so_the_filter_stays_off() {
        let mut config = config();
        config.scope_files.clear();

        assert!(write_scope_file(&config).is_none());
    }

    fn test_typescript() -> ResolvedTypeScript {
        ResolvedTypeScript {
            directory: PathBuf::from("/fake/node_modules/typescript"),
            version: "5.9.3".to_string(),
            source: crate::ts::types::process::TypeScriptSource::Repository,
        }
    }

    fn valid_ts_ndjson(project: &str) -> Vec<u8> {
        format!(
            "{{\"schema\":\"polint-ts-types-1\",\"kind\":\"session_begin\"}}\n\
             {{\"schema\":\"polint-ts-types-1\",\"kind\":\"project\",\"project\":\"{project}\"}}\n\
             {{\"schema\":\"polint-ts-types-1\",\"kind\":\"session_end\"}}\n"
        )
        .into_bytes()
    }

    fn ts_cache_entries(cache_dir: &Path) -> Vec<String> {
        let mut names = std::fs::read_dir(SidecarOutputFamily::TsTypes.family_dir(cache_dir))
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
    fn run_cached_decodes_before_publishing_and_rejects_corrupt_or_truncated_output() {
        let temp = tempfile::tempdir().expect("tempdir");
        let k1 = "1111111111111111";
        let k2 = "2222222222222222";
        let k3 = "3333333333333333";

        for (key, project) in [(k1, "tsconfig.a.json"), (k2, "tsconfig.b.json")] {
            run_cached_with_invoker(
                temp.path(),
                key,
                "digest".to_string(),
                test_typescript(),
                || Ok(valid_ts_ndjson(project)),
            )
            .expect("seed valid TS cache entry");
        }

        // Truncated output (missing session_end) must fail decode without publishing or evicting.
        let truncated = run_cached_with_invoker(
            temp.path(),
            k3,
            "digest".to_string(),
            test_typescript(),
            || Ok(b"{\"schema\":\"polint-ts-types-1\",\"kind\":\"session_begin\"}\n".to_vec()),
        );
        assert!(matches!(
            truncated,
            Err(TsTypesClientError::Protocol(
                TsTypesProtocolError::MissingEnd
            ))
        ));

        // Corrupt JSON must fail decode without publishing or evicting.
        let corrupt = run_cached_with_invoker(
            temp.path(),
            k3,
            "digest".to_string(),
            test_typescript(),
            || Ok(b"{not valid json".to_vec()),
        );
        assert!(matches!(
            corrupt,
            Err(TsTypesClientError::Protocol(
                TsTypesProtocolError::InvalidJson(_)
            ))
        ));

        // Failed invocation must not publish or evict.
        let failed = run_cached_with_invoker(
            temp.path(),
            k3,
            "digest".to_string(),
            test_typescript(),
            || {
                Err(TsTypesProcessError::CommandFailed(
                    "node failed".to_string(),
                ))
            },
        );
        assert!(matches!(failed, Err(TsTypesClientError::Process(_))));

        assert_eq!(
            ts_cache_entries(temp.path()),
            vec![format!("{k1}.ndjson"), format!("{k2}.ndjson")]
        );
        assert!(
            !SidecarOutputFamily::TsTypes
                .family_dir(temp.path())
                .join(format!("{k3}.ndjson"))
                .exists()
        );
    }

    #[test]
    fn run_cached_retains_two_ts_entries_and_replays_cached_hit() {
        let temp = tempfile::tempdir().expect("tempdir");
        let keys = ["aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb", "cccccccccccccccc"];

        for (index, key) in keys.iter().enumerate() {
            let run = run_cached_with_invoker(
                temp.path(),
                key,
                "digest".to_string(),
                test_typescript(),
                || Ok(valid_ts_ndjson(&format!("tsconfig.{index}.json"))),
            )
            .expect("valid TS sidecar run");
            assert_eq!(run.output.rows.len(), 1);
        }

        assert_eq!(
            ts_cache_entries(temp.path()),
            vec![format!("{}.ndjson", keys[1]), format!("{}.ndjson", keys[2]),]
        );

        let mut invoked = false;
        let hit = run_cached_with_invoker(
            temp.path(),
            keys[2],
            "digest".to_string(),
            test_typescript(),
            || {
                invoked = true;
                Ok(Vec::new())
            },
        )
        .expect("cached hit");
        assert!(!invoked, "cache hit must not reinvoke the TS sidecar");
        assert_eq!(hit.output.rows.len(), 1);
    }

    #[test]
    fn run_cached_recovers_from_corrupt_cached_ts_entry_and_keeps_go_entries_intact() {
        let temp = tempfile::tempdir().expect("tempdir");
        let go_key = "aaaaaaaaaaaaaaaa";
        publish_bytes(
            temp.path(),
            SidecarOutputFamily::GoSemantic,
            go_key,
            b"{\"schema\":\"polint-go-semantic-4\",\"kind\":\"session_begin\"}\n\
              {\"schema\":\"polint-go-semantic-4\",\"kind\":\"session_end\"}\n",
        );

        let ts_key = "aaaaaaaaaaaaaaaa";
        let ts_dir = SidecarOutputFamily::TsTypes.family_dir(temp.path());
        std::fs::create_dir_all(&ts_dir).expect("create ts dir");
        std::fs::write(ts_dir.join(format!("{ts_key}.ndjson")), b"truncated")
            .expect("seed corrupt ts entry");

        let mut invoked = false;
        let run = run_cached_with_invoker(
            temp.path(),
            ts_key,
            "digest".to_string(),
            test_typescript(),
            || {
                invoked = true;
                Ok(valid_ts_ndjson("tsconfig.json"))
            },
        )
        .expect("recover from corrupt entry");
        assert!(invoked, "corrupt entry must degrade to a cache miss");
        assert_eq!(run.output.rows.len(), 1);

        // Publish additional TS entries to force TS eviction and verify Go stays intact.
        for key in ["bbbbbbbbbbbbbbbb", "cccccccccccccccc"] {
            run_cached_with_invoker(
                temp.path(),
                key,
                "digest".to_string(),
                test_typescript(),
                || Ok(valid_ts_ndjson("tsconfig.json")),
            )
            .expect("publish ts entry");
        }

        assert!(
            SidecarOutputFamily::GoSemantic
                .family_dir(temp.path())
                .join(format!("{go_key}.ndjson"))
                .is_file(),
            "TS sidecar eviction must leave Go sidecar entries untouched"
        );
    }
}
