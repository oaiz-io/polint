package semantic

import (
	"go/token"
	"go/types"
	"sort"
	"strings"

	"golang.org/x/tools/go/ssa"
	"golang.org/x/tools/go/types/typeutil"
)

// A function the program has no body of can call what it is given: a function, or
// a method of an object it gets as an interface (`fmt.Fprintf` calls the `Write` of
// its writer and the `String` of what it prints). Such calls are written into the
// flow program as calls of the body that hands the values over. What the library
// passes on can be anything it was given.
//
// That needs the type of the object. A value that is only known by its interface can
// be any object with those methods, and to call them all would join every caller with
// every one of them. There the program says which methods it can be, and the solver
// reports the value when one of them matters.

// libraryMethods are the methods the library looks for on any object it gets, with how
// many parameters they have.
var libraryMethods = map[string]int{
	"String": 0, "Error": 0, "GoString": 0, "Format": 2, "LogValue": 0,
	"Unwrap": 0, "Is": 1, "As": 1, "Value": 0, "Scan": 1, "Set": 1,
	"MarshalJSON": 0, "MarshalText": 0, "MarshalBinary": 0, "MarshalXML": 2,
	"MarshalXMLAttr": 1, "GobEncode": 0, "AppendText": 1, "AppendBinary": 1,
	"UnmarshalJSON": 1, "UnmarshalText": 1, "UnmarshalBinary": 1,
	"UnmarshalXML": 2, "UnmarshalXMLAttr": 1, "GobDecode": 1,
	"Read": 1, "Write": 1, "WriteString": 1, "WriteTo": 1, "ReadFrom": 1,
	"Close": 0, "Flush": 0, "Len": 0, "Less": 2, "Swap": 2, "Push": 1, "Pop": 0,
}

// lookedFor are those of them a package looks for, where it is known to look for few.
// `fmt` calls no `Write` of what it prints.
var lookedFor = map[string]map[string]int{
	"fmt":           {"String": 0, "Error": 0, "GoString": 0, "Format": 2, "Scan": 2},
	"log":           {"String": 0, "Error": 0, "GoString": 0, "Format": 2},
	"errors":        {"Error": 0, "Unwrap": 0, "Is": 1, "As": 1},
	"encoding/json": {"MarshalJSON": 0, "MarshalText": 0, "UnmarshalJSON": 1, "UnmarshalText": 1, "Error": 0},
	"log/slog": {
		"String": 0, "Error": 0, "GoString": 0, "Format": 2, "LogValue": 0,
		"MarshalJSON": 0, "MarshalText": 0,
	},
}

// libraryCallers makes, for each kind of object given to the library, one body that
// calls the methods the library can call on it. The body of an interface has no
// caller: its name says what a call can come to.
type libraryCallers struct {
	prog    *ssa.Program
	cg      *callGraphAnalysis
	held    *heldValues
	keepers *keepers
	stores  *programStores
	// methods caches a type's methods with a body, by name.
	methods map[types.Type]map[string]*ssa.Function
	// objects are the types of the program with such methods, found on first use.
	objects []types.Type
	found   bool
	// bodies are the methods each body calls, by the body's name.
	bodies map[string][]string
	// keeps says of an interface what the methods of an object with it leave behind.
	keeps map[string]*kept
	// hides says of a type whether the library can find such an object in it.
	hides typeutil.Map
	// references says of a type whether its values refer to memory.
	references map[types.Type]bool
	program    map[*types.Package]bool
	// fills are the fields of library types that hold something of the program.
	fills  map[*types.Named][]libraryField
	filled bool
	// lends says which methods give back a list or a map.
	lends    map[string]bool
	defaults *defaults
	// templatesKeep says that a function a template can call keeps what it gets.
	templatesKeep bool
	// called are the functions a call of the library does not name, but can call.
	called map[string]bool
}

func newLibraryCallers(prog *ssa.Program, cg *callGraphAnalysis) *libraryCallers {
	return &libraryCallers{
		prog:       prog,
		cg:         cg,
		held:       newHeldValues(prog, cg),
		keepers:    newKeepers(cg),
		references: make(map[types.Type]bool),
		lends:      make(map[string]bool),
		called:     make(map[string]bool),
		methods:    make(map[types.Type]map[string]*ssa.Function),
		bodies:     make(map[string][]string),
		keeps:      make(map[string]*kept),
		program:    make(map[*types.Package]bool),
	}
}

