//! The corrections file: its shape, its limits and how it is read.
//!
//! A file is input a repository controls, and its strings can come from a
//! package or a driver. It is read strictly: a file with anything unexpected in
//! it is not used at all.

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::repo_fs::{RepoFileReadError, VerifiedDir};

/// The directory, under the repository root, that holds corrections files.
pub(crate) const CORRECTIONS_DIRECTORY: &str = ".polint/corrections";
pub(crate) const CORRECTIONS_SCHEMA_URL: &str =
    "https://raw.githubusercontent.com/oaiz-io/polint/main/docs/schemas/polint-corrections-v1.json";
/// The format version this polint reads and writes.
pub(crate) const FORMAT_VERSION: u32 = 1;

pub(crate) const FILE_MAX_BYTES: u64 = 16 * 1_048_576;
const TOTAL_MAX_BYTES: u64 = 64 * 1_048_576;
const MAX_FILES: usize = 256;
pub(crate) const CALL_TEXT_MAX_CHARS: usize = 200;
const EVIDENCE_MAX_CHARS: usize = 2_000;
const NAME_MAX_CHARS: usize = 1_024;
/// The most characters of an input that a message about it repeats.
const SHOWN: usize = 200;

/// One corrections file: what one run or one review says about one version of
/// one package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CorrectionsFile {
    pub(crate) version: u32,
    pub(crate) schema: String,
    /// The polint version that wrote the file.
    pub(crate) polint: String,
    pub(crate) package: PackageVersion,
    pub(crate) made_by: MadeBy,
    pub(crate) added: Vec<Edge>,
    pub(crate) rejected: Vec<Edge>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackageVersion {
    pub(crate) name: String,
    pub(crate) version: String,
    /// Over every source file of the package. See [`super::package_digest`].
    pub(crate) digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum MadeBy {
    Recording {
        driver: String,
        driver_sha256: String,
        node: String,
    },
    Review {
        who: String,
    },
}

/// One edge: a call and a function of the same package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Edge {
    pub(crate) call: Call,
    pub(crate) target: Function,
    /// How an added edge reaches its target; absent means a plain call. A
    /// rejection covers both kinds and has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kind: Option<EdgeKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) evidence: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EdgeKind {
    /// The call expression calls the target.
    Call,
    /// Code outside the package calls the target, which the call gave it.
    Callback,
}

/// A function by its text. `line` is for people and is never used to match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Function {
    pub(crate) file: String,
    pub(crate) function: String,
    /// Of the function's own text, with nested functions cut out.
    pub(crate) sha256: String,
    /// Which one of the `of` equal functions in the file this is, from 1.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub(crate) copy: u32,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub(crate) of: u32,
    pub(crate) line: u32,
}

/// A call by its text and the function it is in. `text` and `line` are for
/// people and are never used to match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Call {
    #[serde(rename = "in")]
    pub(crate) within: Function,
    pub(crate) text: String,
    pub(crate) sha256: String,
    /// Of the own text of every function around the call, up to and with the
    /// top level of its file.
    pub(crate) around: String,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub(crate) copy: u32,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub(crate) of: u32,
    pub(crate) line: u32,
}

fn one() -> u32 {
    1
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes the field by reference"
)]
fn is_one(value: &u32) -> bool {
    *value == 1
}

/// What identifies a function in one install: file, name, text, copy, copies.
pub(crate) type FunctionKey<'a> = (&'a str, &'a str, &'a str, u32, u32);
/// What identifies a call in one install.
pub(crate) type CallKey<'a> = (FunctionKey<'a>, &'a str, u32, u32);

impl Function {
    pub(crate) fn key(&self) -> FunctionKey<'_> {
        (&self.file, &self.function, &self.sha256, self.copy, self.of)
    }

    fn check(&self) -> Result<(), String> {
        check_package_path(&self.file)?;
        check_text("function", &self.function, NAME_MAX_CHARS)?;
        check_sha256(&self.sha256)?;
        check_copy(self.copy, self.of)
    }
}

impl Edge {
    pub(crate) fn key(&self) -> (CallKey<'_>, FunctionKey<'_>) {
        let call = &self.call;
        (
            (call.within.key(), &call.sha256, call.copy, call.of),
            self.target.key(),
        )
    }

    fn check(&self, reviewed: bool) -> Result<(), String> {
        self.call.within.check()?;
        self.target.check()?;
        check_sha256(&self.call.sha256)?;
        check_sha256(&self.call.around)?;
        check_copy(self.call.copy, self.call.of)?;
        check_length("text", &self.call.text, CALL_TEXT_MAX_CHARS)?;
        match &self.evidence {
            Some(evidence) => check_text("evidence", evidence, EVIDENCE_MAX_CHARS),
            None if reviewed => Err("an edge of a review has no evidence".to_string()),
            None => Ok(()),
        }
    }
}

