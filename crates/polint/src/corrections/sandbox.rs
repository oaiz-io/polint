//! Runs a driver against an installed package under the call recorder, in a
//! container without network, credentials or a writable input.
//!
//! The machine's own Docker is trusted. Everything else fails closed: if any
//! check before the run is in doubt, no package code runs.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::recording::RAW_MAX_BYTES;

const RECORDER: &str = include_str!("../recorder/recorder.mjs");
const SANDBOX: &str = include_str!("../recorder/sandbox.json");

/// How long one check before the run may take.
const CHECK_LIMIT: Duration = Duration::from_secs(20);
/// How long the container may run. It ends itself, also without polint.
const RUN_LIMIT_SECONDS: u64 = 120;
/// How long polint waits for the container and its last output.
const WAIT_LIMIT: Duration = Duration::from_secs(RUN_LIMIT_SECONDS + 30);
/// How long the output streams may stay open after the client has ended.
const DRAIN_LIMIT: Duration = Duration::from_secs(5);

/// What is the same for every container that runs package code.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sandbox {
    image: String,
    #[expect(dead_code, reason = "the benchmark checks its recordings against it")]
    node_version: String,
    flags: Vec<String>,
    blank_environment: Vec<String>,
}

/// Why nothing was recorded.
#[derive(Debug)]
pub(crate) enum SandboxError {
    /// No sandbox: nothing ran.
    Unavailable(String),
    /// The run started and did not give a result.
    Failed(String),
}

/// A `docker` client of this machine, its local endpoint and the image.
#[derive(Debug)]
pub(crate) struct Docker {
    client: PathBuf,
    endpoint: String,
    sandbox: Sandbox,
}

/// What a run reads. All paths are absolute and on this machine.
#[derive(Debug)]
pub(crate) struct Run<'a> {
    /// The outermost `node_modules` around the package.
    pub(crate) modules: &'a Path,
    /// The package's directory inside `modules`, with `/`.
    pub(crate) package: &'a str,
    pub(crate) driver: &'a [u8],
    /// `mjs`, `cjs` or `js`.
    pub(crate) driver_extension: &'a str,
}

impl Docker {
    /// Finds a usable sandbox for the repository at `root`, without starting or
    /// downloading anything.
    pub(crate) fn find(root: &Path) -> Result<Self, SandboxError> {
        let unavailable = |reason: String| {
            SandboxError::Unavailable(format!(
                "cannot record: {reason}\nPackage code only runs inside the sandbox, which needs Docker on this machine."
            ))
        };
        let path = std::env::var_os("PATH").unwrap_or_default();
        let client = find_client(&path, root).map_err(unavailable)?;
        let sandbox: Sandbox =
            serde_json::from_str(SANDBOX).map_err(|error| unavailable(error.to_string()))?;
        let endpoint = match std::env::var("DOCKER_HOST") {
            Ok(host) if !host.is_empty() => host,
            _ => check(Command::new(&client).args([
                "context",
                "inspect",
                "--format",
                "{{.Endpoints.docker.Host}}",
            ]))
            .map_err(|reason| {
                unavailable(format!("docker does not say where it runs: {reason}"))
            })?,
        };
        if !is_local(&endpoint) {
            return Err(unavailable(format!(
                "docker runs at {}, not on this machine",
                super::format::printable(&endpoint, 120)
            )));
        }
        let docker = Self {
            client,
            endpoint,
            sandbox,
        };
        check(
            docker
                .command()
                .args(["version", "--format", "{{.Server.Version}}"]),
        )
        .map_err(|reason| unavailable(format!("docker does not answer: {reason}")))?;
        let image = &docker.sandbox.image;
        check(docker.command().args(["image", "inspect", "--format", "{{.Id}}", image])).map_err(
            |_| {
                SandboxError::Unavailable(format!(
                    "cannot record: the sandbox image is not on this machine.\nPackage code only runs inside the sandbox. Get the image once with:\n  docker pull {image}"
                ))
            },
        )?;
        Ok(docker)
    }

