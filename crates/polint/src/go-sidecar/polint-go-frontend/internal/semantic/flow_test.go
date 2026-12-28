package semantic

import (
	"fmt"
	"strings"
	"testing"
)

const flowFixture = `package flow

type carrier struct{ field string }

type store interface{ Save(value string) }

type memory struct{ last string }

func (m *memory) Save(value string) { m.last = value }

func sink(value string) {}

func clean(value string) string { return "safe" }

func carry(value string) string { return value }

func fields(token string) {
	c := carrier{field: token}
	sink(c.field)
}

func helpers(token string) string {
	return carry(token) + clean(token)
}

func closures(token string) {
	run := func() { sink(token) }
	run()
}

func dispatch(s store, token string) {
	s.Save(token)
}

func maps(token string) map[string]string {
	values := map[string]string{}
	values["key"] = token
	return values
}

func dead(token string) {
	if false {
		sink(token)
	}
}

func use() {
	dispatch(&memory{}, "x")
}
`

func emitFlowFixture(t *testing.T) map[string]*flowBody {
	t.Helper()
	root := writeFixture(t, map[string]string{
		"go.mod":  "module example.test/flow\n\ngo 1.24\n",
		"flow.go": flowFixture,
	})
	rows, err := Emit(Config{Root: root, ModuleRoots: []string{"."}, Patterns: []string{"./..."}, Dataflow: true})
	if err != nil {
		t.Fatalf("Emit failed: %v", err)
	}
	bodies := make(map[string]*flowBody)
	for _, row := range rowsOfKind(rows, "flow_body") {
		body, ok := row["flow"].(*flowBody)
		if !ok {
			t.Fatalf("flow_body row without a body: %v", row)
		}
		bodies[row["function"].(string)] = body
	}
	return bodies
}

// render prints a body's statements with slots named by the body's names and
// constants by their text, so a test reads like the program.
func render(body *flowBody) []string {
	names := make(map[int]string)
	for _, name := range body.Names {
		names[name.Slot] = name.Name
	}
	for _, global := range body.Globals {
		names[global.Slot] = "&" + global.Name
	}
	operand := func(slot int) string {
		if slot < 0 {
			return fmt.Sprintf("%q", body.Consts[-1-slot])
		}
		if name, ok := names[slot]; ok {
			return name
		}
		return fmt.Sprintf("t%d", slot)
	}
	ref := func(encoded int) string {
		if encoded == 0 {
			return "_"
		}
		return operand(encoded - 1)
	}
	var out []string
	for _, stmt := range body.Stmts {
		var line string
		switch stmt.Op {
		case "copy":
			line = fmt.Sprintf("%s = %s", ref(stmt.Dst), operand(stmt.A))
		case "load":
			line = fmt.Sprintf("%s = %s.%s", ref(stmt.Dst), operand(stmt.A), stmt.Step)
		case "addr":
			line = fmt.Sprintf("%s = &%s.%s", ref(stmt.Dst), operand(stmt.A), stmt.Step)
		case "store":
			target := "*" + operand(stmt.A)
			if stmt.Step != "" {
				target = operand(stmt.A) + "." + stmt.Step
			}
			line = fmt.Sprintf("%s <- %s", target, operand(stmt.B))
		case "alloc":
			line = fmt.Sprintf("%s = alloc", ref(stmt.Dst))
		case "closure":
			args := make([]string, len(stmt.Args))
			for i, arg := range stmt.Args {
				args[i] = operand(arg)
			}
			line = fmt.Sprintf("%s = closure %s [%s]", ref(stmt.Dst), stmt.Fn, strings.Join(args, ", "))
		case "call":
			args := make([]string, len(stmt.Args))
			for i, arg := range stmt.Args {
				args[i] = operand(arg)
			}
			callee := strings.Join(stmt.Callees, "|")
			if stmt.Builtin != "" {
				callee = "builtin " + stmt.Builtin
			}
			line = fmt.Sprintf("%s = call %s %s(%s)", ref(stmt.Dst), stmt.Algorithm, callee, strings.Join(args, ", "))
			if stmt.FV != 0 {
				line += " fv=" + ref(stmt.FV)
			}
		case "ret":
			args := make([]string, len(stmt.Args))
			for i, arg := range stmt.Args {
				args[i] = operand(arg)
			}
			line = "return " + strings.Join(args, ", ")
		default:
			line = stmt.Op
		}
		out = append(out, line)
	}
	return out
}

