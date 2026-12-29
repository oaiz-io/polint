//! Writes a corrections file for one installed package, from a recorded run or
//! from a review that names calls and functions by position.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::anchors::Anchors;
use super::format::{
    CORRECTIONS_DIRECTORY, CORRECTIONS_SCHEMA_URL, CorrectionsFile, Edge, EdgeKind, FILE_MAX_BYTES,
    FORMAT_VERSION, MadeBy, PackageVersion, check_package_name, check_package_path,
    check_package_version, hex_sha256, printable,
};
use super::install::{Install, source_files};
use super::recording::RawRecording;
use super::sandbox::{Docker, Run, SandboxError};
use crate::analysis_api::TS_JS_MODULE_FUNCTION_NAME;
use crate::analysis_kernel::AnalysisKernel;
use crate::analysis_neutral::package_graph::install_of;
use crate::config::LoadedConfig;
use crate::core::Span;

const INPUT_MAX_BYTES: u64 = 16 * 1_048_576;
/// The most places one message lists.
const LISTED: usize = 10;
/// The longest line of a message.
const LINE_MAX_CHARS: usize = 1_000;

/// Why no file was written.
#[derive(Debug)]
pub(crate) enum CreateError {
    /// The input, the machine or the command line: nothing ran.
    Refused(String),
    /// The work ran and did not give a usable result.
    Failed(String),
}

type Result<T> = std::result::Result<T, CreateError>;

fn refused(reason: impl Into<String>) -> CreateError {
    CreateError::Refused(safe(&reason.into()))
}

fn failed(reason: impl std::fmt::Display) -> CreateError {
    CreateError::Failed(safe(&reason.to_string()))
}

/// A message that is safe to print, whatever text of a verdict, a manifest, a
/// package or a driver is in it. A line break in such a text is escaped where the
/// text goes in, so those that are left separate the message's own lines.
fn safe(message: &str) -> String {
    let lines = message.lines().map(|line| printable(line, LINE_MAX_CHARS));
    lines.collect::<Vec<_>>().join("\n")
}

/// One installed package, given by its directory on the command line.
#[derive(Debug)]
struct Package {
    install: Install,
    digest: String,
    /// The outermost `node_modules` around the package, and the package in it.
    modules: PathBuf,
    inside: String,
}

impl Package {
    fn find(root: &Path, directory: &Path) -> Result<Self> {
        let shown = printable(&directory.to_string_lossy(), 200);
        let directory = root
            .join(directory)
            .canonicalize()
            .map_err(|error| refused(format!("cannot open the package `{shown}`: {error}")))?;
        let root = root.canonicalize().map_err(failed)?;
        let modules = directory
            .ancestors()
            .filter(|path| path.file_name().is_some_and(|name| name == "node_modules"))
            .filter(|path| !root.starts_with(path))
            .last()
            .map(Path::to_path_buf);
        let inside = modules.as_ref().and_then(|modules| {
            let inside = directory.strip_prefix(modules).ok()?;
            let parts = inside
                .iter()
                .map(|part| part.to_str())
                .collect::<Option<Vec<_>>>()?;
            let inside = parts.join("/");
            let install = format!("node_modules/{inside}");
            (install_of(&install) == (install.as_str(), "")).then_some(inside)
        });
        let (Some(modules), Some(inside)) = (modules, inside) else {
            return Err(refused(format!(
                "`{shown}` is not the directory of a package installed in a `node_modules` directory"
            )));
        };
        let install = Install::read(&directory).ok_or_else(|| {
            refused(format!(
                "`{shown}` has no package.json with a name and a version"
            ))
        })?;
        check_package_name(&install.name).map_err(refused)?;
        check_package_version(&install.version).map_err(refused)?;
        let digest = install
            .digest()
            .map_err(|error| refused(format!("cannot read `{shown}`: {error:#}")))?;
        Ok(Self {
            install,
            digest,
            modules,
            inside,
        })
    }

    fn label(&self) -> String {
        format!("{}@{}", self.install.name, self.install.version)
    }

    fn file(&self, made_by: MadeBy) -> CorrectionsFile {
        CorrectionsFile {
            version: FORMAT_VERSION,
            schema: CORRECTIONS_SCHEMA_URL.to_string(),
            polint: env!("CARGO_PKG_VERSION").to_string(),
            package: PackageVersion {
                name: self.install.name.clone(),
                version: self.install.version.clone(),
                digest: self.digest.clone(),
            },
            made_by,
            added: Vec::new(),
            rejected: Vec::new(),
        }
    }