// beforeAny is what a value was before it was made into a wider interface. An error
// that is printed is given as `any`; what it was says more.
func beforeAny(value ssa.Value) ssa.Value {
	for {
		changed, ok := value.(*ssa.ChangeInterface)
		if !ok {
			return value
		}
		value = changed.X
	}
}

// of says which methods of a value a library package can call: `calls` names the body
// that calls them when the type of the object is known, and `can` what they are when
// only an interface is. Both are "" when the program has no body of any. The library
// sees the interface it is given the object as, and no other method the object has.
func (l *libraryCallers) of(value ssa.Value, library string) (calls string, can unseenMethods) {
	given, ok := value.Type().Underlying().(*types.Interface)
	if !ok {
		return "", unseenMethods{}
	}
	as := " as " + canonicalTypeString(value.Type())
	value = beforeAny(value)
	if boxed, ok := value.(*ssa.MakeInterface); ok {
		name := canonicalTypeString(boxed.X.Type()) + as
		if l.body(libraryCalls+name, given, "", []types.Type{boxed.X.Type()}) {
			return libraryCalls + name, unseenMethods{}
		}
		return "", unseenMethods{}
	}
	known := value.Type().Underlying().(*types.Interface)
	if _, isConst := value.(*ssa.Const); isConst || known.NumMethods() == 0 {
		return "", unseenMethods{}
	}
	name := "a method of " + canonicalTypeString(value.Type())
	if given.NumMethods() > 0 && !types.Identical(given, known) {
		name += as
	}
	return "", l.unseen(name, given, library, l.implementing(known))
}

// unseenMethods are the methods that can be called on an object whose type is not known.
type unseenMethods struct {
	// name says what they are, or is "" when the program has no body of any, and it says
	// so when one of them can keep a value.
	name string
	// moves says that one can write a part of the object to another part.
	moves bool
}

// unseen are the methods a library package can call on one of some objects.
func (l *libraryCallers) unseen(name string, given *types.Interface, library string, objects []types.Type) unseenMethods {
	if lookedFor[library] == nil {
		library = ""
	} else {
		name += " that " + library + " calls"
	}
	if l.keeps[name] == nil {
		l.keeps[name] = &kept{}
		for _, typ := range objects {
			for _, method := range l.methodsOf(typ) {
				if canCall(method, given, library) {
					l.keeps[name].add(l.keepers.method(method))
				}
			}
		}
		l.body(name, given, library, objects)
	}
	if len(l.bodies[name]) == 0 {
		return unseenMethods{}
	}
	can := unseenMethods{name: name, moves: l.keeps[name].moves}
	if l.keeps[name].stays || l.keeps[name].leaves {
		// No body has this name, so it is reported whatever the question is.
		can.name += " that can keep it"
	}
	return can
}

func lends(fn *ssa.Function) bool {
	results := fn.Signature.Results()
	if results.Len() != 1 {
		return false
	}
	switch results.At(0).Type().Underlying().(type) {
	case *types.Map, *types.Slice:
		return true
	}
	return false
}

// driver names the methods that a call into `database/sql` can reach when the program
// has a driver of its own, or is "".
func (l *libraryCallers) driver(library string) string {
	if library != "database/sql" {
		return ""
	}
	const name = "a method of a database driver"
	if _, ok := l.bodies[name]; !ok {
		found := make(map[string]bool)
		for _, pkg := range l.prog.AllPackages() {
			if pkg.Pkg.Path() != "database/sql/driver" {
				continue
			}
			for _, declared := range pkg.Pkg.Scope().Names() {
				given, ok := pkg.Pkg.Scope().Lookup(declared).Type().Underlying().(*types.Interface)
				if !ok || declared == "Valuer" || given.NumMethods() == 0 {
					continue
				}
				for _, typ := range l.implementing(given) {
					for i := range given.NumMethods() {
						if fn := l.methodsOf(typ)[given.Method(i).Name()]; fn != nil {
							found[functionName(fn)] = true
						}
					}
				}
			}
		}
		l.bodies[name] = sortedKeys(found)
	}
	if len(l.bodies[name]) == 0 {
		return ""
	}
	return name + " that can keep it"
}