    /// Records one run and returns the recorder's raw output.
    pub(crate) fn record(&self, run: &Run<'_>) -> Result<Vec<u8>, SandboxError> {
        let failed = |reason: &dyn std::fmt::Display| SandboxError::Failed(reason.to_string());
        let inputs = tempfile::tempdir().map_err(|error| failed(&error))?;
        let recorder = inputs.path().join("recorder.mjs");
        let driver = inputs
            .path()
            .join(format!("driver.{}", run.driver_extension));
        for (path, bytes) in [(&recorder, RECORDER.as_bytes()), (&driver, run.driver)] {
            std::fs::write(path, bytes).map_err(|error| failed(&error))?;
        }
        let name = container_name(inputs.path());
        let container = Container {
            docker: self,
            name: &name,
        };
        let mut command = self.command();
        command.args(arguments(
            &self.sandbox,
            run,
            &recorder,
            &driver,
            &name,
            &user(inputs.path()),
        ));
        let finished = drain(&mut command, RAW_MAX_BYTES, WAIT_LIMIT);
        container.remove().map_err(|reason| failed(&reason))?;
        let output = finished.map_err(|reason| failed(&reason))?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        // `timeout` ends itself with the signal it sends.
        let reason = match output.status.code() {
            Some(137) => format!(
                "the driver did not finish: it ran longer than {RUN_LIMIT_SECONDS} seconds or used too much memory"
            ),
            code => format!(
                "the recorder ended with code {}",
                code.map_or_else(|| "unknown".to_string(), |code| code.to_string())
            ),
        };
        let printed = String::from_utf8_lossy(&output.stderr);
        let lines = printed.lines().collect::<Vec<_>>();
        let mut said = reason;
        for line in &lines[lines.len().saturating_sub(8)..] {
            said.push_str("\n  ");
            said.push_str(&super::format::printable(line, 200));
        }
        Err(failed(&said))
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.client);
        command.arg("--host").arg(&self.endpoint);
        command
    }
}

/// A container of this process, removed when the run is over.
struct Container<'a> {
    docker: &'a Docker,
    name: &'a str,
}

impl Container<'_> {
    /// Removes the container and makes sure that it is gone.
    fn remove(&self) -> Result<(), String> {
        // It is normally gone already, and then this fails.
        let _ = check(self.docker.command().args(["rm", "--force", self.name]));
        let filter = format!("name=^/?{}$", self.name);
        let left = check(
            self.docker
                .command()
                .args(["ps", "--all", "--quiet", "--filter", &filter]),
        )
        .map_err(|reason| format!("cannot tell whether the container is gone: {reason}"))?;
        if left.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "the container {} is still there; remove it with `docker rm --force {}`",
                self.name, self.name
            ))
        }
    }
}

/// The arguments of the one `docker run`, without the client and its endpoint.
fn arguments(
    sandbox: &Sandbox,
    run: &Run<'_>,
    recorder: &Path,
    driver: &Path,
    name: &str,
    user: &str,
) -> Vec<String> {
    let driver_inside = format!("/work/driver.{}", run.driver_extension);
    let mut arguments = vec!["run".to_string(), "--name".to_string(), name.to_string()];
    arguments.extend(sandbox.flags.iter().cloned());
    for blank in &sandbox.blank_environment {
        arguments.extend(["--env".to_string(), format!("{blank}=")]);
    }
    for (option, value) in [
        ("--pull", "never"),
        ("--network", "none"),
        ("--cpus", "2"),
        ("--user", user),
        ("--tmpfs", "/tmp:rw,nosuid,nodev,noexec,size=64m"),
        ("--tmpfs", "/out:rw,nosuid,nodev,noexec,size=64m,mode=1777"),
        ("--workdir", "/work"),
        ("--entrypoint", "timeout"),
        ("--env", "BENCH_MODE=calls"),
        ("--env", "BENCH_OUT=/out/result.json"),
        ("--env", "BENCH_DRIVER_AS_PACKAGE=1"),
        ("--env", &format!("BENCH_DRIVER={driver_inside}")),
        (
            "--env",
            &format!("BENCH_ROOT=/work/node_modules/{}", run.package),
        ),
        ("--mount", &read_only(run.modules, "/work/node_modules")),
        ("--mount", &read_only(driver, &driver_inside)),
        ("--mount", &read_only(recorder, "/recorder.mjs")),
    ] {
        arguments.extend([option.to_string(), value.to_string()]);
    }
    // What the package prints goes to the error stream. The limit covers the
    // last write too, and the end of the first process ends all others.
    let script = "node --expose-internals --import /recorder.mjs -e 0 >&2 && cat /out/result.json";
    arguments.push(sandbox.image.clone());
    let seconds = RUN_LIMIT_SECONDS.to_string();
    arguments.extend(["-s", "KILL", &seconds, "sh", "-c", script].map(str::to_string));
    arguments
}

/// A bind mount as Docker reads it: a comma-separated list with quoted fields.
fn read_only(source: &Path, target: &str) -> String {
    let source = format!("source={}", source.display()).replace('"', "\"\"");
    format!("type=bind,\"{source}\",target={target},readonly")
}

