use super::*;

const RULE: &str = r#"use polint::sdk::prelude::*;

#[polint::rule(id = "local/calls", description = "Trace calls", severity = "info")]
pub(crate) fn calls(
    ctx: &mut RuleCtx<'_>,
    graph: CallGraph<'_>,
    functions: Functions<'_>,
    events: Events<'_>,
) -> RuleResult {
    let name = |id| functions.iter().find(|f| f.id == id).map_or("?", |f| f.name.as_str());
    let target = |edge: &CallGraphEdge<'_>| match edge.callee {
        CallGraphCallee::Function(id) => name(id).to_string(),
        CallGraphCallee::External(label) => label.to_string(),
        _ => "symbol".to_string(),
    };
    let at = |edge: &CallGraphEdge<'_>| edge.span.diagnostic_range();
    for edge in graph.edges() {
        let from = edge.correction.unwrap_or("the engine");
        let said = format!("{} calls {} {:?} {:?} says {from}", name(edge.caller), target(&edge), edge.precision, edge.algorithm);
        ctx.report(Diagnostic::info(ctx.rule_id(), ctx.file_path(edge.file), at(&edge), said));
    }
    for edge in graph.engine_edges() {
        let said = format!("engine: {} calls {} {:?}", name(edge.caller), target(&edge), edge.precision);
        ctx.report(Diagnostic::info(ctx.rule_id(), ctx.file_path(edge.file), at(&edge), said));
    }
    for event in events.matching(EventPattern::call("save")) {
        ctx.report(event.diagnostic(ctx.rule_id(), "event: save"));
    }
    Ok(())
}
"#;

const DEP: &str = "\
function save(value) { return value; }
function direct(value) { return save(value); }
function open(name, value) { return globalThis[name](value); }
module.exports = { direct, open, save };
";

struct Repo {
    root: tempfile::TempDir,
    cache: tempfile::TempDir,
}

impl Repo {
    /// An app that uses the made-up package `dep`, and one rule.
    fn new() -> Self {
        let repo = Self {
            root: tempfile::tempdir().unwrap(),
            cache: tempfile::tempdir().unwrap(),
        };
        repo.write(
            ".polint.toml",
            "[workspace]\ninclude = [\"src/**\"]\n[rules]\npaths = [\".polint/rules\"]\n[languages.ts]\nentries = [\"src/main.js\"]\nloader = \"node\"\n",
        );
        repo.write(
            "src/main.js",
            "const dep = require('dep');\ndep.direct(1);\ndep.open('save', 1);\n",
        );
        repo.install("1.0.0", DEP);
        repo
    }

    fn with_rule(self) -> Self {
        write_phase41_rule_pack(
            self.root.path(),
            "mod rule;\nfn main() -> std::process::ExitCode { polint::runner::run_cli(vec![rule::calls()]) }\n",
            RULE,
        );
        self
    }

    fn write(&self, path: &str, text: &str) {
        write_file(&self.root.path().join(path), text);
    }

    fn install(&self, version: &str, source: &str) {
        self.write(
            "node_modules/dep/package.json",
            &format!(r#"{{"name":"dep","version":"{version}","main":"index.js"}}"#),
        );
        self.write("node_modules/dep/index.js", source);
    }

    fn polint(&self, args: &[&str]) -> assert_cmd::Command {
        let mut command = polint_cmd();
        command
            .current_dir(self.root.path())
            .env("POLINT_CACHE_DIR", self.cache.path())
            .args(args);
        command
    }

    fn review(&self, added: &str, rejected: &str) {
        let edges = |text: &str| {
            text.split_whitespace()
                .collect::<Vec<_>>()
                .chunks(2)
                .map(|edge| serde_json::json!({"call": edge[0], "target": edge[1], "evidence": "Read it."}))
                .collect::<Vec<_>>()
        };
        let list = serde_json::json!({
            "package": "dep@1.0.0", "who": "a reviewer",
            "added": edges(added), "rejected": edges(rejected)
        });
        self.write("verdicts.json", &list.to_string());
        self.polint(&[
            "corrections",
            "create",
            "node_modules/dep",
            "--verdicts",
            "verdicts.json",
            "--force",
        ])
        .assert()
        .success();
    }

    fn check(&self, extra: &[&str]) -> Vec<String> {
        let mut args = vec!["check", "--format", "json", "--fail-on", "none"];
        args.extend(extra);
        let json = stdout_json(self.polint(&args).assert().success());
        let mut said = json["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|diagnostic| {
                diagnostic["file"] == "node_modules/dep/index.js"
                    || diagnostic["rule_id"] == "polint/corrections"
            })
            .map(|diagnostic| {
                let line = &diagnostic["range"]["start"]["line"];
                let line = if line.is_null() {
                    &diagnostic["range"]["start_line"]
                } else {
                    line
                };
                format!("{line}: {}", diagnostic["message"].as_str().unwrap())
            })
            .collect::<Vec<_>>();
        said.sort();
        said.dedup();
        said
    }

