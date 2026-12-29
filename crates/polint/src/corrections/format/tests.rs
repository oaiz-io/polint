use serde_json::{Value, json};

use super::*;

fn function(file: &str, name: &str) -> Value {
    json!({ "file": file, "function": name, "sha256": "a".repeat(64), "line": 3 })
}

fn edge(target: &str) -> Value {
    json!({
        "call": {
            "in": function("lib/a.js", "run"),
            "text": "hook()",
            "sha256": "b".repeat(64),
            "around": "c".repeat(64),
            "line": 4
        },
        "target": function("lib/b.js", target),
        "evidence": "Read both."
    })
}

fn review() -> Value {
    json!({
        "version": 1,
        "schema": CORRECTIONS_SCHEMA_URL,
        "polint": "0.1.0",
        "package": {
            "name": "@made-up/dep",
            "version": "1.2.3-beta.1+b",
            "digest": format!("files:{}", "d".repeat(64))
        },
        "made_by": { "review": { "who": "a reviewer" } },
        "added": [edge("save")],
        "rejected": [edge("load")]
    })
}

fn recording() -> Value {
    let mut file = review();
    file["made_by"] = json!({ "recording": {
        "driver": "driver.mjs", "driver_sha256": "e".repeat(64), "node": "v24.0.0"
    }});
    file["rejected"] = json!([]);
    file
}

fn parse(file: &Value) -> Result<CorrectionsFile, String> {
    CorrectionsFile::parse(file.to_string().as_bytes())
}

/// `file` with the value at `pointer` replaced.
fn with(mut file: Value, pointer: &str, value: Value) -> Value {
    let (parent, field) = pointer.rsplit_once('/').expect("a pointer");
    let parent = file.pointer_mut(parent).expect("the parent is there");
    match parent {
        Value::Array(items) => items[field.parse::<usize>().expect("an index")] = value,
        parent => parent[field] = value,
    }
    file
}

#[test]
fn a_file_reads_back_as_written() {
    for file in [review(), recording()] {
        let parsed = parse(&file).expect("the file is valid");
        assert_eq!(serde_json::to_value(&parsed).expect("serialize"), file);
    }
}

#[test]
fn the_file_name_says_the_package_the_version_and_the_maker() {
    assert_eq!(
        parse(&review()).unwrap().file_name(),
        "@made-up__dep@1.2.3-beta.1+b.reviewed.json"
    );
    assert_eq!(
        parse(&recording()).unwrap().file_name(),
        "@made-up__dep@1.2.3-beta.1+b.recorded.json"
    );
}

#[test]
fn a_file_with_anything_unexpected_is_not_used() {
    let target = "/added/0/target";
    let cases = [
        (with(review(), "/version", json!(2)), "newer polint"),
        (with(review(), "/version", json!(0)), "unknown format"),
        (with(review(), "/schema", json!("x")), "unknown schema"),
        (with(review(), "/extra", json!(1)), "unknown field"),
        (
            with(review(), "/added/0/call/in/extra", json!(1)),
            "unknown field",
        ),
        (
            with(review(), "/added/0/kind", json!("jump")),
            "unknown variant",
        ),
        (with(review(), "/made_by", json!({})), "expected value"),
        (
            with(review(), "/made_by/recording", json!({})),
            "expected value",
        ),
        (with(review(), "/made_by/review/who", json!(" ")), "blank"),
        (
            with(review(), "/added/0/evidence", json!(" \n")),
            "`evidence` is blank",
        ),
        (
            with(review(), "/added/0/evidence", json!(null)),
            "no evidence",
        ),
        (
            with(review(), "/added/0/evidence", json!("x".repeat(2_001))),
            "longer than 2000",
        ),
        (
            with(review(), "/added/0/call/text", json!("x".repeat(201))),
            "longer than 200",
        ),
        (
            with(review(), "/added/0/call/sha256", json!("B".repeat(64))),
            "not a SHA-256",
        ),
        (
            with(review(), &format!("{target}/copy"), json!(0)),
            "copy 0 of 1",
        ),
        (
            with(review(), &format!("{target}/copy"), json!(2)),
            "copy 2 of 1",
        ),
        (
            with(review(), "/package/digest", json!("d".repeat(64))),
            "package digest",
        ),
        (
            with(review(), "/package/version", json!("../1")),
            "not a package version",
        ),
        (
            with(review(), "/rejected/0/kind", json!("call")),
            "covers every kind",
        ),
        (
            with(recording(), "/rejected", json!([edge("load")])),
            "a recording rejects",
        ),
    ];
    for (file, expected) in cases {
        let error = parse(&file).expect_err(expected);
        assert!(error.contains(expected), "{error:?} says {expected:?}");
    }
}