func canCall(fn *ssa.Function, given *types.Interface, library string) bool {
	looked := lookedFor[library]
	if looked == nil {
		looked = libraryMethods
	}
	method := fn.Object().Name()
	if params, ok := looked[method]; ok && params == fn.Signature.Params().Len() {
		return true
	}
	for i := range given.NumMethods() {
		if given.Method(i).Name() == method {
			return true
		}
	}
	return false
}

// body notes the methods of some objects that the library can call as those of a
// body, and says whether there are any.
func (l *libraryCallers) body(name string, given *types.Interface, library string, objects []types.Type) bool {
	methods, ok := l.bodies[name]
	if !ok {
		found := make(map[string]bool)
		for _, typ := range objects {
			for _, function := range l.methodsOf(typ) {
				if canCall(function, given, library) {
					found[functionName(function)] = true
					l.lends[functionName(function)] = lends(function)
				}
			}
		}
		methods = sortedKeys(found)
		l.bodies[name] = methods
	}
	return len(methods) > 0
}

// unseenObject is the body that calls the methods of every object the program makes
// into an interface. No call names it as a callee, which would join all of them. It
// says what a call can come to when the type of an object is not shown there.
const unseenObject = "a method of an object of unknown type"

// hidesObject says whether the library can find an object in a value whose methods
// the call does not show: an interface that can hold any, or an object with such
// methods inside a list or a struct.
func (l *libraryCallers) hidesObject(value ssa.Value, library string) unseenMethods {
	if !l.holdsObject(value) {
		return unseenMethods{}
	}
	anything := types.NewInterfaceType(nil, nil)
	return l.unseen(unseenObject, anything, library, l.implementing(anything))
}

func (l *libraryCallers) holdsObject(value ssa.Value) bool {
	value = beforeAny(value)
	typ := value.Type()
	if boxed, ok := value.(*ssa.MakeInterface); ok {
		typ = boxed.X.Type()
	} else if _, ok := value.(*ssa.Const); ok {
		return false
	} else if given, ok := typ.Underlying().(*types.Interface); ok {
		return given.NumMethods() == 0
	}
	return l.hidden(typ, true)
}

// hidden says whether such an object can be found in a value of a type, at any depth.
// `outer` is the type of the value itself, whose own methods the call shows.
func (l *libraryCallers) hidden(typ types.Type, outer bool) bool {
	type part struct {
		typ   types.Type
		outer bool
		depth int
	}
	var seen [2]typeutil.Map
	hides := false
	work := []part{{typ: typ, outer: outer}}
	for len(work) > 0 && !hides {
		next := work[len(work)-1]
		work = work[:len(work)-1]
		visited := &seen[0]
		if next.outer {
			visited = &seen[1]
		}
		if visited.Set(next.typ, true) != nil {
			continue
		}
		if next.depth > maxTypeDepth {
			hides = true
			continue
		}
		if known, ok := l.hides.At(next.typ).(bool); ok && !next.outer {
			hides = known
			continue
		}
		if named, ok := types.Unalias(next.typ).(*types.Named); ok {
			if !l.isProgram(named) {
				// What the program put into its fields is called where it is given.
				hides = !next.outer && len(l.libraryFields(next.typ)) > 0
				continue
			}
			if !next.outer && (l.hasLibraryMethod(next.typ) || l.hasLibraryMethod(types.NewPointer(next.typ))) {
				hides = true
				continue
			}
		}
		switch inside := next.typ.Underlying().(type) {
		case *types.Interface:
			hides = true
		case *types.Pointer:
			work = append(work, part{inside.Elem(), next.outer, next.depth + 1})
		case *types.Slice:
			work = append(work, part{inside.Elem(), false, next.depth + 1})
		case *types.Array:
			work = append(work, part{inside.Elem(), false, next.depth + 1})
		case *types.Map:
			work = append(work, part{inside.Key(), false, next.depth + 1}, part{inside.Elem(), false, next.depth + 1})
		case *types.Struct:
			for i := range inside.NumFields() {
				work = append(work, part{inside.Field(i).Type(), false, next.depth + 1})
			}
		}
	}
	if !outer {
		l.hides.Set(typ, hides)
	}
	return hides
}

