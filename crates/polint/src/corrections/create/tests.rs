use super::*;
use crate::corrections::format::load;

const SOURCE: &str = "\
function first() { return second; }
function second() { return 1; }
function run() { return first()(); }
const both = () => { return () => 1; };
module.exports = { run, both, größe: () => { return first(); } };
";

struct Repo(tempfile::TempDir);

impl Repo {
    fn new() -> Self {
        let repo = Self(tempfile::tempdir().expect("tempdir"));
        repo.write(
            "node_modules/dep/package.json",
            r#"{"name":"dep","version":"1.0.0"}"#,
        );
        repo.write("node_modules/dep/index.js", SOURCE);
        repo
    }

    fn root(&self) -> &Path {
        self.0.path()
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.root().join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create directories");
        std::fs::write(path, text).expect("write a file");
    }

    fn review(&self, call: &str, target: &str, force: bool) -> Result<String> {
        let verdicts = serde_json::json!({
            "package": "dep@1.0.0",
            "who": "a reviewer",
            "added": [{ "call": call, "target": target, "evidence": "Read it." }]
        });
        self.write("verdicts.json", &verdicts.to_string());
        from_verdicts(
            self.root(),
            Path::new("node_modules/dep"),
            Path::new("verdicts.json"),
            force,
        )
    }

    fn written(&self) -> bool {
        self.root().join(CORRECTIONS_DIRECTORY).exists()
    }
}

fn reason(result: Result<String>) -> (bool, String) {
    match result.expect_err("no file is written") {
        CreateError::Refused(reason) => (true, reason),
        CreateError::Failed(reason) => (false, reason),
    }
}

#[test]
fn a_review_becomes_a_file_that_loads() {
    let repo = Repo::new();
    let said = repo
        .review("index.js:5:53", "index.js:2:1", false)
        .expect("a file is written");
    assert_eq!(
        said,
        "Reviewed dep@1.0.0: 1 edges added, 0 rejected.\nCreated .polint/corrections/dep@1.0.0.reviewed.json\n"
    );
    let file = load(repo.root()).files.remove(0).content.expect("it loads");
    assert_eq!(file.added[0].call.text, "first()");
    assert_eq!(file.added[0].target.function, "second");
}

#[test]
fn an_existing_file_is_kept_without_force() {
    let repo = Repo::new();
    let create = |force| repo.review("index.js:5:53", "index.js:2:1", force);
    create(false).expect("the first file");
    let (refused, reason) = reason(create(false));
    assert!(refused && reason.contains("--force"), "{reason}");
    create(true).expect("the second file");
}

#[test]
fn two_calls_at_one_column_need_an_end() {
    let repo = Repo::new();
    let (_, problem) = reason(repo.review("index.js:3:25", "index.js:2:1", false));
    assert!(problem.contains("more than one call"), "{problem}");
    assert!(!repo.written());
    let named = problem
        .split([' ', ',', '\n'])
        .filter(|word| word.starts_with("index.js:3:25-"))
        .collect::<BTreeSet<_>>();
    assert_eq!(named.len(), 2, "{problem}");
    for position in named {
        repo.review(position, "index.js:2:1", true)
            .expect("the end tells the calls apart");
    }
}

#[test]
fn a_position_that_names_nothing_is_an_error_that_names_it() {
    let repo = Repo::new();
    let (_, problem) = reason(repo.review("index.js:3:2", "index.js:2:3", false));
    assert!(problem.contains("index.js:3:2: no call"), "{problem}");
    assert!(problem.contains("index.js:2:3: no function"), "{problem}");
    assert!(problem.contains("index.js:2:1-"), "{problem}");
    for bad in [
        "index.js",
        "index.js:1",
        "../a.js:1:1",
        "/a.js:1:1",
        "node_modules/x/a.js:1:1",
    ] {
        assert!(reason(repo.review(bad, "index.js:2:1", false)).0, "{bad}");
    }
    assert!(!repo.written());
}

#[test]
fn a_position_reads_as_polint_prints_it() {
    let parsed = Position::parse("a-b.js:12:5-13:7").expect("with an end");
    assert_eq!(
        (parsed.file, parsed.start, parsed.end),
        ("a-b.js", (12, 5), Some((13, 7)))
    );
    let parsed = Position::parse("a-b.js:12:5").expect("without an end");
    assert_eq!(
        (parsed.file, parsed.start, parsed.end),
        ("a-b.js", (12, 5), None)
    );
}