    /// The functions and calls of those of `wanted` that are sources of the
    /// package.
    fn anchors(&self, wanted: &BTreeSet<String>) -> Result<Anchors> {
        let mut files = source_files(&self.install.directory).map_err(failed)?;
        files.retain(|file| wanted.contains(file));
        let loaded = LoadedConfig::for_isolated_package_unit(&self.install.directory);
        let db = AnalysisKernel::run_for_isolated_ts_calls(&loaded, &files)
            .map_err(|error| failed(format!("cannot analyse {}: {error:#}", self.label())))?;
        let files = db
            .files()
            .iter()
            .map(|file| (file.id, file.relative_path.clone()))
            .collect();
        Ok(Anchors::build(&db, &files))
    }
}

/// Runs `driver` against the package in the sandbox and writes what it called.
pub(crate) fn from_recording(
    root: &Path,
    package: &Path,
    driver: &Path,
    force: bool,
) -> Result<String> {
    let package = Package::find(root, package)?;
    let extension = driver
        .extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| matches!(*extension, "mjs" | "cjs" | "js"))
        .ok_or_else(|| refused("the driver is not a `.mjs`, `.cjs` or `.js` file"))?;
    let source = read_input(root, driver, "driver")?;
    let mut file = package.file(MadeBy::Recording {
        driver: driver
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        driver_sha256: hex_sha256(&source),
        node: String::new(),
    });
    let output = output_path(root, &file, force)?;

    let docker = Docker::find(root).map_err(sandbox_error)?;
    let raw = docker
        .record(&Run {
            modules: &package.modules,
            package: &package.inside,
            driver: &source,
            driver_extension: extension,
        })
        .map_err(sandbox_error)?;
    let raw = RawRecording::parse(&raw)
        .map_err(|reason| failed(format!("the recorder's output cannot be read: {reason}")))?;
    if !raw.failures.is_empty() {
        return Err(failed(failures(&raw)));
    }
    if package.install.digest().map_err(failed)? != package.digest {
        return Err(failed(
            "the package changed while it was recorded; nothing was written",
        ));
    }

    let anchors = package.anchors(&raw.files())?;
    let placed = raw.place(&anchors);
    if placed.edges.is_empty() {
        return Err(failed(format!(
            "the driver made no call inside {}; nothing was written",
            package.label()
        )));
    }
    if let MadeBy::Recording { node, .. } = &mut file.made_by {
        node.clone_from(&raw.node);
    }
    let (entered, functions) = raw.entered();
    let mut said = format!(
        "Recorded {}: {entered} of {functions} functions entered, {} calls.\n",
        package.label(),
        placed.edges.len()
    );
    if placed.implicit > 0 {
        said.push_str(&format!(
            "Left out: {} calls without a call expression (getters, conversions).\n",
            placed.implicit
        ));
    }
    if !placed.unplaced.is_empty() {
        said.push_str(&format!(
            "Left out: {} calls at places where polint sees no call or function: {}\n",
            placed.unplaced.len(),
            list(placed.unplaced.iter().map(String::as_str))
        ));
    }
    if !raw.unrecorded_files().is_empty() {
        said.push_str(&format!(
            "Not recorded, because their types cannot be removed in place: {}\n",
            list(raw.unrecorded_files().iter().map(String::as_str))
        ));
    }
    file.added = placed.edges;
    write(root, &output, &file, force)?;
    said.push_str(&format!("Created {output}\n"));
    Ok(said)
}

/// A review as a person or an agent writes it, with calls and functions by
/// their position in the installed package.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Verdicts {
    /// `name@version`.
    package: String,
    who: String,
    #[serde(default)]
    added: Vec<Verdict>,
    #[serde(default)]
    rejected: Vec<Verdict>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Verdict {
    call: String,
    target: String,
    kind: Option<EdgeKind>,
    evidence: String,
}

