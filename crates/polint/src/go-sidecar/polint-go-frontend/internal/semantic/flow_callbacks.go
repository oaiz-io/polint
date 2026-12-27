package semantic

import (
	"go/types"
	"sort"

	"golang.org/x/tools/go/ssa"
	"golang.org/x/tools/go/types/typeutil"
)

// A function the program has no body of can call what it is given: a function, or
// a method of an object it gets as an interface (`fmt.Fprintf` calls the `Write` of
// its writer and the `String` of what it prints). Such calls are written into the
// flow program as calls of the body that hands the values over. What the library
// passes on can be anything it was given.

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

// calledObject is an object the library gets: its type, or for one whose type is
// not known at the call the interface it is given as.
type calledObject struct {
	name     string
	concrete types.Type
	given    *types.Interface
}

// libraryCallers makes, for each kind of object given to the library, one body that
// calls the methods the library can call on it.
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
		program: make(map[*types.Package]bool),
	}
}

// caller is the name of the body that calls the methods of an object, or "" when
// the program has no body of any of them.
func (l *libraryCallers) caller(value ssa.Value) string {
	// An error that is printed is given as `any`. What it was before says more.
	for {
		changed, ok := value.(*ssa.ChangeInterface)
		if !ok {
			break
		}
		value = changed.X
	}
	given, ok := value.Type().Underlying().(*types.Interface)
	if !ok {
		return ""
	}
	object := calledObject{name: canonicalTypeString(value.Type()), given: given}
	if boxed, ok := value.(*ssa.MakeInterface); ok {
		object.concrete = boxed.X.Type()
		object.name = canonicalTypeString(object.concrete) + " as " + object.name
	} else if given.NumMethods() == 0 {
		return ""
	}
	name := "library calls on " + object.name
	methods, ok := l.bodies[name]
	if !ok {
		methods = l.called(object)
		l.bodies[name] = methods
	}
	if len(methods) == 0 {
		return ""
	}
	return name
}

// unseenObject is the body that calls the methods of every object the program makes
// into an interface. No call names it as a callee, which would join all of them. It
// says what a call can come to when the type of an object is not shown there.
const unseenObject = "a method of an object of unknown type"

// hidesObject says whether the library can find an object in a value whose methods
// the call does not show: an interface that can hold any, or an object with such
// methods inside a list or a struct.
func (l *libraryCallers) hidesObject(value ssa.Value) bool {
	for {
		changed, ok := value.(*ssa.ChangeInterface)
		if !ok {
			break
		}
		value = changed.X
	}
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
	if _, ok := l.bodies[unseenObject]; !ok {
		l.bodies[unseenObject] = l.called(calledObject{given: types.NewInterfaceType(nil, nil)})
	}
	return len(l.bodies[unseenObject]) > 0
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
			for name := range l.methodsOf(typ) {
				hides = hides || libraryMethods[name]
			}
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

func (l *libraryCallers) called(object calledObject) []string {
	concrete := []types.Type{object.concrete}
	if object.concrete == nil {
		concrete = l.implementing(object.given)
	}
	wanted := make(map[string]bool)
	for i := range object.given.NumMethods() {
		wanted[object.given.Method(i).Name()] = true
	}
	found := make(map[string]bool)
	for _, typ := range concrete {
		for name, function := range l.methodsOf(typ) {
			if libraryMethods[name] || wanted[name] {
				found[function] = true
			}
		}
	}
	names := make([]string, 0, len(found))
	for name := range found {
		names = append(names, name)
	}
	sort.Strings(names)
	return names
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

// methodsOf names the bodies of a type's methods. Every type that is made into an
// interface has them built already.
func (l *libraryCallers) methodsOf(typ types.Type) map[string]string {
	if known, ok := l.methods[typ]; ok {
		return known
	}
	methods := make(map[string]string)
	set := l.prog.MethodSets.MethodSet(typ)
	for i := range set.Len() {
		fn := l.prog.MethodValue(set.At(i))
		if fn != nil && l.cg.funcs[fn] && len(fn.Blocks) > 0 {
			methods[set.At(i).Obj().Name()] = functionName(fn)
		}
	}
	l.methods[typ] = methods
	return methods
}

// emit writes the bodies: parameter 0 is the object, parameter 1 what the library
// passes on.
func (l *libraryCallers) emit(e *emitter) {
	names := make([]string, 0, len(l.bodies))
	for name, methods := range l.bodies {
		if len(methods) > 0 {
			names = append(names, name)
		}
	}
	sort.Strings(names)
	for _, name := range names {
		args := []int{0}
		for range maxLibraryArguments {
			args = append(args, 1)
		}
		body := &flowBody{Params: []int{0, 1}, Slots: 2, Stmts: []*flowStmt{
			{Op: "call", Callees: l.bodies[name], Algorithm: "assumed", Args: args},
		}}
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
// given: values are its arguments, a method's receiver first.
func (b *flowBuilder) libraryCalls(call ssa.CallInstruction, values []ssa.Value) {
	var stmts []*flowStmt
	var given int
	made := false
	// One slot stands for all that was given, however much of it is called.
	handed := func(count int) []int {
		if !made {
			made = true
			given = b.newSlot('.')
			for _, value := range values {
				b.hand(given, value, call)
			}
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
			names, known := functionsIn(value, b.cg)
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
		if name := b.library.caller(value); name != "" {
			args := append([]int{b.operand(value)}, handed(1)...)
			stmts = append(stmts, &flowStmt{Op: "call", Callees: []string{name}, Algorithm: "assumed", Args: args})
		}
	}
	for _, value := range values {
		if b.library.hidesObject(value) {
			stmts = append(stmts, &flowStmt{Op: "call", Algorithm: "assumed", Iface: unseenObject, Args: handed(1)})
			break
		}
	}
	for _, stmt := range stmts {
		b.add(stmt, call.Pos())
	}
}

// hand moves a value, and what is in it when it is a list, into the slot for what
// the library passes on.
func (b *flowBuilder) hand(given int, value ssa.Value, call ssa.CallInstruction) {
	if _, ok := value.(*ssa.Const); ok {
		return
	}
	switch typ := value.Type().Underlying().(type) {
	case *types.Signature, *types.Basic:
		b.add(&flowStmt{Op: "copy", Dst: slotRef(given), A: b.operand(value)}, call.Pos())
		return
	case *types.Pointer:
		if _, ok := typ.Elem().Underlying().(*types.Struct); !ok {
			b.add(&flowStmt{Op: "load", Dst: slotRef(given), A: b.operand(value), Step: "*"}, call.Pos())
		}
	}
	b.add(&flowStmt{Op: "copy", Dst: slotRef(given), A: b.operand(value)}, call.Pos())
	b.add(&flowStmt{Op: "load", Dst: slotRef(given), A: b.operand(value), Step: "[]"}, call.Pos())
}

// functionsIn names the functions of the program a function value can be, and says
// whether it can be no other.
func functionsIn(value ssa.Value, cg *callGraphAnalysis) ([]string, bool) {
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