#[test]
fn verdicts_for_another_version_are_refused() {
    let repo = Repo::new();
    repo.write(
        "node_modules/dep/package.json",
        r#"{"name":"dep","version":"1.0.1"}"#,
    );
    let (refused, problem) = reason(repo.review("index.js:5:53", "index.js:2:1", false));
    assert!(
        refused && problem.contains("dep@1.0.1 is installed"),
        "{problem}"
    );
}

#[test]
fn only_an_installed_package_is_read() {
    let repo = Repo::new();
    repo.write("app/package.json", r#"{"name":"app","version":"1.0.0"}"#);
    for directory in [
        "app",
        ".",
        "node_modules",
        "node_modules/dep/lib",
        "missing",
    ] {
        repo.write("node_modules/dep/lib/a.js", "");
        let error = Package::find(repo.root(), Path::new(directory)).expect_err(directory);
        assert!(matches!(error, CreateError::Refused(_)), "{directory}");
    }
    let nested = "node_modules/outer/node_modules/@made-up/dep";
    repo.write(
        &format!("{nested}/package.json"),
        r#"{"name":"@made-up/dep","version":"1.0.0"}"#,
    );
    let package = Package::find(repo.root(), Path::new(nested)).expect("a nested package");
    assert_eq!(package.inside, "outer/node_modules/@made-up/dep");
    assert!(package.modules.ends_with("node_modules"));
}

#[cfg(unix)]
#[test]
fn a_link_to_a_workspace_package_is_refused() {
    let repo = Repo::new();
    repo.write(
        "packages/own/package.json",
        r#"{"name":"own","version":"1.0.0"}"#,
    );
    std::os::unix::fs::symlink(
        repo.root().join("packages/own"),
        repo.root().join("node_modules/own"),
    )
    .expect("link");
    let error = Package::find(repo.root(), Path::new("node_modules/own"));
    assert!(matches!(error, Err(CreateError::Refused(_))), "{error:?}");
}

#[test]
fn a_message_about_bad_input_stays_on_its_line_and_is_cut() {
    let repo = Repo::new();
    let long = format!("../{}\n\u{1b}[31mname.js:1:1", "x".repeat(5_000));
    let (_, problem) = reason(repo.review(&long, "index.js:2:1", false));
    assert!(!problem.contains(['\n', '\u{1b}']), "{problem}");
    assert!(problem.len() < 1_000, "{}", problem.len());

    repo.write("verdicts.json", "{\"a\\nb\": 1}");
    let read = from_verdicts(
        repo.root(),
        Path::new("node_modules/dep"),
        Path::new("verdicts.json"),
        false,
    );
    let (_, problem) = reason(read);
    assert!(!problem.contains('\n'), "{problem}");
}

/// Another run can write the file between the first check and the write.
#[test]
fn a_file_that_appeared_meanwhile_is_kept() {
    let repo = Repo::new();
    let package = Package::find(repo.root(), Path::new("node_modules/dep")).expect("the package");
    let file = package.file(MadeBy::Review {
        who: "a reviewer".to_string(),
    });
    let path = output_path(repo.root(), &file, false).expect("no file yet");
    repo.write(&path, "from another run");
    assert!(write(repo.root(), &path, &file, false).is_err());
    let kept = std::fs::read_to_string(repo.root().join(&path)).expect("the file");
    assert_eq!(kept, "from another run");
    write(repo.root(), &path, &file, true).expect("replaced with force");
}

#[test]
fn a_manifest_cannot_print_control_characters() {
    let repo = Repo::new();
    for manifest in [
        r#"{"name":"a\u001b[31m\nb","version":"1.0.0"}"#,
        r#"{"name":"dep","version":"1\u001b]0;title\u0007\n"}"#,
    ] {
        repo.write("node_modules/dep/package.json", manifest);
        let (refused, problem) = reason(repo.review("index.js:5:53", "index.js:2:1", false));
        assert!(
            refused && !problem.contains(char::is_control),
            "{problem:?}"
        );
    }
}

#[test]
fn many_bad_positions_are_counted_and_not_all_listed() {
    let repo = Repo::new();
    let bad = (0..25)
        .map(|line| serde_json::json!({ "call": format!("index.js:{}:1", line + 100), "target": "index.js:2:1", "evidence": "Read it." }))
        .collect::<Vec<_>>();
    repo.write(
        "verdicts.json",
        &serde_json::json!({ "package": "dep@1.0.0", "who": "a reviewer", "added": bad })
            .to_string(),
    );
    let (_, problem) = reason(from_verdicts(
        repo.root(),
        Path::new("node_modules/dep"),
        Path::new("verdicts.json"),
        false,
    ));
    assert_eq!(
        problem.matches("no call starts here").count(),
        10,
        "{problem}"
    );
    assert!(problem.ends_with("(15 more)"), "{problem}");
}