func (l *libraryCallers) hasLibraryMethod(typ types.Type) bool {
	set := l.prog.MethodSets.MethodSet(typ)
	for i := range set.Len() {
		if method := set.At(i).Obj(); isLibraryMethod(method) && l.declares(method) {
			return true
		}
	}
	return false
}

// refers says whether a value of a type refers to memory that can be written to. A
// location of a time cannot.
func (l *libraryCallers) refers(typ types.Type, depth int) bool {
	if known, ok := l.references[typ]; ok {
		return known
	}
	if depth > maxTypeDepth {
		return true
	}
	refers := true
	if named, ok := types.Unalias(typ).(*types.Named); ok {
		if obj := named.Obj(); obj.Pkg() != nil && obj.Pkg().Path() == "time" && obj.Name() == "Time" {
			return false
		}
	}
	switch typ := typ.Underlying().(type) {
	case *types.Basic:
		refers = typ.Kind() == types.UnsafePointer
	case *types.Array:
		refers = l.refers(typ.Elem(), depth+1)
	case *types.Struct:
		refers = false
		for i := 0; i < typ.NumFields() && !refers; i++ {
			refers = l.refers(typ.Field(i).Type(), depth+1)
		}
	}
	l.references[typ] = refers
	return refers
}

func isLibraryMethod(method types.Object) bool {
	params, ok := libraryMethods[method.Name()]
	return ok && params == method.Type().(*types.Signature).Params().Len()
}

// declares says whether the program has the source of a method. SSA makes a body for
// the pointer form of a library's value method as well.
func (l *libraryCallers) declares(method types.Object) bool {
	declared, ok := method.(*types.Func)
	if !ok {
		return false
	}
	fn := l.prog.FuncValue(declared.Origin())
	return fn != nil && hasBody(fn)
}

// ownInterface says whether an interface is one of the program, whose objects are
// all made there.
func (l *libraryCallers) ownInterface(typ types.Type) bool {
	named, ok := types.Unalias(typ).(*types.Named)
	return !ok || named.Obj().Pkg() != nil && l.isProgram(named)
}

// templateCall is the body that calls what a template can call by name: every
// exported method of an object, and the functions it is given in a map.
const templateCall = "a function or method a template calls"

// templateCalls names what a template can call. No body has the longer name, so what goes
// there is reported whatever the question is.
func (l *libraryCallers) templateCalls() string {
	if l.templatesKeep {
		return templateCall + " that can keep it"
	}
	return templateCall
}

func (l *libraryCallers) runsTemplate(fn *ssa.Function) bool {
	path := packagePath(fn.Pkg)
	if path != "text/template" && path != "html/template" || fn.Name() != "Execute" && fn.Name() != "ExecuteTemplate" {
		return false
	}
	if _, ok := l.bodies[templateCall]; !ok {
		found := make(map[string]bool)
		for _, typ := range l.implementing(types.NewInterfaceType(nil, nil)) {
			for method, function := range l.methodsOf(typ) {
				if token.IsExported(method) {
					found[functionName(function)] = true
				}
			}
		}
		for _, fn := range l.cg.inOrder() {
			for _, block := range fn.Blocks {
				for _, instr := range block.Instrs {
					if boxed, ok := instr.(*ssa.MakeInterface); ok {
						if _, ok := boxed.X.Type().Underlying().(*types.Signature); ok {
							for _, name := range l.held.functions(boxed.X).names {
								found[name] = true
							}
							// What a function that is not written there keeps is not known.
							if fn := functionOf(boxed.X); fn == nil || hasBody(fn) {
								l.templatesKeep = l.templatesKeep || fn == nil || l.keepers.function(fn).stays
							}
						}
					}
				}
			}
		}
		l.bodies[templateCall] = sortedKeys(found)
	}
	return len(l.bodies[templateCall]) > 0
}

// isProgram says whether the program has the source of a type's package.
func (l *libraryCallers) isProgram(named *types.Named) bool {
	pkg := named.Obj().Pkg()
	if pkg == nil {
		return true
	}
	if known, ok := l.program[pkg]; ok {
		return known
	}
	found := hasSource(l.prog, pkg)
	l.program[pkg] = found
	return found
}