#[test]
fn an_edge_stays_inside_its_package() {
    for path in [
        "/etc/passwd",
        "../other/index.js",
        "lib/../../other/index.js",
        "lib/./a.js",
        "lib//a.js",
        "",
        "lib\\a.js",
        "\\\\host\\share\\a.js",
        "C:/a.js",
        "lib/a.js\0",
        "node_modules/other/index.js",
        "lib/node_modules/other/index.js",
    ] {
        for end in ["/added/0/target/file", "/added/0/call/in/file"] {
            let error = parse(&with(review(), end, json!(path))).expect_err(path);
            assert!(error.contains("not a path inside the package"), "{error}");
        }
    }
}

#[test]
fn a_package_name_is_safe_in_a_path() {
    for name in ["dep", "@made-up/dep", "Dep.js", "a_b~c"] {
        assert_eq!(check_package_name(name), Ok(()), "{name}");
    }
    for name in [
        "",
        ".",
        "..",
        "../dep",
        "a/b",
        "@a",
        "@a/b/c",
        "@/b",
        "@a/..",
        "node_modules",
        "a\\b",
        "a\nb",
    ] {
        assert!(check_package_name(name).is_err(), "{name:?}");
    }
}

#[test]
fn an_edge_both_added_and_rejected_makes_the_file_invalid() {
    let mut opposite = edge("save");
    opposite["call"]["text"] = json!("written differently");
    opposite["call"]["line"] = json!(90);
    opposite["evidence"] = json!("Another reason.");
    let error = parse(&with(review(), "/rejected/0", opposite)).expect_err("both");
    assert!(error.contains("both added and rejected"), "{error}");
}

#[test]
fn a_repeated_field_is_refused() {
    let text = review()
        .to_string()
        .replacen("\"line\":4", "\"line\":4,\"line\":5", 1);
    let error = CorrectionsFile::parse(text.as_bytes()).expect_err("a duplicate field");
    assert!(error.contains("duplicate field"), "{error}");
}

fn write(root: &Path, name: &str, bytes: &[u8]) {
    let directory = root.join(CORRECTIONS_DIRECTORY);
    std::fs::create_dir_all(&directory).expect("create the directory");
    std::fs::write(directory.join(name), bytes).expect("write a file");
}

#[test]
fn files_load_in_name_order_and_a_bad_one_does_not_stop_the_others() {
    let temp = tempfile::tempdir().expect("tempdir");
    assert!(load(temp.path()).is_empty());
    write(temp.path(), "b.json", review().to_string().as_bytes());
    write(temp.path(), "a.json", b"{");
    write(temp.path(), "notes.txt", b"not read");
    let loaded = load(temp.path());
    let read = loaded
        .files
        .iter()
        .map(|file| (file.name.as_str(), file.content.is_ok()))
        .collect::<Vec<_>>();
    assert_eq!(
        read,
        [
            (".polint/corrections/a.json", false),
            (".polint/corrections/b.json", true)
        ]
    );
}

#[test]
fn an_empty_directory_is_as_good_as_none() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(temp.path().join(CORRECTIONS_DIRECTORY)).expect("create it");
    assert!(load(temp.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn links_are_not_followed() {
    let temp = tempfile::tempdir().expect("tempdir");
    let outside = temp.path().join("outside.json");
    std::fs::write(&outside, review().to_string()).expect("write");
    let root = temp.path().join("repo");
    write(&root, "real.json", review().to_string().as_bytes());
    std::os::unix::fs::symlink(&outside, root.join(CORRECTIONS_DIRECTORY).join("link.json"))
        .expect("link");
    let loaded = load(&root);
    assert!(loaded.files[0].content.is_err(), "{loaded:?}");
    assert!(loaded.files[1].content.is_ok(), "{loaded:?}");

    let linked = temp.path().join("linked");
    std::fs::create_dir_all(linked.join(".polint")).expect("create");
    std::os::unix::fs::symlink(
        root.join(CORRECTIONS_DIRECTORY),
        linked.join(CORRECTIONS_DIRECTORY),
    )
    .expect("link");
    assert!(load(&linked).refused.is_some());
}

#[test]
fn over_a_total_limit_no_file_is_used() {
    let temp = tempfile::tempdir().expect("tempdir");
    for file in 0..=MAX_FILES {
        write(temp.path(), &format!("{file}.json"), b"{}");
    }
    let loaded = load(temp.path());
    assert!(loaded.files.is_empty());
    assert!(loaded.refused.expect("refused").contains("256 files"));
}

#[test]
fn a_file_over_its_own_limit_is_not_used() {
    let temp = tempfile::tempdir().expect("tempdir");
    let large = vec![b' '; FILE_MAX_BYTES as usize + 1];
    write(temp.path(), "large.json", &large);
    let error = load(temp.path())
        .files
        .remove(0)
        .content
        .expect_err("large");
    assert!(error.contains("larger than"), "{error}");
}

#[test]
fn printed_text_stays_on_one_line_and_is_cut() {
    assert_eq!(printable("a\n\u{1b}[31mb", 80), "a\\n\\u{1b}[31mb");
    assert_eq!(printable("a\u{202e}b", 80), "a\\u{202e}b");
    assert_eq!(printable("grün 日本", 80), "grün 日本");
    assert_eq!(printable("abcdef", 3), "abc…");
}