/// Turns a review into a corrections file. No package code runs.
pub(crate) fn from_verdicts(
    root: &Path,
    package: &Path,
    verdicts: &Path,
    force: bool,
) -> Result<String> {
    let package = Package::find(root, package)?;
    let bytes = read_input(root, verdicts, "list of verdicts")?;
    let verdicts: Verdicts =
        crate::bounded_json::from_slice(&bytes, INPUT_MAX_BYTES).map_err(|error| {
            refused(format!(
                "the list of verdicts cannot be read: {}",
                printable(&error.to_string(), 400)
            ))
        })?;
    if verdicts.package != package.label() {
        return Err(refused(format!(
            "the verdicts are for {}, but {} is installed",
            printable(&verdicts.package, 200),
            package.label()
        )));
    }
    if verdicts.added.is_empty() && verdicts.rejected.is_empty() {
        return Err(refused("there are no verdicts in the list"));
    }
    let mut file = package.file(MadeBy::Review {
        who: verdicts.who.clone(),
    });
    let output = output_path(root, &file, force)?;

    let mut positions = Vec::new();
    for verdict in verdicts.added.iter().chain(&verdicts.rejected) {
        positions.push((
            Position::parse(&verdict.call)?,
            Position::parse(&verdict.target)?,
        ));
    }
    let wanted = positions
        .iter()
        .flat_map(|(call, target)| [call.file.to_string(), target.file.to_string()])
        .collect();
    let anchors = package.anchors(&wanted)?;
    let (calls, functions) = (Places::calls(&anchors), Places::functions(&anchors));
    let mut edges = Vec::with_capacity(positions.len());
    let mut problems = Vec::new();
    for ((call, target), verdict) in positions
        .iter()
        .zip(verdicts.added.iter().chain(&verdicts.rejected))
    {
        match (call.find(&calls), target.find(&functions)) {
            (Ok(call), Ok(target)) => edges.push(Edge {
                call: anchors.describe_call(call),
                target: anchors.describe_function(target),
                kind: verdict.kind,
                evidence: Some(verdict.evidence.clone()),
            }),
            (call, target) => problems.extend([call.err(), target.err()].into_iter().flatten()),
        }
    }
    if !problems.is_empty() {
        let more = problems.len().saturating_sub(LISTED);
        problems.truncate(LISTED);
        if more > 0 {
            problems.push(format!("  … ({more} more)"));
        }
        return Err(failed(format!(
            "nothing was written:\n{}",
            problems.join("\n")
        )));
    }
    file.rejected = edges.split_off(verdicts.added.len());
    file.added = edges;
    let said = format!(
        "Reviewed {}: {} edges added, {} rejected.\nCreated {output}\n",
        package.label(),
        file.added.len(),
        file.rejected.len()
    );
    write(root, &output, &file, force)?;
    Ok(said)
}

/// `file:line:column`, or `file:line:column-line:column` with the end, both as
/// polint prints them.
#[derive(Debug, PartialEq, Eq)]
struct Position<'a> {
    text: &'a str,
    file: &'a str,
    start: (u32, u32),
    end: Option<(u32, u32)>,
}

impl<'a> Position<'a> {
    fn parse(text: &'a str) -> Result<Self> {
        let point = |text: &str| -> Option<(u32, u32)> {
            let (line, column) = text.split_once(':')?;
            Some((line.parse().ok()?, column.parse().ok()?))
        };
        let (place, end) = match text.rsplit_once('-') {
            Some((place, end)) if point(end).is_some() => (place, point(end)),
            _ => (text, None),
        };
        let parsed = place.rsplit_once(':').and_then(|(rest, column)| {
            let (file, line) = rest.rsplit_once(':')?;
            Some((file, (line.parse().ok()?, column.parse().ok()?)))
        });
        let Some((file, start)) = parsed else {
            return Err(refused(format!(
                "`{}` is not a position like `lib/a.js:12:5`",
                printable(text, 200)
            )));
        };
        check_package_path(file).map_err(refused)?;
        Ok(Self {
            text,
            file,
            start,
            end,
        })
    }

    /// The one of `places` at this position. Two calls of a chain start at the
    /// same column, and then only an end tells them apart.
    fn find(&self, places: &Places<'_>) -> std::result::Result<usize, String> {
        let what = places.what;
        let starting = places.starting_at(self.file, self.start);
        let mut matching = starting
            .iter()
            .filter(|(end, _)| self.end.is_none_or(|wanted| wanted == *end));
        let text = printable(self.text, 200);
        let (problem, near) = match (matching.next(), matching.next()) {
            (Some((_, at)), None) => return Ok(*at),
            (None, _) => (
                format!("  {text}: no {what} starts here"),
                places.on_line(self.file, self.start.0),
            ),
            (Some(_), Some(_)) => (
                format!("  {text}: more than one {what} starts here"),
                starting.iter().map(|(end, _)| (self.start, *end)).collect(),
            ),
        };
        if near.is_empty() {
            return Err(problem);
        }
        let near = near
            .iter()
            .map(|(start, end)| {
                format!("{}:{}:{}-{}:{}", self.file, start.0, start.1, end.0, end.1)
            })
            .collect::<Vec<_>>();
        Err(format!(
            "{problem}; there is {}",
            list(near.iter().map(String::as_str))
        ))
    }
}

/// A line and a column, both from 1.
type Point = (u32, u32);
/// The end and the position in [`Anchors`] of all that start at one point.
type Starts = BTreeMap<Point, Vec<(Point, usize)>>;

/// The calls or the functions of a package by file and by where they start.
struct Places<'a> {
    what: &'static str,
    by_file: HashMap<&'a str, Starts>,
}

impl<'a> Places<'a> {
    fn calls(anchors: &'a Anchors) -> Self {
        let calls = anchors.calls.iter().enumerate();
        Self::new(
            "call",
            calls.map(|(at, call)| (at, anchors.path(call.caller), &call.span)),
        )
    }

