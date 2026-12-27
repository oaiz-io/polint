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

// libraryMethods are the methods the library looks for on any object it gets.
var libraryMethods = map[string]bool{
	"String": true, "Error": true, "GoString": true, "Format": true, "LogValue": true,
	"Unwrap": true, "Is": true, "As": true, "Value": true, "Scan": true, "Set": true,
	"MarshalJSON": true, "MarshalText": true, "MarshalBinary": true, "MarshalXML": true,
	"MarshalXMLAttr": true, "GobEncode": true, "AppendText": true, "AppendBinary": true,
	"UnmarshalJSON": true, "UnmarshalText": true, "UnmarshalBinary": true,
	"UnmarshalXML": true, "UnmarshalXMLAttr": true, "GobDecode": true,
	"Read": true, "Write": true, "WriteString": true, "WriteTo": true, "ReadFrom": true,
	"Close": true, "Flush": true, "Len": true, "Less": true, "Swap": true, "Push": true, "Pop": true,
}

// keepsNothing are the methods of those that give back what the object has, or a yes
// or no. The others take what the library passes on, and can keep it.
var keepsNothing = map[string]bool{
	"String": true, "Error": true, "GoString": true, "Format": true, "LogValue": true,
	"Unwrap": true, "Is": true, "As": true, "Value": true,
	"MarshalJSON": true, "MarshalText": true, "MarshalBinary": true, "MarshalXML": true,
	"MarshalXMLAttr": true, "GobEncode": true, "AppendText": true, "AppendBinary": true,
	"Read": true, "WriteTo": true, "Close": true, "Flush": true,
	"Len": true, "Less": true, "Swap": true, "Pop": true,
}

// libraryCallers makes, for each kind of object given to the library, one body that
// calls the methods the library can call on it. The body of an interface has no
// caller: its name says what a call can come to.
type libraryCallers struct {
	prog *ssa.Program
	cg   *callGraphAnalysis
	// methods caches a type's methods with a body, by name.
	methods map[types.Type]map[string]string
	// objects are the types of the program with such methods, found on first use.
	objects []types.Type
	found   bool
	// bodies are the methods each body calls, by the body's name.
	bodies map[string][]string
	// keeps says of an interface whether an object with it can keep what it gets.
	keeps map[string]bool
	// hides says of a type whether the library can find such an object in it.
	hides   typeutil.Map
	program map[*types.Package]bool
}