impl CorrectionsFile {
    /// Reads one file's bytes, or says why the file cannot be used.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Version {
            version: u64,
        }
        let Version { version } = crate::bounded_json::from_slice(bytes, FILE_MAX_BYTES)
            .map_err(|error| printable(&error.to_string(), 2 * SHOWN))?;
        if version > u64::from(FORMAT_VERSION) {
            return Err(format!(
                "format version {version} was made by a newer polint; this one reads version {FORMAT_VERSION}"
            ));
        }
        let file: Self = crate::bounded_json::from_slice(bytes, FILE_MAX_BYTES)
            .map_err(|error| printable(&error.to_string(), 2 * SHOWN))?;
        file.check()?;
        Ok(file)
    }

    fn check(&self) -> Result<(), String> {
        if self.version != FORMAT_VERSION {
            return Err(format!("unknown format version {}", self.version));
        }
        if self.schema != CORRECTIONS_SCHEMA_URL {
            return Err("unknown schema".to_string());
        }
        check_text("polint", &self.polint, NAME_MAX_CHARS)?;
        check_package_name(&self.package.name)?;
        check_package_version(&self.package.version)?;
        check_sha256(self.package.digest.strip_prefix("files:").unwrap_or(""))
            .map_err(|_| "the package digest is not `files:` and a SHA-256 hash".to_string())?;
        let reviewed = match &self.made_by {
            MadeBy::Review { who } => {
                check_text("who", who, NAME_MAX_CHARS)?;
                true
            }
            MadeBy::Recording {
                driver,
                driver_sha256,
                node,
            } => {
                check_text("driver", driver, NAME_MAX_CHARS)?;
                check_sha256(driver_sha256)?;
                check_text("node", node, NAME_MAX_CHARS)?;
                if !self.rejected.is_empty() {
                    return Err(
                        "a recording rejects an edge; a run never proves that a call does not happen"
                            .to_string(),
                    );
                }
                false
            }
        };
        for edge in self.added.iter().chain(&self.rejected) {
            edge.check(reviewed)?;
        }
        if self.rejected.iter().any(|edge| edge.kind.is_some()) {
            return Err("a rejected edge has a kind; a rejection covers every kind".to_string());
        }
        let added = self.added.iter().map(Edge::key).collect::<BTreeSet<_>>();
        if let Some(edge) = self
            .rejected
            .iter()
            .find(|edge| added.contains(&edge.key()))
        {
            return Err(format!(
                "the edge at {}:{} to {} is both added and rejected",
                printable(&edge.call.within.file, SHOWN),
                edge.call.line,
                printable(&edge.target.function, SHOWN)
            ));
        }
        Ok(())
    }

    pub(crate) fn is_recording(&self) -> bool {
        matches!(self.made_by, MadeBy::Recording { .. })
    }

    /// The name of the file `corrections create` writes.
    #[cfg_attr(not(feature = "lang-typescript"), allow(dead_code))]
    pub(crate) fn file_name(&self) -> String {
        format!(
            "{}@{}.{}.json",
            self.package.name.replace('/', "__"),
            self.package.version,
            if self.is_recording() {
                "recorded"
            } else {
                "reviewed"
            }
        )
    }
}

/// A corrections file of the repository, or why it cannot be used.
#[derive(Debug)]
pub(crate) struct LoadedFile {
    /// Relative to the repository root.
    pub(crate) name: String,
    pub(crate) sha256: String,
    pub(crate) content: Result<CorrectionsFile, String>,
}

/// The corrections files of a repository.
#[derive(Debug, Default)]
pub(crate) struct Loaded {
    pub(crate) files: Vec<LoadedFile>,
    /// Why no file is used at all.
    pub(crate) refused: Option<String>,
}

impl Loaded {
    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty() && self.refused.is_none()
    }

    fn refused(reason: impl Into<String>) -> Self {
        Self {
            files: Vec::new(),
            refused: Some(reason.into()),
        }
    }
}