    fn functions(anchors: &'a Anchors) -> Self {
        let functions = anchors.functions.iter().enumerate();
        Self::new(
            "function",
            functions
                .filter(|(_, function)| function.name != TS_JS_MODULE_FUNCTION_NAME)
                .map(|(at, function)| (at, anchors.path(at), &function.span)),
        )
    }

    fn new(what: &'static str, spans: impl Iterator<Item = (usize, &'a str, &'a Span)>) -> Self {
        let mut by_file = HashMap::<_, Starts>::new();
        for (at, file, span) in spans {
            let range = span.diagnostic_range();
            by_file
                .entry(file)
                .or_default()
                .entry((range.start_line, range.start_col))
                .or_default()
                .push(((range.end_line, range.end_col), at));
        }
        Self { what, by_file }
    }

    fn starting_at(&self, file: &str, start: Point) -> &[(Point, usize)] {
        self.by_file
            .get(file)
            .and_then(|starts| starts.get(&start))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// The start and the end of what starts on one line. A minified file has
    /// everything on one, so only a few more than a message lists are given.
    fn on_line(&self, file: &str, line: u32) -> Vec<(Point, Point)> {
        let Some(starts) = self.by_file.get(file) else {
            return Vec::new();
        };
        starts
            .range((line, 0)..=(line, u32::MAX))
            .flat_map(|(start, ends)| ends.iter().map(|(end, _)| (*start, *end)))
            .take(LISTED + 1)
            .collect()
    }
}

/// Reads a file the command line names, which may be outside the repository.
fn read_input(root: &Path, path: &Path, what: &str) -> Result<Vec<u8>> {
    crate::repo_fs::read_file_with_limit(&root.join(path), INPUT_MAX_BYTES).map_err(|error| {
        refused(format!(
            "cannot read the {what} `{}`: {error}",
            printable(&path.to_string_lossy(), 200)
        ))
    })
}

fn output_path(root: &Path, file: &CorrectionsFile, force: bool) -> Result<String> {
    let path = format!("{CORRECTIONS_DIRECTORY}/{}", file.file_name());
    if !force && root.join(&path).symlink_metadata().is_ok() {
        return Err(refused(format!(
            "{path} already exists; use --force to replace it"
        )));
    }
    Ok(path)
}

/// Writes the file only if polint can read it back.
fn write(root: &Path, path: &str, file: &CorrectionsFile, force: bool) -> Result<()> {
    let mut text = serde_json::to_string_pretty(file).map_err(failed)?;
    text.push('\n');
    if text.len() as u64 > FILE_MAX_BYTES {
        return Err(failed(format!(
            "the file would be larger than {FILE_MAX_BYTES} bytes; nothing was written"
        )));
    }
    CorrectionsFile::parse(text.as_bytes())
        .map_err(|problem| failed(format!("nothing was written: {}", printable(&problem, 400))))?;
    // A run takes a while, and another one can have written the file since.
    let written = if force {
        crate::repo_fs::write_repo_file_atomic(root, path, text)
    } else {
        crate::repo_fs::write_repo_file_atomic_noclobber(root, path, text)
    };
    written.map_err(|error| failed(format!("cannot write {path}: {error}")))
}

fn sandbox_error(error: SandboxError) -> CreateError {
    match error {
        SandboxError::Unavailable(reason) => CreateError::Refused(reason),
        SandboxError::Failed(reason) => failed(format!("{reason}\nNothing was written.")),
    }
}

fn failures(raw: &RawRecording) -> String {
    let mut said = "the run failed; nothing was written:".to_string();
    for failure in raw.failures.iter().take(LISTED) {
        let file = if failure.stage == "driver" {
            "the driver".to_string()
        } else {
            printable(&failure.file, 200)
        };
        let line = failure
            .line
            .map(|line| format!(", line {line}"))
            .unwrap_or_default();
        said.push_str(&format!(
            "\n  {file}{line}: {}",
            printable(&failure.error, 400)
        ));
    }
    if raw.failures.len() > LISTED {
        said.push_str(&format!("\n  … ({} more)", raw.failures.len() - LISTED));
    }
    said
}

/// The first few of `items`, separated by commas.
fn list<'a>(items: impl ExactSizeIterator<Item = &'a str>) -> String {
    let more = items.len().saturating_sub(LISTED);
    let mut listed = items
        .take(LISTED)
        .map(|item| printable(item, 200))
        .collect::<Vec<_>>()
        .join(", ");
    if more > 0 {
        listed.push_str(&format!(", … ({more} more)"));
    }
    listed
}

#[cfg(test)]
mod tests;