func TestFlowBodiesDescribeEachValueMove(t *testing.T) {
	bodies := emitFlowFixture(t)
	cases := map[string][]string{
		// The local is a memory cell (its field is addressed); the composite
		// literal is built in a cell of its own and copied in.
		"example.test/flow.fields": {
			"c = alloc",
			"complit = alloc",
			"t3 = &complit.*.f:field",
			"*t3 <- token",
			"t4 = complit.*",
			"*c <- t4",
			"t5 = &c.*.f:field",
			"t6 = t5.*",
			"t7 = call static example.test/flow.sink(t6)",
			"return ",
		},
		"example.test/flow.helpers": {
			"t1 = call static example.test/flow.carry(token)",
			"t2 = call static example.test/flow.clean(token)",
			"t3 = t1",
			"t3 = t2",
			"return t3",
		},
		// A captured parameter moves to a heap cell the closure binds; calling
		// the closure through its variable is value flow.
		"example.test/flow.closures": {
			"t1 = alloc",
			"*t1 <- token",
			"t2 = closure example.test/flow.closures$1 [t1]",
			"t3 = call vta example.test/flow.closures$1() fv=t2",
			"return ",
		},
		"example.test/flow.dispatch": {
			"t2 = call vta (*example.test/flow.memory).Save(s, token)",
			"return ",
		},
		"example.test/flow.maps": {
			"t1 = alloc",
			`t1.[] <- "key"`,
			"t1.[] <- token",
			"return t1",
		},
		"example.test/flow.dead": {
			"return ",
		},
	}
	for name, want := range cases {
		body := bodies[name]
		if body == nil {
			t.Fatalf("no flow body for %s; have %d bodies", name, len(bodies))
		}
		got := render(body)
		if strings.Join(got, "\n") != strings.Join(want, "\n") {
			t.Errorf("%s:\n%s\nwant:\n%s", name, strings.Join(got, "\n"), strings.Join(want, "\n"))
		}
	}
	closure := bodies["example.test/flow.closures$1"]
	if closure == nil || len(closure.Free) != 1 {
		t.Fatalf("the closure body has its free variable: %+v", closure)
	}
	if got := strings.Join(render(closure), "\n"); got != "t1 = token.*\nt2 = call static example.test/flow.sink(t1)\nreturn " {
		t.Errorf("closure body:\n%s", got)
	}
}

// Without --dataflow no flow body is emitted.
func TestFlowBodiesOnlyOnRequest(t *testing.T) {
	root := writeFixture(t, map[string]string{
		"go.mod":  "module example.test/flow\n\ngo 1.24\n",
		"flow.go": flowFixture,
	})
	rows, err := Emit(Config{Root: root, ModuleRoots: []string{"."}, Patterns: []string{"./..."}, CallGraph: true})
	if err != nil {
		t.Fatalf("Emit failed: %v", err)
	}
	if bodies := rowsOfKind(rows, "flow_body"); len(bodies) != 0 {
		t.Fatalf("flow bodies without --dataflow: %d", len(bodies))
	}
}

// Each slot carries the kind of value its type holds, so a query can declare
// contexts, booleans or numbers unable to carry what it tracks, and the solver
// knows what no callee can change.
func TestFlowBodiesClassifySlotsByValueKind(t *testing.T) {
	root := writeFixture(t, map[string]string{
		"go.mod": "module example.test/kinds\n\ngo 1.24\n",
		"kinds.go": `package kinds

import (
	"context"
	"time"
)

type level int

func kinds(ctx context.Context, ok bool, n int, d time.Duration, l level, s string, p *int, a []any, b []int, v any, e error) {}

func plain(p struct{ a *int }) struct{ a *int } { return p }
`,
	})
	rows, err := Emit(Config{Root: root, ModuleRoots: []string{"."}, Patterns: []string{"./..."}, Dataflow: true})
	if err != nil {
		t.Fatalf("Emit failed: %v", err)
	}
	bodies := make(map[string]*flowBody)
	for _, row := range rowsOfKind(rows, "flow_body") {
		bodies[row["function"].(string)] = row["flow"].(*flowBody)
	}
	kinds := bodies["example.test/kinds.kinds"]
	if kinds == nil {
		t.Fatalf("no flow body for kinds: %v", bodies)
	}
	var got strings.Builder
	for _, slot := range kinds.Params {
		got.WriteByte(kinds.Classes[slot])
	}
	if got.String() != "cbnnns*pla." {
		t.Errorf("parameter classes = %q, want %q", got.String(), "cbnnns*pla.")
	}
	if plain := bodies["example.test/kinds.plain"]; plain == nil || plain.Classes != "" {
		t.Errorf("a body without classed slots omits its classes: %+v", plain)
	}
}