func (l *libraryCallers) implementing(given *types.Interface) []types.Type {
	if !l.found {
		l.found = true
		for _, typ := range l.prog.RuntimeTypes() {
			if !types.IsInterface(typ) && len(l.methodsOf(typ)) > 0 {
				l.objects = append(l.objects, typ)
			}
		}
	}
	var found []types.Type
	for _, typ := range l.objects {
		if types.Implements(typ, given) {
			found = append(found, typ)
		}
	}
	return found
}

// methodsOf names the bodies of a type's methods that the program declares. Every
// type that is made into an interface has them built already.
func (l *libraryCallers) methodsOf(typ types.Type) map[string]*ssa.Function {
	if known, ok := l.methods[typ]; ok {
		return known
	}
	methods := make(map[string]*ssa.Function)
	set := l.prog.MethodSets.MethodSet(typ)
	for i := range set.Len() {
		method := set.At(i)
		if !l.declares(method.Obj()) {
			continue
		}
		if fn := l.prog.MethodValue(method); fn != nil && l.cg.funcs[fn] && hasBody(fn) {
			methods[method.Obj().Name()] = fn
		}
	}
	l.methods[typ] = methods
	return methods
}

// libraryCalls begins the name of a body that calls the methods of an object whose
// type is known.
const libraryCalls = "library calls on "

// emit writes the bodies: parameter 0 is the object, parameter 1 what the library
// passes on. One that says what a call can come to makes no call.
func (l *libraryCallers) emit(e *emitter) {
	if len(l.called) > 0 {
		l.bodies["a function given to the library in some other way"] = sortedKeys(l.called)
	}
	names := make([]string, 0, len(l.bodies))
	for name, methods := range l.bodies {
		if len(methods) > 0 {
			names = append(names, name)
		}
	}
	sort.Strings(names)
	for _, name := range names {
		call := &flowStmt{Op: "call", Callees: l.bodies[name], Algorithm: "guess"}
		switch {
		case name == templateCall:
			call.Algorithm = "by_name"
		case strings.HasPrefix(name, libraryCalls):
			call.Algorithm = "assumed"
			call.Args = []int{0}
			for range maxLibraryArguments {
				call.Args = append(call.Args, 1)
			}
		}
		body := &flowBody{Params: []int{0, 1}, Slots: 2, Stmts: []*flowStmt{call}}
		if call.Algorithm == "assumed" {
			// What the methods give back, all as one value.
			call.Dst = slotRef(2)
			body.Slots, body.Results = 4, 1
			body.Stmts = append(body.Stmts,
				&flowStmt{Op: "call", Builtin: "whole", Dst: slotRef(3), Args: []int{2}},
				&flowStmt{Op: "ret", Args: []int{3}})
		}
		for _, method := range l.bodies[name] {
			if call.Algorithm == "assumed" && l.lends[method] {
				// The library writes to a list or a map that a method gives it.
				lent := body.Slots
				body.Slots++
				body.Stmts = append(body.Stmts,
					&flowStmt{Op: "call", Dst: slotRef(lent), Callees: []string{method}, Algorithm: "assumed", Args: call.Args},
					&flowStmt{Op: "store", A: lent, B: 1, Step: "[]"})
			}
		}
		e.add(Row{
			"kind":         "flow_body",
			"package_id":   "",
			"package_path": "",
			"function":     name,
			"flow":         body,
			"stable_key":   stableKey("", name, "flow"),
		})
	}
}

// maxLibraryArguments is the most arguments of a method the library calls. More
// than one it looks for by name has.
const maxLibraryArguments = 8