    fn status(&self) -> serde_json::Value {
        let output = self
            .polint(&["corrections", "status", "--format", "json"])
            .output()
            .unwrap();
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

const SAVE: &str = "index.js:1:1";
const DIRECT: &str = "index.js:2:33";
const OPEN: &str = "index.js:3:37";

#[test]
fn a_rule_sees_the_corrected_calls_of_an_installed_package() {
    let repo = Repo::new().with_rule();
    let engine = repo.check(&[]);
    assert!(
        engine
            .iter()
            .any(|said| said.starts_with("2: direct calls save")
                && said.ends_with("says the engine")),
        "{engine:#?}"
    );
    assert!(
        engine.contains(&"2: event: save".to_string()),
        "{engine:#?}"
    );
    assert!(
        !engine.iter().any(|said| said.starts_with("3: open calls")),
        "{engine:#?}"
    );

    repo.review(&format!("{OPEN} {SAVE}"), &format!("{DIRECT} {SAVE}"));
    let corrected = repo.check(&[]);
    let said = |said: &str| corrected.contains(&said.to_string());
    assert!(
        said(
            "3: open calls save Conservative Reviewed says .polint/corrections/dep@1.0.0.reviewed.json"
        ),
        "{corrected:#?}"
    );
    assert!(said("3: event: save"), "{corrected:#?}");
    assert!(!said("2: event: save"), "{corrected:#?}");
    assert!(
        !corrected
            .iter()
            .any(|said| said.starts_with("2: direct calls")),
        "{corrected:#?}"
    );
    let of_engine = |said: &[String]| {
        said.iter()
            .filter(|said| said.contains("engine: "))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(of_engine(&corrected), of_engine(&engine));
    let status = repo.status();
    let install = &status["files"][0]["installs"][0];
    assert_eq!(install["added"]["applied"], 1, "{status:#}");
    assert_eq!(install["rejected"]["applied"], 1, "{status:#}");

    // A release that edits one of the two calling functions. The engine still
    // proves the call that was rejected for the old one, so that needs a new look.
    repo.install(
        "1.1.0",
        &DEP.replace("globalThis[name](value)", "globalThis[name](value, 1)"),
    );
    let next = repo.check(&[]);
    let note = "1: 2 corrections are out of date and not used; see `polint corrections status`";
    assert!(next.contains(&note.to_string()), "{next:#?}");
    assert!(
        !next.iter().any(|said| said.contains("says .polint")),
        "{next:#?}"
    );
    let edges = &repo.status()["files"][0]["installs"][0]["edges"];
    assert_eq!(edges[0]["reason"], "call: function changed", "{edges:#}");
    assert_eq!(
        edges[1]["reason"], "the engine proves this call",
        "{edges:#}"
    );
}

/// Every change to the corrections shows at once, also with a warm cache.
#[test]
fn a_warm_cache_follows_every_change_to_the_corrections() {
    let repo = Repo::new().with_rule();
    let same = |step: &str| {
        let warm = repo.check(&[]);
        assert_eq!(warm, repo.check(&["--no-cache"]), "{step}");
        warm
    };
    let output = |repo: &Repo| {
        let args = ["check", "--format", "json", "--fail-on", "none"];
        repo.polint(&args).output().unwrap().stdout
    };
    let engine = same("without corrections");
    let bytes = output(&repo);
    let directory = repo.root.path().join(".polint/corrections");
    fs::create_dir_all(&directory).unwrap();
    assert_eq!(output(&repo), bytes, "an empty directory changes nothing");

    repo.review(&format!("{OPEN} {SAVE}"), "");
    let added = same("a file is added");
    assert_ne!(added, engine);
    repo.review("", &format!("{DIRECT} {SAVE}"));
    let edited = same("a file is edited");
    assert_ne!(edited, added);
    let file = directory.join("dep@1.0.0.reviewed.json");
    repo.review(&format!("{OPEN} {SAVE}"), "");
    fs::rename(&file, directory.join("renamed.json")).unwrap();
    let renamed = same("a file is renamed");
    assert!(
        renamed.iter().any(|said| said.ends_with("renamed.json")),
        "{renamed:#?}"
    );
    fs::remove_file(directory.join("renamed.json")).unwrap();
    assert_eq!(same("the file is deleted"), engine);
}

#[test]
fn a_file_that_cannot_be_used_is_reported_and_the_check_goes_on() {
    let repo = Repo::new();
    repo.write(".polint/corrections/broken.json", r#"{"version": 2}"#);
    repo.polint(&["corrections", "status"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("newer polint"));
    let status = repo.status();
    assert!(status["files"][0]["problem"].is_string(), "{status:#}");
}

#[test]
fn status_without_corrections_says_so() {
    let repo = Repo::new();
    repo.polint(&["corrections", "status"])
        .assert()
        .success()
        .stdout("No corrections files in .polint/corrections\n");
}

#[test]
fn nothing_runs_without_a_sandbox() {
    let repo = Repo::new();
    repo.write("driver.mjs", "import 'dep';\n");
    let empty = tempfile::tempdir().unwrap();
    let record = [
        "corrections",
        "create",
        "node_modules/dep",
        "--driver",
        "driver.mjs",
    ];
    repo.polint(&record)
        .env("PATH", empty.path())
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "cannot record: there is no docker",
        ));
    #[cfg(unix)]
    repo.polint(&record)
        .env("DOCKER_HOST", "tcp://192.0.2.1:2375")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("cannot record"));
    assert!(!repo.root.path().join(".polint/corrections").exists());
    // One of the two inputs, never both or none.
    repo.polint(&["corrections", "create", "node_modules/dep"])
        .assert()
        .code(2);
    repo.polint(&["corrections", "create", "src", "--driver", "driver.mjs"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("node_modules"));
}

/// These run package code in Docker, with the pinned image:
/// `cargo test -p polint --test cli corrections::docker -- --ignored`.
#[cfg(unix)]
mod docker {
    use super::*;

    /// One test at a time, since each looks for containers that are left.
    fn turn() -> std::sync::MutexGuard<'static, ()> {
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record(repo: &Repo, driver: &str) -> assert_cmd::assert::Assert {
        repo.write("driver.mjs", driver);
        repo.polint(&[
            "corrections",
            "create",
            "node_modules/dep",
            "--driver",
            "driver.mjs",
            "--force",
        ])
        .env("HTTP_PROXY", "http://user:secret@proxy.invalid")
        .env("MADE_UP_TOKEN", "secret")
        .assert()
    }

    fn containers() -> String {
        let output = std::process::Command::new("docker")
            .args(["ps", "--all", "--quiet", "--filter", "name=polint-record-"])
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap()
    }

    #[test]
    #[ignore = "runs package code in Docker"]
    fn a_driver_records_what_the_package_calls() {
        let _turn = turn();
        let repo = Repo::new();
        repo.install(
            "1.0.0",
            &DEP.replace("module.exports", "globalThis.save = save;\nmodule.exports"),
        );
        record(
            &repo,
            "import dep from 'dep';\ndep.open('save', 1);\ndep.direct(1);\n",
        )
        .success()
        .stdout(predicate::str::contains(
            "3 of 3 functions entered, 2 calls",
        ));
        let status = repo.status();
        let added = &status["files"][0]["installs"][0]["added"];
        assert_eq!(added["applied"], 1, "{status:#}");
        assert_eq!(added["already_found"], 1, "{status:#}");
    }

    #[test]
    #[ignore = "runs package code in Docker"]
    fn the_sandbox_keeps_package_code_in() {
        let _turn = turn();
        let repo = Repo::new();
        let outside = tempfile::tempdir().unwrap();
        write_file(&outside.path().join("secret.txt"), "secret");
        std::os::unix::fs::symlink(outside.path(), repo.root.path().join("node_modules/linked"))
            .unwrap();
        // Each attempt that works is an error, and an error writes no file.
        let driver = format!(
            r#"
import dep from "dep";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import {{ spawn }} from "node:child_process";
const got = [];
const attempt = (what, run) => {{ try {{ run(); got.push(what); }} catch {{}} }};
for (const path of ["/work/node_modules/dep/index.js", "/work/driver.mjs", "/recorder.mjs", "/work/new", "/new"]) {{
  attempt(`write ${{path}}`, () => fs.writeFileSync(path, "x"));
}}
attempt("follow a link", () => fs.readFileSync("/work/node_modules/linked/secret.txt"));
attempt("read the host", () => fs.readFileSync({secret:?}));
attempt("docker", () => fs.statSync("/var/run/docker.sock"));
if (JSON.stringify(process.env).includes("secret")) got.push("environment");
if (process.getuid() === 0) got.push("root");
if (!/^CapEff:\s*0+$/m.test(fs.readFileSync("/proc/self/status", "utf8"))) got.push("capabilities");
const names = Object.keys(os.networkInterfaces()).filter((name) => name !== "lo");
if (names.length) got.push("network interface");
await new Promise((done) => {{
  const socket = net.connect(53, "192.0.2.1", () => {{ got.push("network"); done(); }});
  socket.on("error", done);
}});
spawn("sleep", ["300"], {{ detached: true, stdio: "ignore" }}).unref();
dep.direct(1);
if (got.length) throw new Error(`got out: ${{got.join(", ")}}`);
"#,
            secret = outside.path().join("secret.txt"),
        );
        record(&repo, &driver).success();
        assert_eq!(containers(), "", "no container is left");
    }

    #[test]
    #[ignore = "runs package code in Docker"]
    fn a_run_that_fails_writes_nothing() {
        let _turn = turn();
        for (driver, reason) in [
            (
                "import dep from 'dep';\ndep.direct(1);\nthrow new Error('made up');\n",
                "the driver, line 3: made up",
            ),
            (
                "import dep from 'dep';\nimport fs from 'node:fs';\ndep.direct(1);\nfor (;;) try { fs.writeSync(1, 'x'.repeat(65536)); } catch {}\n",
                "wrote more than",
            ),
            (
                "import dep from 'dep';\nimport fs from 'node:fs';\ndep.direct(1);\nfor (;;) try { fs.writeSync(2, 'x'.repeat(65536)); } catch {}\n",
                "wrote more than",
            ),
            (
                "import dep from 'dep';\ndep.direct(1);\nprocess.kill(process.pid, 'SIGKILL');\n",
                "did not finish",
            ),
            ("import 'missing';\n", "missing"),
            ("", "made no call"),
        ] {
            let repo = Repo::new();
            record(&repo, driver)
                .code(1)
                .stderr(predicate::str::contains(reason));
            assert!(
                !repo.root.path().join(".polint/corrections").exists(),
                "{driver}"
            );
            assert_eq!(containers(), "", "{driver}");
        }
    }

    /// The engine of Node lists a function that waits for a promise as if it had
    /// called what runs next.
    #[test]
    #[ignore = "runs package code in Docker"]
    fn a_function_that_waits_is_not_a_caller() {
        let _turn = turn();
        let repo = Repo::new();
        repo.install(
            "1.0.0",
            "\
function reply(value) { return { items: [value] }; }
function each(value) { return value; }
function now() { return 1; }
async function run(promise) { now(); return (await promise.then(reply)).items.map(each); }
module.exports = { run };
",
        );
        record(
            &repo,
            "import dep from 'dep';\nawait dep.run(Promise.resolve(1));\n",
        )
        .success();
        let path = repo
            .root
            .path()
            .join(".polint/corrections/dep@1.0.0.recorded.json");
        let file: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let mut edges = file["added"]
            .as_array()
            .unwrap()
            .iter()
            .map(|edge| {
                let kind = edge["kind"].as_str().unwrap_or("call");
                format!("{kind} {}", edge["target"]["function"].as_str().unwrap())
            })
            .collect::<Vec<_>>();
        edges.sort();
        assert_eq!(edges, ["call now", "callback each"], "{file:#}");
    }

    #[test]
    #[ignore = "runs package code in Docker"]
    fn the_driver_gets_the_copy_it_is_for() {
        let _turn = turn();
        let repo = Repo::new();
        let nested = "node_modules/outer/node_modules/dep";
        repo.write(
            &format!("{nested}/package.json"),
            r#"{"name":"dep","version":"2.0.0","main":"index.js"}"#,
        );
        repo.write(
            &format!("{nested}/index.js"),
            "function two() { return 2; }\nmodule.exports = { run() { return two(); } };\n",
        );
        repo.write("driver.cjs", "require('dep').run();\n");
        repo.polint(&["corrections", "create", nested, "--driver", "driver.cjs"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Recorded dep@2.0.0"));
    }
}