// A body SSA synthesizes belongs to the package of the function it stands for.
func TestFlowBodiesOfSynthesizedFunctionsNameTheirPackage(t *testing.T) {
	root := writeFixture(t, map[string]string{
		"go.mod": "module example.test/wrap\n\ngo 1.24\n",
		"wrap.go": `package wrap

type namer interface{ Name() string }

type inner struct{ name string }

func (i *inner) Name() string { return i.name }

type outer struct{ *inner }

func use(o outer) func() string {
	var n namer = o
	_ = n.Name()
	return o.Name
}
`,
	})
	rows, err := Emit(Config{Root: root, ModuleRoots: []string{"."}, Patterns: []string{"./..."}, Dataflow: true})
	if err != nil {
		t.Fatalf("Emit failed: %v", err)
	}
	synthesized := 0
	for _, row := range rowsOfKind(rows, "flow_body") {
		name := row["function"].(string)
		if row["package_path"] != "example.test/wrap" {
			t.Errorf("%s belongs to %q", name, row["package_path"])
		}
		if strings.Contains(name, "$bound") || strings.HasPrefix(name, "(example.test/wrap.outer)") {
			synthesized++
		}
	}
	if synthesized == 0 {
		t.Fatalf("the fixture has no synthesized body: %v", rowsOfKind(rows, "flow_body"))
	}
}

// A call through a function value whose one value SSA knows is resolved by value
// flow: its callsite row says so, and its flow statement is `vta`. A call that
// names its function or method is `static`.
func TestCallsThroughFunctionValuesAreMarked(t *testing.T) {
	root := writeFixture(t, map[string]string{
		"go.mod": "module example.test/values\n\ngo 1.24\n",
		"values.go": `package values

type holder struct{}

func (holder) method() {}

func target() {}

func direct() { target() }

func viaVariable() {
	run := target
	run()
}

func viaMethodValue() {
	run := holder{}.method
	run()
}

func viaMethod() { holder{}.method() }
`,
	})
	rows, err := Emit(Config{Root: root, ModuleRoots: []string{"."}, Patterns: []string{"./..."}, Dataflow: true})
	if err != nil {
		t.Fatalf("Emit failed: %v", err)
	}
	viaValue := make(map[string]bool)
	for _, row := range rowsOfKind(rows, "callsite") {
		if row["status"] != "resolved_static" {
			continue
		}
		caller := row["caller"].(string)
		marked, _ := row["via_value"].(bool)
		viaValue[caller] = viaValue[caller] || marked
	}
	want := map[string]bool{
		"example.test/values.direct":         false,
		"example.test/values.viaVariable":    true,
		"example.test/values.viaMethodValue": true,
		"example.test/values.viaMethod":      false,
	}
	for caller, marked := range want {
		got, ok := viaValue[caller]
		if !ok {
			t.Fatalf("no static callsite row for %s: %v", caller, viaValue)
		}
		if got != marked {
			t.Errorf("%s via_value = %v, want %v", caller, got, marked)
		}
	}
	algorithms := make(map[string]string)
	for _, row := range rowsOfKind(rows, "flow_body") {
		body := row["flow"].(*flowBody)
		for _, stmt := range body.Stmts {
			if stmt.Op == "call" && stmt.Algorithm != "" {
				algorithms[row["function"].(string)] = stmt.Algorithm
			}
		}
	}
	if algorithms["example.test/values.viaVariable"] != "vta" || algorithms["example.test/values.direct"] != "static" {
		t.Errorf("flow call algorithms: %v", algorithms)
	}
}

// flowOf emits the flow bodies of a package `p` with the given source.
func flowOf(t *testing.T, source string) map[string]*flowBody {
	t.Helper()
	root := writeFixture(t, map[string]string{
		"go.mod": "module example.test/p\n\ngo 1.24\n",
		"p.go":   "package p\n" + source,
	})
	rows, err := Emit(Config{Root: root, ModuleRoots: []string{"."}, Patterns: []string{"./..."}, Dataflow: true})
	if err != nil {
		t.Fatalf("Emit failed: %v", err)
	}
	bodies := make(map[string]*flowBody)
	for _, row := range rowsOfKind(rows, "flow_body") {
		bodies[strings.ReplaceAll(row["function"].(string), "example.test/p.", "")] = row["flow"].(*flowBody)
	}
	return bodies
}