// libraryCalls writes the calls a function without a body can make of what it is
// given: values are its arguments, a method's receiver first. When no candidate is
// known (`named` is false), an object leaves the program and is reported there. Only a
// function is still called: the library makes such functions of others.
func (b *flowBuilder) libraryCalls(call ssa.CallInstruction, values []ssa.Value, named bool) {
	library := ""
	if fn := call.Common().StaticCallee(); fn != nil {
		library = packagePath(fn.Pkg)
	}
	var stmts []*flowStmt
	var given int
	made := false
	// One slot stands for all that was given, however much of it is called. What a
	// function captured is its own, and not passed on.
	handed := func(count int) []int {
		if !made {
			made = true
			given = b.newSlot('.')
			stmt := &flowStmt{Op: "call", Builtin: "given", Dst: slotRef(given)}
			for _, value := range values {
				if isFunction(value.Type()) && b.library.held.functions(value).known {
					continue
				}
				stmt.Args = append(stmt.Args, b.operand(value))
			}
			b.add(stmt, call.Pos())
		}
		args := make([]int, count)
		for i := range args {
			args[i] = given
		}
		return args
	}
	// What a function gives back to the library goes where the library function puts it.
	back := func(stmt *flowStmt) {
		result, all := b.newSlot('.'), b.newSlot('.')
		stmt.Dst = slotRef(result)
		stmts = append(stmts, stmt,
			&flowStmt{Op: "call", Builtin: "whole", Dst: slotRef(all), Args: []int{result}},
			&flowStmt{Op: "call", Builtin: "returned", Args: []int{all}})
	}
	unknown := func(at int, args []int, gives bool) {
		// What it captured goes with it.
		args = append([]int{at}, args...)
		called := &flowStmt{Op: "call", Algorithm: "assumed", Iface: "a function given to the library", Args: args, FV: slotRef(at)}
		if gives {
			back(called)
		} else {
			stmts = append(stmts, called)
		}
	}
	// A function that is called with what was given: `at` is its slot.
	function := func(value ssa.Value, at int) {
		signature := value.Type().Underlying().(*types.Signature)
		held := b.library.held.functions(value)
		if held.known && len(held.names) == 0 {
			return
		}
		args := handed(signature.Params().Len())
		if len(held.names) > maxHeldFunctions {
			for _, name := range held.names {
				b.library.called[name] = true
			}
		} else if len(held.names) > 0 {
			called := &flowStmt{Op: "call", Callees: held.names, Algorithm: "assumed", Args: args, FV: slotRef(at)}
			if givesBack(signature) {
				back(called)
			} else {
				stmts = append(stmts, called)
			}
		}
		if !held.known || len(held.names) > maxHeldFunctions {
			unknown(at, args, givesBack(signature))
		}
	}
	unseen := func(can unseenMethods, at int) {
		stmts = append(stmts, &flowStmt{Op: "call", Algorithm: "assumed", Iface: can.name, Args: handed(1)})
		if can.moves && at >= 0 {
			// The object then has in all its parts what it has in one.
			same := b.newSlot('.')
			stmts = append(stmts,
				&flowStmt{Op: "call", Builtin: "whole", Dst: slotRef(same), Args: []int{at}},
				&flowStmt{Op: "alias", Dst: slotRef(same), P: "*", A: at, Step: "*"})
		}
	}
	object := func(value ssa.Value, at int) {
		if boxed, ok := beforeAny(value).(*ssa.MakeInterface); ok && isFunction(boxed.X.Type()) {
			// A function with a method that calls it (`http.HandlerFunc`).
			function(boxed.X, at)
		}
		if calls, can := b.library.of(value, library); calls != "" {
			args := append([]int{at}, handed(1)...)
			back(&flowStmt{Op: "call", Callees: []string{calls}, Algorithm: "assumed", Args: args})
		} else if can.name != "" {
			unseen(can, at)
		}
	}
	// What the program put into the fields of a library object is called there.
	var fields func(typ types.Type, at int, seen map[types.Type]bool)
	fields = func(typ types.Type, at int, seen map[types.Type]bool) {
		if seen[typ] {
			return
		}
		seen[typ] = true
		for _, field := range b.library.libraryFields(typ) {
			from := at
			if _, ok := typ.Underlying().(*types.Pointer); ok {
				from = b.newSlot('.')
				b.add(&flowStmt{Op: "load", Dst: slotRef(from), A: at, Step: "*"}, call.Pos())
			}
			held := b.newSlot('.')
			b.add(&flowStmt{Op: "load", Dst: slotRef(held), A: from, Step: fieldStep(typ, field.index)}, call.Pos())
			more := field.handed
			kinds := make(map[string]bool)
			for _, value := range field.values {
				kind := canonicalTypeString(value.Type())
				inside := beforeAny(value)
				if boxed, ok := inside.(*ssa.MakeInterface); ok {
					kind += canonicalTypeString(boxed.X.Type())
				}
				if isFunction(value.Type()) {
					kind = strings.Join(b.library.held.functions(value).names, ",")
				}
				if kinds[kind] {
					continue
				}
				if len(kinds) >= maxHeldFunctions {
					more = true
					if isFunction(value.Type()) {
						for _, name := range b.library.held.functions(value).names {
							b.library.called[name] = true
						}
					}
					continue
				}
				kinds[kind] = true
				if isFunction(value.Type()) {
					function(value, held)
				} else {
					object(value, held)
				}
				if boxed, ok := inside.(*ssa.MakeInterface); ok {
					fields(boxed.X.Type(), held, seen)
				}
			}
			if more {
				unknown(held, handed(1), true)
			}
		}
	}
	for _, value := range values {
		if value == call.Common().Value {
			continue // It is called, not given.
		}
		if isFunction(value.Type()) {
			function(value, b.operand(value))
			continue
		}
		if !named {
			continue
		}
		at := b.operand(value)
		for _, kept := range functionsIn(value) {
			// A function that the program puts into a map for the library.
			element := b.newSlot('.')
			b.add(&flowStmt{Op: "load", Dst: slotRef(element), A: at, Step: "[]"}, call.Pos())
			function(kept, element)
		}
		object(value, at)
		if at >= 0 {
			typ := value.Type()
			if boxed, ok := beforeAny(value).(*ssa.MakeInterface); ok {
				typ = boxed.X.Type()
			}
			fields(typ, at, make(map[types.Type]bool))
		}
	}
	if driver := b.library.driver(library); named && driver != "" {
		stmts = append(stmts, &flowStmt{Op: "call", Algorithm: "assumed", Iface: driver, Args: handed(1)})
	}
	for _, value := range values {
		if !named {
			break
		}
		if can := b.library.hidesObject(value, library); can.name != "" {
			unseen(can, b.operand(value))
			break
		}
	}
	for _, stmt := range stmts {
		b.add(stmt, call.Pos())
	}
}