/// The caller's own user, or nobody for root.
#[cfg(unix)]
fn user(created: &Path) -> String {
    use std::os::unix::fs::MetadataExt as _;
    match std::fs::metadata(created) {
        Ok(metadata) if metadata.uid() != 0 => format!("{}:{}", metadata.uid(), metadata.gid()),
        _ => "65534:65534".to_string(),
    }
}

#[cfg(not(unix))]
fn user(_: &Path) -> String {
    "65534:65534".to_string()
}

/// A name no other container has: the run's private directory has a random one.
fn container_name(inputs: &Path) -> String {
    let unique = super::format::hex_sha256(inputs.as_os_str().as_encoded_bytes());
    format!("polint-record-{}-{}", std::process::id(), &unique[..16])
}

/// The first `docker` on `path`. One that the checked repository or a package
/// brings is refused, and so is not skipped in silence.
fn find_client(path: &std::ffi::OsStr, root: &Path) -> Result<PathBuf, String> {
    let name = format!("docker{}", std::env::consts::EXE_SUFFIX);
    let client = std::env::split_paths(path)
        .map(|directory| root.join(directory).join(&name))
        .find(|candidate| is_program(candidate))
        .ok_or("there is no docker on the PATH")?;
    let resolved = client
        .canonicalize()
        .map_err(|error| format!("docker cannot be resolved: {error}"))?;
    let root = root
        .canonicalize()
        .map_err(|error| format!("the repository cannot be resolved: {error}"))?;
    for path in [&client, &resolved] {
        if path.starts_with(&root) || path.iter().any(|part| part == "node_modules") {
            return Err(format!(
                "the docker on the PATH belongs to the repository or to a package: {}",
                path.display()
            ));
        }
    }
    Ok(resolved)
}

#[cfg(unix)]
fn is_program(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_program(path: &Path) -> bool {
    path.is_file()
}

/// A Unix socket or a Windows pipe of this machine.
fn is_local(endpoint: &str) -> bool {
    endpoint.starts_with("unix:///")
        || endpoint.starts_with("npipe:////./")
        || endpoint.starts_with("npipe:\\\\.\\")
}

/// Runs a short command of the client and returns the line it prints.
fn check(command: &mut Command) -> Result<String, String> {
    let output = drain(command, 1_048_576, CHECK_LIMIT)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    Err(super::format::printable(said.trim(), 300))
}

#[derive(Debug)]
struct Drained {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Runs `command` and reads both of its output streams at the same time, under
/// one limit for their size and one for the time.
fn drain(command: &mut Command, max_bytes: u64, limit: Duration) -> Result<Drained, String> {
    let deadline = Instant::now() + limit;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("docker does not start: {error}"))?;
    let read = Arc::new(AtomicU64::new(0));
    let (sender, receiver) = mpsc::channel();
    let streams: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|stream| Box::new(stream) as _),
        child.stderr.take().map(|stream| Box::new(stream) as _),
    ];
    for (at, stream) in streams.into_iter().enumerate() {
        let (sender, read) = (sender.clone(), Arc::clone(&read));
        std::thread::spawn(move || {
            let bytes = stream.map_or_else(Vec::new, |stream| collect(stream, &read, max_bytes));
            // The receiver is gone once the run has failed.
            let _ = sender.send((at, bytes));
        });
    }
    let status = loop {
        let stopped = if read.load(Ordering::Relaxed) > max_bytes {
            Some(format!("it wrote more than {max_bytes} bytes"))
        } else if Instant::now() >= deadline {
            Some(format!("it took longer than {} seconds", limit.as_secs()))
        } else {
            None
        };
        if let Some(reason) = stopped {
            let _ = child.kill();
            let _ = child.wait();
            return Err(reason);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                let _ = child.kill();
                return Err(format!("docker cannot be waited for: {error}"));
            }
        }
    };
    let mut output = [Vec::new(), Vec::new()];
    let deadline = Instant::now() + DRAIN_LIMIT;
    for _ in 0..output.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        let (at, bytes) = receiver
            .recv_timeout(left)
            .map_err(|_| "its output did not end".to_string())?;
        output[at] = bytes;
    }
    if read.load(Ordering::Relaxed) > max_bytes {
        return Err(format!("it wrote more than {max_bytes} bytes"));
    }
    let [stdout, stderr] = output;
    Ok(Drained {
        status,
        stdout,
        stderr,
    })
}

/// Reads `stream` to its end, or until all streams together pass the limit.
fn collect(mut stream: Box<dyn Read + Send>, read: &AtomicU64, max_bytes: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut buffer = vec![0; 64 * 1024];
    while let Ok(count) = stream.read(&mut buffer) {
        let before = read.fetch_add(count as u64, Ordering::Relaxed);
        if count == 0 || before + count as u64 > max_bytes {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    bytes
}

#[cfg(test)]
mod tests;