// uncertain counts the stores and loads through an address that can move another
// value than the one they name.
func uncertain(body *flowBody) (count int) {
	for _, stmt := range body.Stmts {
		through := stmt.Op == "store" && stmt.Step == "" || stmt.Op == "load" && stmt.Step == "*"
		if through && !stmt.Certain {
			count++
		}
	}
	return count
}

// A move through memory is certain when no other store can come between, and only
// then.
func TestFlowMovesThroughMemoryAreCertainOnlyWhenNothingCanChangeThem(t *testing.T) {
	const kept = "type T struct{ v string }\nfunc use(*T) {}\n"
	const changed = kept + "func (t *T) set(s string) { t.v = s }\n"
	cases := []struct {
		name, source string
		certain      bool
	}{
		{"a field of a local", kept + "func f(s string) string { t := T{v: s}; return t.v }", true},
		{"a field that is set twice", kept + "func f(s string) string { t := T{v: s}; t.v = \"\"; return t.v }", false},
		{"a field set in a branch", kept + "func f(s string, b bool) string { t := T{}; if b { t.v = s }; return t.v }", false},
		{"a field read before it is set", kept + "func f(s string) (r string) { t := T{}; r = t.v; t.v = s; return }", false},
		{"a struct that is replaced", kept + "func f(s string) string { t := T{v: s}; p := &t; *p = T{}; return t.v }", false},
		{"a new object that is passed on", kept + "func f(s string) *T { t := &T{v: s}; use(t); return t }", true},
		{"a new object with a field that changes", changed + "func f(s string) *T { t := &T{v: s}; use(t); return t }", false},
		{"a field that never changes", kept + "func f(t *T) string { return t.v }", true},
		{"a field another function sets", changed + "func f(t *T) string { return t.v }", false},
		{"a field whose struct is replaced", kept + "func f(t *T) string { return t.v }\nfunc g(t *T) { *t = T{} }", false},
		{"a field whose address is passed on", kept + "func f(t *T) string { return t.v }\nfunc h(*string) {}\nfunc g(t *T) { h(&t.v) }", false},
		{"a field the library can fill", "import \"encoding/json\"\n" + kept + "func f(t *T) string { return t.v }\nfunc g(t *T) { json.Unmarshal(nil, t) }", false},
		{"a variable whose address is kept", "func f(s string) func() { t := s; r := &t; return func() { _ = *r } }", false},
		{"a pointer to text", "func f(p *string) string { return *p }", false},
	}
	for _, c := range cases {
		body := flowOf(t, c.source)["f"]
		if body == nil {
			t.Fatalf("%s: no body", c.name)
		}
		if got := uncertain(body) == 0; got != c.certain {
			t.Errorf("%s: certain %v, want %v\n%s", c.name, got, c.certain, strings.Join(render(body), "\n"))
		}
	}
}

func TestFlowMovesOfACapturedVariableAreCertainUntilItChanges(t *testing.T) {
	const source = `
func reads(s string) func() string { x := s; return func() string { return x } }
func writes(s string) func() string { x := s; return func() string { x = ""; return x } }
func later(s string) (f func() string) { x := s; f = func() string { return x }; x = ""; return }
`
	bodies := flowOf(t, source)
	for name, want := range map[string]bool{"reads$1": true, "writes$1": false, "later": false} {
		if got := uncertain(bodies[name]) == 0; got != want {
			t.Errorf("%s: certain %v, want %v", name, got, want)
		}
	}
}