func newLibraryCallers(prog *ssa.Program, cg *callGraphAnalysis) *libraryCallers {
	return &libraryCallers{
		prog:    prog,
		cg:      cg,
		methods: make(map[types.Type]map[string]string),
		bodies:  make(map[string][]string),
		keeps:   make(map[string]bool),
		program: make(map[*types.Package]bool),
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

// of says which methods of a value the library can call: `calls` names the body that
// calls them when the type of the object is known, and `can` what they are when only
// an interface is. Both are "" when the program has no body of any. The library sees
// the interface it is given the object as, and no other method the object has.
func (l *libraryCallers) of(value ssa.Value) (calls, can string) {
	given, ok := value.Type().Underlying().(*types.Interface)
	if !ok {
		return "", ""
	}
	as := " as " + canonicalTypeString(value.Type())
	value = beforeAny(value)
	if boxed, ok := value.(*ssa.MakeInterface); ok {
		name := canonicalTypeString(boxed.X.Type()) + as
		if l.body(libraryCalls+name, given, []types.Type{boxed.X.Type()}) {
			return libraryCalls + name, ""
		}
		return "", ""
	}
	known := value.Type().Underlying().(*types.Interface)
	if _, isConst := value.(*ssa.Const); isConst || known.NumMethods() == 0 {
		return "", ""
	}
	name := "a method of " + canonicalTypeString(value.Type())
	if given.NumMethods() > 0 && !types.Identical(given, known) {
		name += as
	}
	if _, ok := l.keeps[name]; !ok {
		objects := l.implementing(known)
		l.keeps[name] = false
		for _, typ := range objects {
			l.keeps[name] = l.keeps[name] || l.keepsGiven(typ, given)
		}
		l.body(name, given, objects)
	}
	if len(l.bodies[name]) == 0 {
		return "", ""
	}
	if l.keeps[name] {
		// No body has this name, so it is reported whatever the question is.
		return "", name + " that can keep it"
	}
	return "", name
}

// keepsGiven says whether a method the library can call on an object takes more than
// numbers and can keep it.
func (l *libraryCallers) keepsGiven(typ types.Type, given *types.Interface) bool {
	set := l.prog.MethodSets.MethodSet(typ)
	for i := range set.Len() {
		method := set.At(i).Obj()
		if _, ok := l.methodsOf(typ)[method.Name()]; !ok || keepsNothing[method.Name()] || !canCall(method.Name(), given) {
			continue
		}
		params := method.Type().(*types.Signature).Params()
		for i := range params.Len() {
			if class := valueClass(params.At(i).Type()); class != 'n' && class != 'b' {
				return true
			}
		}
	}
	return false
}

func canCall(method string, given *types.Interface) bool {
	if libraryMethods[method] {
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
func (l *libraryCallers) body(name string, given *types.Interface, objects []types.Type) bool {
	methods, ok := l.bodies[name]
	if !ok {
		found := make(map[string]bool)
		for _, typ := range objects {
			for method, function := range l.methodsOf(typ) {
				if canCall(method, given) {
					found[function] = true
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
func (l *libraryCallers) hidesObject(value ssa.Value) bool {
	value = beforeAny(value)
	typ := value.Type()
	if boxed, ok := value.(*ssa.MakeInterface); ok {
		typ = boxed.X.Type()
	} else if _, ok := value.(*ssa.Const); ok {
		return false
	} else if given, ok := typ.Underlying().(*types.Interface); ok {
		return given.NumMethods() == 0 && l.anyObject()
	}
	return l.hidden(typ, true, 0) && l.anyObject()
}

func (l *libraryCallers) anyObject() bool {
	anything := types.NewInterfaceType(nil, nil)
	return l.body(unseenObject, anything, l.implementing(anything))
}

func (l *libraryCallers) hidden(typ types.Type, outer bool, depth int) bool {
	if depth > maxTypeDepth {
		return true
	}
	if known, ok := l.hides.At(typ).(bool); ok && !outer {
		return known
	}
	if !outer {
		// What a type holds of its own kind adds nothing.
		l.hides.Set(typ, false)
	}
	hides := false
	if named, ok := types.Unalias(typ).(*types.Named); ok {
		if !l.isProgram(named) {
			return false
		}
		if !outer {
			hides = l.hasLibraryMethod(typ) || l.hasLibraryMethod(types.NewPointer(typ))
		}
	}
	switch typ := typ.Underlying().(type) {
	case *types.Interface:
		hides = true
	case *types.Pointer:
		hides = hides || l.hidden(typ.Elem(), outer, depth+1)
	case *types.Slice:
		hides = hides || l.hidden(typ.Elem(), false, depth+1)
	case *types.Array:
		hides = hides || l.hidden(typ.Elem(), false, depth+1)
	case *types.Map:
		hides = hides || l.hidden(typ.Key(), false, depth+1) || l.hidden(typ.Elem(), false, depth+1)
	case *types.Struct:
		for i := 0; i < typ.NumFields() && !hides; i++ {
			hides = l.hidden(typ.Field(i).Type(), false, depth+1)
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
		if method := set.At(i).Obj(); libraryMethods[method.Name()] && l.declares(method) {
			return true
		}
	}
	return false
}

// declares says whether the program has the source of a method. SSA makes a body for
// the pointer form of a library's value method as well.
func (l *libraryCallers) declares(method types.Object) bool {
	declared, ok := method.(*types.Func)
	if !ok {
		return false
	}
	fn := l.prog.FuncValue(declared.Origin())
	return fn != nil && len(fn.Blocks) > 0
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
					found[function] = true
				}
			}
		}
		for fn := range l.cg.funcs {
			for _, block := range fn.Blocks {
				for _, instr := range block.Instrs {
					if boxed, ok := instr.(*ssa.MakeInterface); ok {
						if _, ok := boxed.X.Type().Underlying().(*types.Signature); ok {
							names, _ := functionsIn(boxed.X)
							for _, name := range names {
								found[name] = true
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
	found := false
	if built := l.prog.Package(pkg); built != nil {
		init := built.Func("init")
		found = init != nil && len(init.Blocks) > 0
	}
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
func (l *libraryCallers) methodsOf(typ types.Type) map[string]string {
	if known, ok := l.methods[typ]; ok {
		return known
	}
	methods := make(map[string]string)
	set := l.prog.MethodSets.MethodSet(typ)
	for i := range set.Len() {
		method := set.At(i)
		if !l.declares(method.Obj()) {
			continue
		}
		if fn := l.prog.MethodValue(method); fn != nil && l.cg.funcs[fn] && len(fn.Blocks) > 0 {
			methods[method.Obj().Name()] = functionName(fn)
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
				if _, known := functionsIn(value); known {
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
	for _, value := range values {
		if value == call.Common().Value {
			continue // It is called, not given.
		}
		if signature, ok := value.Type().Underlying().(*types.Signature); ok {
			names, known := functionsIn(value)
			if known && len(names) == 0 {
				continue
			}
			stmt := &flowStmt{Op: "call", Callees: names, Algorithm: "assumed", Args: handed(signature.Params().Len())}
			if known {
				stmt.FV = slotRef(b.operand(value))
			} else {
				stmt.Iface = "a function given to the library"
			}
			stmts = append(stmts, stmt)
			continue
		}
		if !named {
			continue
		}
		if calls, can := b.library.of(value); calls != "" {
			args := append([]int{b.operand(value)}, handed(1)...)
			stmts = append(stmts, &flowStmt{Op: "call", Callees: []string{calls}, Algorithm: "assumed", Args: args})
		} else if can != "" {
			stmts = append(stmts, &flowStmt{Op: "call", Algorithm: "assumed", Iface: can, Args: handed(1)})
		}
	}
	for _, value := range values {
		if named && b.library.hidesObject(value) {
			stmts = append(stmts, &flowStmt{Op: "call", Algorithm: "assumed", Iface: unseenObject, Args: handed(1)})
			break
		}
	}
	for _, stmt := range stmts {
		b.add(stmt, call.Pos())
	}
}

// functionsIn names the functions of the program a function value can be, and says
// whether it can be no other.
func functionsIn(value ssa.Value) ([]string, bool) {
	var names []string
	known := true
	seen := make(map[ssa.Value]bool)
	var visit func(value ssa.Value)
	visit = func(value ssa.Value) {
		if seen[value] {
			return
		}
		seen[value] = true
		switch value := value.(type) {
		case *ssa.Const:
		case *ssa.Function:
			if len(value.Blocks) > 0 {
				names = append(names, functionName(value))
			}
		case *ssa.MakeClosure:
			visit(value.Fn)
		case *ssa.ChangeType:
			visit(value.X)
		case *ssa.Phi:
			for _, edge := range value.Edges {
				visit(edge)
			}
		default:
			known = false
		}
	}
	visit(value)
	sort.Strings(names)
	return names, known
}

// packedArguments are the arguments of a call with those of a variadic list as
// they are written.
func packedArguments(args []ssa.Value) []ssa.Value {
	if len(args) == 0 {
		return args
	}
	slice, ok := args[len(args)-1].(*ssa.Slice)
	if !ok || !isPacked(slice) {
		return args
	}
	values := append([]ssa.Value{}, args[:len(args)-1]...)
	for _, use := range *slice.X.(*ssa.Alloc).Referrers() {
		if element, ok := use.(*ssa.IndexAddr); ok {
			for _, use := range *element.Referrers() {
				if store, ok := use.(*ssa.Store); ok && store.Addr == element {
					values = append(values, store.Val)
				}
			}
		}
	}
	return values
}

// isPacked says whether a slice is the list the compiler makes of variadic
// arguments.
func isPacked(slice *ssa.Slice) bool {
	array, ok := slice.X.(*ssa.Alloc)
	return ok && array.Comment == "varargs"
}
