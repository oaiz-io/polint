//! Oracle tests for the single-pass Go syntax extractor.
//!
//! Every Go file is parsed once and both extractors run on the same tree: the
//! production single-pass extractor and the multi-pass reference in
//! [`super::multi_pass_reference`]. Each fact family must come out identical,
//! in the same order, because fact order fixes ids, cache digests, and rule
//! output.

use super::multi_pass_reference;
use crate::analysis_api::{CachedFileFacts, FactDatabase};
use crate::go::local_db::LocalFactDb;
use serde::Serialize;
use std::path::{Path, PathBuf};
use tree_sitter::{Node, Parser, Tree};

#[derive(Default)]
struct Comparison {
    files: usize,
    files_with_syntax_errors: usize,
    facts: usize,
    families: std::collections::BTreeMap<&'static str, usize>,
    differences: Vec<String>,
}

impl Comparison {
    fn report(&self, label: &str) -> String {
        let families = self
            .families
            .iter()
            .map(|(family, count)| format!("{family}={count}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{label}: compared {} files ({} with syntax errors), {} facts [{families}]",
            self.files, self.files_with_syntax_errors, self.facts
        )
    }

    fn assert_no_differences(&self, label: &str) {
        assert!(
            self.differences.is_empty(),
            "{}\n{} difference(s) between the single-pass and multi-pass extractors:\n{}",
            self.report(label),
            self.differences.len(),
            self.differences.join("\n")
        );
    }
}

fn parse(source: &str) -> Tree {
    let mut parser = Parser::new();
    parser
        .set_language(&crate::go::grammar::language())
        .expect("Go grammar loads");
    parser.parse(source, None).expect("tree-sitter parses")
}

fn extract_with(
    relative_path: &str,
    source: &str,
    root: Node<'_>,
    extract: fn(&mut dyn FactDatabase, crate::internal_core::FileId, &str, Node<'_>),
) -> CachedFileFacts {
    let mut db = LocalFactDb::new();
    let file = db.add_file(
        PathBuf::from(relative_path),
        relative_path.to_string(),
        source.to_string(),
    );
    extract(&mut db, file, source, root);
    db.facts_for_file(file)
}

fn compare_family<T: Serialize>(
    comparison: &mut Comparison,
    relative_path: &str,
    family: &'static str,
    single_pass: &[T],
    reference: &[T],
) {
    *comparison.families.entry(family).or_default() += single_pass.len();
    comparison.facts += single_pass.len();
    let single_pass = single_pass
        .iter()
        .map(|fact| serde_json::to_string(fact).expect("fact serializes"))
        .collect::<Vec<_>>();
    let reference = reference
        .iter()
        .map(|fact| serde_json::to_string(fact).expect("fact serializes"))
        .collect::<Vec<_>>();
    if single_pass == reference {
        return;
    }
    let mut lines = vec![format!(
        "{relative_path}: {family} differ (single-pass {} facts, reference {} facts)",
        single_pass.len(),
        reference.len()
    )];
    for index in 0..single_pass.len().max(reference.len()) {
        let new = single_pass.get(index);
        let old = reference.get(index);
        if new == old {
            continue;
        }
        lines.push(format!(
            "  [{index}]\n    single-pass: {}\n    reference:   {}",
            new.map_or("<missing>", String::as_str),
            old.map_or("<missing>", String::as_str)
        ));
    }
    comparison.differences.push(lines.join("\n"));
}

fn error_node_identity(node: Option<Node<'_>>) -> Option<(String, usize, usize)> {
    node.map(|node| (node.kind().to_string(), node.start_byte(), node.end_byte()))
}

fn compare_file(comparison: &mut Comparison, relative_path: &str, source: &str) {
    let tree = parse(source);
    let root = tree.root_node();
    if crate::go::grammar::syntax_too_deep(root) {
        return;
    }
    comparison.files += 1;
    if root.has_error() {
        comparison.files_with_syntax_errors += 1;

        let single_pass = error_node_identity(super::first_error_node(root));
        let reference = error_node_identity(multi_pass_reference::first_error_node(root));
        if single_pass != reference {
            comparison.differences.push(format!(
                "{relative_path}: parser error anchor differs (single-pass {single_pass:?}, reference {reference:?})"
            ));
        }
    }

    let single_pass = extract_with(
        relative_path,
        source,
        root,
        super::extract_go_file_facts_single_pass,
    );
    let reference = extract_with(
        relative_path,
        source,
        root,
        multi_pass_reference::extract_go_file_facts_multi_pass,
    );

    let path = relative_path;
    compare_family(
        comparison,
        path,
        "packages",
        &single_pass.packages,
        &reference.packages,
    );
    compare_family(
        comparison,
        path,
        "imports",
        &single_pass.imports,
        &reference.imports,
    );
    compare_family(
        comparison,
        path,
        "string_literals",
        &single_pass.string_literals,
        &reference.string_literals,
    );
    compare_family(
        comparison,
        path,
        "functions",
        &single_pass.functions,
        &reference.functions,
    );
    compare_family(
        comparison,
        path,
        "branches",
        &single_pass.branches,
        &reference.branches,
    );
    compare_family(
        comparison,
        path,
        "tests",
        &single_pass.tests,
        &reference.tests,
    );
    compare_family(
        comparison,
        path,
        "go_types",
        &single_pass.go_types,
        &reference.go_types,
    );
    // The Go adapter never produces these families; a row here is a regression.
    compare_family(
        comparison,
        path,
        "coverage",
        &single_pass.coverage,
        &reference.coverage,
    );
    compare_family(
        comparison,
        path,
        "ts_components",
        &single_pass.ts_components,
        &reference.ts_components,
    );
    compare_family(
        comparison,
        path,
        "ts_classes",
        &single_pass.ts_classes,
        &reference.ts_classes,
    );
    compare_family(
        comparison,
        path,
        "jsx_attributes",
        &single_pass.jsx_attributes,
        &reference.jsx_attributes,
    );
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root resolves")
}

/// Directory names that hold third-party code copied into the tree.
fn is_vendored_dir(name: &str) -> bool {
    matches!(name, "vendor" | "third_party" | "node_modules" | ".git")
}

fn repo_go_files(root: &Path) -> Vec<PathBuf> {
    let mut files = ignore::WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .require_git(false)
        .filter_entry(|entry| {
            !(entry.file_type().is_some_and(|kind| kind.is_dir())
                && entry.file_name().to_str().is_some_and(is_vendored_dir))
        })
        .build()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .map(ignore::DirEntry::into_path)
        .filter(|path| path.extension().is_some_and(|extension| extension == "go"))
        .collect::<Vec<_>>();
    files.sort();
    files
}

#[test]
fn go_single_pass_matches_reference_on_every_repo_go_file() {
    let root = repo_root();
    let files = repo_go_files(&root);
    let mut comparison = Comparison::default();
    for path in &files {
        let Ok(source) = std::fs::read_to_string(path) else {
            continue;
        };
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        compare_file(&mut comparison, &relative, &source);
    }
    eprintln!("{}", comparison.report("repository Go files"));
    assert!(
        comparison.files >= 100,
        "expected the repository walk to reach the checked-in Go fixtures; {}",
        comparison.report("repository Go files")
    );
    comparison.assert_no_differences("repository Go files");
}

/// Hand-written files aimed at the constructs where a single cursor pass with
/// a frame stack can diverge from per-family walks: nested function scopes,
/// import and type contexts, branch obligations, test evidence, and parse
/// trees with `ERROR` and `MISSING` nodes.
const RISKY_CORPUS: &[(&str, &str)] = &[
    (
        "corpus/closures.go",
        r#"package corpus

import (
	"errors"
	"fmt"
	str "strings"
	. "math"
	_ "embed"
)

var handler = func(x int) error {
	if x > 0 && x < 10 || x == 42 {
		return fmt.Errorf("bad %d", x)
	}
	return nil
}

var table = []struct {
	name string
	want int
}{{name: "first", want: 1}, {"second", 2}}

func Outer(values []int) (int, error) {
	total := 0
	apply := func(v int) (int, error) {
		inner := func() bool { return str.HasPrefix("ab", "a") && v > 0 }
		if inner() {
			return v, nil
		}
		switch {
		case v < 0:
			return 0, errors.New("negative")
		default:
			fmt.Println("zero")
		}
		return 0, nil
	}
	for _, v := range values {
		n, err := apply(v)
		if err != nil {
			return 0, err
		}
		total += n
	}
	go func() { fmt.Println(Sqrt(4)) }()
	defer func() {
		if r := recover(); r != nil {
			fmt.Println("recovered", r)
		}
	}()
	return total, nil
}

func (r *Repo) Load(ctx context.Context, id string) (*Item, error) {
	row := r.db.QueryRow(ctx, `SELECT id FROM items WHERE id = $1`, id)
	var item Item
	if err := row.Scan(&item.ID); errors.Is(err, ErrNoRows) {
		return nil, ErrNotFound
	} else if err != nil {
		return nil, fmt.Errorf("load %s: %w", id, err)
	}
	return &item, nil
}

func (Repo) value() {}

func (r Repo[T]) generic() T { var zero T; return zero }

func (r *Pair[K, V]) Put(key K, value V) { r.m[key] = value }
"#,
    ),
    (
        "corpus/types.go",
        r#"package corpus

type Item struct {
	ID   string `json:"id" db:"id"`
	Meta struct {
		Tags  []string
		Inner struct{ Deep bool }
	}
}

type (
	Grouped struct{ A int }
	GroupedIface interface {
		Method() error
		fmt.Stringer
	}
	Alias = Item
	Named Item
)

type Number interface {
	~int | ~int64 | float64
}

type Pair[K comparable, V any] struct {
	m map[K]V
}

type List[T any] = []T

type Ptr *struct{ X int }

type Qualified pkg.Remote

type Inst Pair[string, int]

type Fn func(struct{ In int }) struct{ Out int }

var anon struct{ Z int }

var holder = struct {
	Name string
}{Name: "holder"}

func locals() {
	type local struct{ L int }
	type localAlias = struct{ M int }
	type (
		g1 struct{ N int }
		g2 int
	)
	var v struct{ P int }
	_ = v
	_ = local{}
}
"#,
    ),
    (
        "corpus/control.go",
        r#"package corpus

func control(ch chan int, done <-chan struct{}, v any) error {
outer:
	for i := 0; i < 10; i++ {
		for j := range 3 {
			if j == i {
				continue outer
			}
			if j > i {
				break outer
			}
		}
	}
	for {
		select {
		case x := <-ch:
			if x < 0 {
				return errBad
			}
		case ch <- 1:
		case <-done:
			return nil
		default:
		}
		break
	}
	switch x := v.(type) {
	case int, int64:
		_ = x
	case error:
		return x
	case nil:
	default:
		return fmt.Errorf("unexpected %T", v)
	}
	switch y := compute(); y {
	case 1, 2:
		goto end
	case map[string]int{"a": 1}["a"]:
		fallthrough
	default:
	}
	switch {
	case err != nil:
		return err
	}
end:
	for key, value := range map[string]int{"k": 1} {
		_, _ = key, value
	}
	return nil
}

func noBody()

func shadow() (err error) {
	if err = do(); err != nil {
		return
	}
	return err
}
"#,
    ),
    (
        "corpus/payment_test.go",
        r#"package corpus

import (
	"testing"

	"github.com/stretchr/testify/assert"
	"github.com/stretchr/testify/require"
)

func TestPayment(t *testing.T) {
	cases := []struct {
		name    string
		amount  int
		wantErr bool
	}{
		{name: "allowed small amount", amount: 1},
		{name: "denied invalid amount", amount: -1, wantErr: true},
		{
			name:   "nested case",
			amount: 2,
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := Pay(tc.amount)
			if err != nil {
				t.Fatalf("Pay(%d) failed: %v", tc.amount, err)
			}
			t.Run("inner subtest", func(t *testing.T) {
				require.NoError(t, err)
			})
		})
	}
	t.Run("literal name", func(t *testing.T) {
		got, want := 1, 1
		if got != want {
			t.Errorf("got %d", got)
		}
		assert.Equal(t, got, want)
	})
	matrix := [...]struct{ in, out string }{{in: "a", out: "b"}}
	_ = matrix
	helper := func(t *testing.T) { t.Error("nil helper error") }
	_ = helper
}

func TestNoParam() {}

func TestTwoParams(t *testing.T, extra int) {}

func Test_snake(tt *testing.T) { tt.Fatal("fail") }

func BenchmarkPay(b *testing.B) {
	for i := 0; i < b.N; i++ {
		Pay(i)
	}
}

func FuzzPay(f *testing.F) { f.Add(1) }

func (s *Suite) TestMethod(t *testing.T) { t.Error("not a test entry") }

func TestWrongType(t *testing.B) {}

func helperNotTest(t *testing.T) {}
"#,
    ),
    (
        "corpus/broken_imports.go",
        r#"package corpus

import "fmt" "os"

import (
	"errors"
	bad "unterminated
	x "valid/path"
	garbage ) ( "more"
)

import alias

func usesImports() {
	import "inner"
	fmt.Println("inside", errors.New("e"))
}
"#,
    ),
    (
        "corpus/broken_types.go",
        r#"package corpus

type Unclosed struct {
	A int
	B struct { C string

func afterBrokenType() {
	type Inner struct{ D int
	call("x")
}

type ( Half struct{ E int }
	type Other struct{ F int }

type Missing

type = struct{ G int }
"#,
    ),
    (
        "corpus/broken_functions.go",
        r#"package corpus

func outerUnclosed(x int) error {
	if x > 0 {
		helper("outer")

func nestedByError(y int) error {
	switch y {
	case 1:
		return errors.New("one")
	}
	other("nested")
	return nil
}

func (r *Recv) method( {
	r.call()
}

func generic[T any](v T) T {
	for _, item := range []T{v} {
		if any(item) == nil || false {
			return item
		}
	}
	return v
}

func trailing() {
	select {
	case <-ch:
	default
	}
	x := struct{ A int }{A: 1
}
"#,
    ),
    (
        "corpus/broken_test.go",
        r#"package corpus

import "testing"

func TestBroken(t *testing.T) {
	cases := []struct{ name string }{
		{name: "err case"},
		{name: "unterminated
	}
	t.Run("sub", func(t *testing.T) {
		if err == nil {
			t.Fatal("nil")
		}

func TestAfterBroken(t *testing.T) {
	assert.True(t, ok)
}
"#,
    ),
    (
        "corpus/no_package.go",
        r#"// A file with no package clause and stray tokens.
import "fmt"

func lonely() { fmt.Println("lonely") }

package late
"#,
    ),
    ("corpus/empty.go", ""),
    ("corpus/package_only_test.go", "package corpus_test\n"),
    (
        "corpus/nested_declarations.go",
        r#"package corpus

func unclosedIf() {
	if x {
}

func recoveredAsLiteral() {
	if y { c() }
}

func blockWrapped() {
	{
	func (r R) method() { if q { c() } }
	}
	d()
}

func mapKey() {
	x := map[string]int{
		func b() int { return 1 }: 2,
	}
}
"#,
    ),
    (
        "corpus/orphan_type_specs.go",
        r#"package corpus

func a() {
	type (
		T struct{ A int }
		import "x"
	)
	type U struct { B int } )
}

type (
	V struct{ C int }
	func z() {}
)

type struct { D int }

type = struct{ E int }

var x = type W struct{ F int }
"#,
    ),
    (
        "corpus/orphan_import_spec.go",
        r#"package corpus

import (
	"a"
	func f() { g() }
)
"#,
    ),
    (
        "corpus/import_in_body_test.go",
        r#"package corpus

import "testing"

func TestImportInBody(t *testing.T) {
	import "fail"
}

func TestImportInBodyGrouped(t *testing.T) {
	x := 1
	import (
		err "denied"
	)
	t.Error("x")
}

func TestAfter(t *testing.T) { t.Run("n", nil) }
"#,
    ),
    (
        "corpus/split_struct_table_test.go",
        "package corpus\n\nfunc TestSplitStruct(t *testing.T) {\n\tcases := []str uct{ {name: \"a\"}, {name: \"b\"} }\n\tmore := []stru\nct{ {name: \"c\"} }\n\ttabbed := []str\u{0B}uct{ {name: \"d\"} }\n\t_, _, _ = cases, more, tabbed\n}\n",
    ),
    (
        "corpus/vertical_tab.go",
        "package corpus\n\nfunc verticalTab(s string) error {\n\tif s == \"a\u{0B}b\" {\n\t\treturn errors.New(\"x\")\n\t}\n\tswitch s {\n\tcase \"c\u{0B}d\":\n\t}\n\tm[\"k\u{0B}v\"]()\n\treturn nil\n}\n",
    ),
];

#[test]
fn go_single_pass_matches_reference_on_risky_constructs() {
    let mut comparison = Comparison::default();
    for (path, source) in RISKY_CORPUS {
        compare_file(&mut comparison, path, source);
    }
    eprintln!("{}", comparison.report("risky Go corpus"));
    assert_eq!(comparison.files, RISKY_CORPUS.len());
    assert!(
        comparison.files_with_syntax_errors >= 9,
        "the corpus must exercise parse trees with ERROR and MISSING nodes; {}",
        comparison.report("risky Go corpus")
    );
    for family in [
        "packages",
        "imports",
        "string_literals",
        "functions",
        "branches",
        "tests",
        "go_types",
    ] {
        assert!(
            comparison.families.get(family).copied().unwrap_or(0) > 0,
            "the corpus must produce {family} facts; {}",
            comparison.report("risky Go corpus")
        );
    }
    comparison.assert_no_differences("risky Go corpus");
}