// functionOf is the function a value is, if it is one written there.
func functionOf(value ssa.Value) *ssa.Function {
	switch value := value.(type) {
	case *ssa.Function:
		return value
	case *ssa.MakeClosure:
		fn, _ := value.Fn.(*ssa.Function)
		return fn
	}
	return nil
}

// functionsIn are the functions that a body puts into a map it makes
// (`template.FuncMap{"upper": f}`).
func functionsIn(value ssa.Value) []ssa.Value {
	for {
		changed, ok := value.(*ssa.ChangeType)
		if !ok {
			break
		}
		value = changed.X
	}
	made, ok := value.(*ssa.MakeMap)
	if !ok {
		return nil
	}
	var found []ssa.Value
	for _, use := range *made.Referrers() {
		if update, ok := use.(*ssa.MapUpdate); ok && update.Map == value {
			if boxed, ok := update.Value.(*ssa.MakeInterface); ok && isFunction(boxed.X.Type()) {
				found = append(found, boxed.X)
			}
		}
	}
	return found
}

// givesBack says whether a function gives back more than yes or no.
func givesBack(signature *types.Signature) bool {
	results := signature.Results()
	for i := range results.Len() {
		if valueClass(results.At(i).Type()) != 'b' {
			return true
		}
	}
	return false
}

// packedArguments are the arguments written in place of the list the compiler makes of
// variadic ones, in order, or none when the last argument is no such list.
func packedArguments(args []ssa.Value) []ssa.Value {
	if len(args) == 0 {
		return nil
	}
	slice, ok := args[len(args)-1].(*ssa.Slice)
	if !ok || !isPacked(slice) {
		return nil
	}
	array := slice.X.(*ssa.Alloc)
	written := make([]ssa.Value, pointee(array.Type()).Underlying().(*types.Array).Len())
	for at := range written {
		written[at] = slice
	}
	for _, use := range *array.Referrers() {
		element, ok := use.(*ssa.IndexAddr)
		if !ok {
			continue
		}
		at, ok := element.Index.(*ssa.Const)
		if !ok {
			continue
		}
		for _, use := range *element.Referrers() {
			if store, ok := use.(*ssa.Store); ok && store.Addr == element {
				written[at.Int64()] = store.Val
			}
		}
	}
	return written
}

// isPacked says whether a slice is the list the compiler makes of variadic
// arguments.
func isPacked(slice *ssa.Slice) bool {
	array, ok := slice.X.(*ssa.Alloc)
	return ok && array.Comment == "varargs"
}