// What a function without a body can call is written as calls after its own.
func TestFlowBodiesCallWhatTheLibraryIsGiven(t *testing.T) {
	const source = `
import (
	"fmt"
	"io"
	"slices"
	"strings"
)

type log struct{ last []byte }

func (l *log) Write(p []byte) (int, error) { l.last = p; return len(p), nil }
func (l *log) Other()                      {}

type plain struct{}

func literal(l []string) { slices.IndexFunc(l, func(s string) bool { return s == "" }) }
func param(l []string, f func(string) bool) { slices.IndexFunc(l, f) }
func object(s string) { fmt.Fprint(&log{}, s) }
func unknown(w io.Writer, s string) { fmt.Fprint(w, s) }
func none(s string) { fmt.Println(plain{}, s) }
func failed(err error, v any) { fmt.Println(err, v) }
type failure struct{}
func (failure) Error() string { return "" }
func fails() error { return failure{} }
func inside(s string) { fmt.Println([]any{s}, struct{ f failure }{}) }
func sequence(s string) { for v := range strings.SplitSeq(s, ",") { _ = v } }
`
	bodies := flowOf(t, source)
	assumed := func(name string) (calls []string) {
		for _, stmt := range bodies[name].Stmts {
			if stmt.Algorithm == "assumed" || stmt.Algorithm == "guess" {
				calls = append(calls, strings.Join(stmt.Callees, "|")+stmt.Iface)
			}
		}
		return calls
	}
	for name, want := range map[string]string{
		"literal":                              "example.test/p.literal$1",
		"param":                                "a function given to the library",
		"object":                               "library calls on *example.test/p.log as io.Writer",
		"unknown":                              "a method of io.Writer that fmt calls that can keep it",
		"none":                                 "",
		"failed":                               "a method of error that fmt calls, " + unseenObject + " that fmt calls",
		"inside":                               unseenObject + " that fmt calls",
		"sequence":                             "example.test/p.sequence$1",
		"library calls on *log as io.Writer":   "(*example.test/p.log).Write",
		"a method of io.Writer that fmt calls": "(*example.test/p.log).Write",
	} {
		if bodies[name] == nil {
			t.Fatalf("no body %q", name)
		}
		if got := strings.Join(assumed(name), ", "); got != want {
			t.Errorf("%s calls %q, want %q", name, got, want)
		}
	}
}

// A function that works on an object of its package is written as the method of that
// object, where the program gives the object something of its own.
func TestFlowBodiesUseTheDefaultObjectOfAPackage(t *testing.T) {
	const set = `
import (
	"bytes"
	"io"
	"log"
	"log/slog"
	"os"
)

var _, _, _, _ = io.Discard, os.Stderr, bytes.NewBuffer, slog.With
func use(s string) string { log.Print(s); return log.Prefix() }
func ask() *log.Logger { return log.Default() }
`
	for given, follows := range map[string]bool{
		"":                            false,
		"log.SetFlags(0)":             false,
		"log.SetOutput(os.Stderr)":    false,
		"log.SetOutput(io.Discard)":   false,
		"log.SetOutput(&b)":           true,
		"log.Default().SetOutput(&b)": true,
		"slog.SetDefault(slog.New(slog.NewTextHandler(&b, nil)))": true,
	} {
		bodies := flowOf(t, set+"func setup() { var b bytes.Buffer; _ = &b; "+given+" }\n")
		var methods []string
		for _, stmt := range bodies["use"].Stmts {
			if stmt.Implied {
				methods = append(methods, stmt.Callees...)
			}
		}
		want := ""
		if follows {
			want = "(*log.Logger).Print, (*log.Logger).Prefix"
		}
		if got := strings.Join(methods, ", "); got != want {
			t.Errorf("%q: the methods are %q, want %q", given, got, want)
		}
		if got := len(bodies["ask"].Globals) > 0; got != follows {
			t.Errorf("%q: log.Default reads the variable: %v, want %v", given, got, follows)
		}
	}
}

// Nothing is behind a value whose type has no place where the program stores something it
// reaches in another way.
func TestFlowBodiesSayWhatHasNothingBehindIt(t *testing.T) {
	bodies := flowOf(t, `
import "encoding/json"

type plain struct { Name string; Count int }
type fresh struct { Item *plain; Tags []string }
type given struct { Item *plain }
type open struct { Data any }

func decode(b []byte, v any) { json.Unmarshal(b, v) }
func one(b []byte) { var v plain; v.Name = "a"; decode(b, &v) }
func two(b []byte) { v := &fresh{Item: &plain{}}; v.Tags = make([]string, 1); decode(b, v) }
func three(b []byte) { var p plain; v := &given{Item: &p}; decode(b, v); _ = p.Name }
func four(b []byte) { var p plain; v := &open{Data: &p}; decode(b, v); _ = p.Name }
func five(b []byte, l []*plain) { decode(b, &l) }
`)
	for name, want := range map[string]bool{"one": true, "two": true, "three": false, "four": false, "five": false} {
		body := bodies[name]
		bare := make(map[int]bool)
		for _, slot := range body.Bare {
			bare[slot] = true
		}
		for _, stmt := range body.Stmts {
			if stmt.Op == "call" && len(stmt.Callees) == 1 && strings.HasSuffix(stmt.Callees[0], ".decode") {
				if got := bare[stmt.Args[1]]; got != want {
					t.Errorf("%s: nothing is behind the value: %v, want %v", name, got, want)
				}
			}
		}
	}
}