/// Every `*.json` directly under the corrections directory of the repository at
/// `root`, in name order.
pub(crate) fn load(root: &Path) -> Loaded {
    let directory = root.join(CORRECTIONS_DIRECTORY);
    let entries = match std::fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Loaded::default(),
        Err(_) => return Loaded::refused("the directory cannot be read"),
    };
    let mut names = BTreeSet::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return Loaded::refused("the directory cannot be read");
        };
        let name = entry.file_name();
        if Path::new(&name)
            .extension()
            .is_some_and(|ext| ext == "json")
        {
            names.insert(name.to_string_lossy().into_owned());
        }
        if names.len() > MAX_FILES {
            return Loaded::refused(format!("there are more than {MAX_FILES} files"));
        }
    }
    if names.is_empty() {
        return Loaded::default();
    }
    let opened = crate::repo_fs::canonical_repo_root(root).and_then(|root| {
        VerifiedDir::open_existing(&root.join(CORRECTIONS_DIRECTORY), Some(&root))
    });
    let directory = match opened {
        Ok(Some(directory)) => directory,
        Ok(None) => return Loaded::default(),
        Err(error) => return Loaded::refused(error.stable_reason()),
    };
    let mut total = 0;
    let mut files = Vec::with_capacity(names.len());
    for name in names {
        let read = directory.read_file_with_limit(&name, FILE_MAX_BYTES);
        let (sha256, content) = match read {
            Ok(Some(bytes)) => {
                total += bytes.len() as u64;
                if total > TOTAL_MAX_BYTES {
                    return Loaded::refused(format!(
                        "the files are larger than {TOTAL_MAX_BYTES} bytes in all"
                    ));
                }
                (hex_sha256(&bytes), CorrectionsFile::parse(&bytes))
            }
            Ok(None) => (String::new(), Err("not a regular file".to_string())),
            Err(RepoFileReadError::TooLarge { max_bytes }) => {
                (String::new(), Err(format!("larger than {max_bytes} bytes")))
            }
            Err(error) => (String::new(), Err(error.stable_reason().to_string())),
        };
        files.push(LoadedFile {
            name: format!("{CORRECTIONS_DIRECTORY}/{name}"),
            sha256,
            content,
        });
    }
    Loaded {
        files,
        refused: None,
    }
}

pub(crate) fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A path below the package root, as a corrections file writes it. It is
/// checked as written: a path that only normalization makes safe is refused.
pub(crate) fn check_package_path(path: &str) -> Result<(), String> {
    let bytes = path.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let inside = !path.contains(['\\', '\0'])
        && !drive
        && path.chars().count() <= NAME_MAX_CHARS
        && path
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".." | "node_modules"));
    if inside {
        Ok(())
    } else {
        Err(format!(
            "`{}` is not a path inside the package",
            printable(path, SHOWN)
        ))
    }
}

/// A package name that is safe as a directory and as part of a file name.
pub(crate) fn check_package_name(name: &str) -> Result<(), String> {
    let part = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part != "node_modules"
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte))
    };
    let valid = name.len() <= 214
        && match name.strip_prefix('@') {
            Some(scoped) => scoped
                .split_once('/')
                .is_some_and(|(scope, name)| part(scope) && part(name)),
            None => part(name),
        };
    if valid {
        Ok(())
    } else {
        Err(format!(
            "`{}` is not a package name",
            printable(name, SHOWN)
        ))
    }
}

pub(crate) fn check_package_version(version: &str) -> Result<(), String> {
    let valid = version.starts_with(|first: char| first.is_ascii_digit())
        && version.len() <= 256
        && version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-+".contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "`{}` is not a package version",
            printable(version, SHOWN)
        ))
    }
}

fn check_sha256(hash: &str) -> Result<(), String> {
    let valid = hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if valid {
        Ok(())
    } else {
        Err(format!(
            "`{}` is not a SHA-256 hash",
            printable(hash, SHOWN)
        ))
    }
}

fn check_copy(copy: u32, of: u32) -> Result<(), String> {
    if 1 <= copy && copy <= of {
        Ok(())
    } else {
        Err(format!("copy {copy} of {of} does not exist"))
    }
}

fn check_length(field: &str, text: &str, max: usize) -> Result<(), String> {
    if text.chars().count() <= max {
        Ok(())
    } else {
        Err(format!("`{field}` is longer than {max} characters"))
    }
}

fn check_text(field: &str, text: &str, max: usize) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err(format!("`{field}` is blank"));
    }
    check_length(field, text, max)
}

/// `text` as it is safe to print: on one line, without control or
/// direction-changing characters, and at most `max` characters long.
pub(crate) fn printable(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (count, char) in text.chars().enumerate() {
        if count == max {
            out.push('…');
            break;
        }
        let hidden = char.is_control()
            || matches!(char, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}');
        if hidden {
            out.extend(char.escape_default());
        } else {
            out.push(char);
        }
    }
    out
}

#[cfg(test)]
mod tests;
