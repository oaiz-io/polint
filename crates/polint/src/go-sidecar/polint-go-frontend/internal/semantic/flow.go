package semantic

import (
	"go/constant"
	"go/token"
	"go/types"
	"sort"
	"strconv"
	"strings"

	"golang.org/x/tools/go/ssa"
)

// The flow program of a function body: what the data-flow solver needs from SSA,
// and nothing else. Every value the body computes, every parameter and free
// variable, every global it addresses and every constant it passes is a slot;
// each statement moves values between slots.
//
// Statement kinds (field `o`):
//   - copy:    d gets everything a has (phi edges, conversions, interface boxing,
//     slicing, arithmetic and string concatenation operands). u says that it may
//     not: a part is taken, or it goes through the elements of a list, which
//     something else can have replaced by then.
//   - load:    d gets what is at a's path step s. x says that it is certainly the
//     value stored there, for a load through an address.
//   - addr:    d is the address of a's path s, a dotted list of steps: `*.f:Name`
//     for a field of what a points to, `*.[]` for an element of an array a
//     points to, `[]` for an element of the slice a.
//   - store:   what a points to gets b; with s `[]`, an element of the map or
//     channel a gets b. x says that no other store can replace the value before
//     it is read.
//   - alias:   d's path p is the same place as a's path s (a slice of an array,
//     an array pointer to a slice's backing array).
//   - alloc:   d is a new memory location (Alloc, MakeSlice, MakeMap, MakeChan).
//   - closure: d is a closure of function f binding the slots in args to its
//     free variables in order.
//   - call:    d is the result (a tuple when the callee has several results) of
//     calling the candidates in callees with args; alg says how they were found:
//     `static` (the call names its callee), `vta` (variable-type analysis, or
//     SSA knowing the one value a call through a function value calls), `cha`
//     (class hierarchy), `assumed` (a function without a body can call it, because
//     it is given it), `guess` or `by_name` (no call: what a call of a function
//     without a body can come to, or one a template makes) or `unknown`; for a call of a closure value fv is that
//     value, whose bindings are the callee's free variables; for an interface
//     call iface names the interface method; builtin names a builtin, or is `given`
//     for all that a function without a body gets and can pass on, or `whole` for an
//     object whose methods can write a part of it to any other. va has the
//     arguments written in place of the list the compiler makes of variadic ones, sp
//     is 1 + the position of a list that is passed as the variadic arguments, er says
//     which result is an error (1 the only one, 2+N the Nth of several). The builtin
//     `returned` gives the library function called before it what a function it calls
//     gave back.
//     A call with nm only names its function: other statements do what it does. One
//     with im is such a statement, which the program does not have. in says that an
//     object can be stored in an argument later, by means of the result.
//   - ret:     the body returns args (one per result).
//
// Path steps: `f:Name` a struct field, `[]` an element of a slice, array, map,
// string or channel, `*` the value a pointer points to, `r:N` the Nth value of
// a tuple.
//
// `classes` has one character per slot naming what kind of value its type holds,
// for queries that declare some kinds unable to carry the data they track: `c` a
// context.Context, `b` a boolean, `n` a number, `s` text, `p` a list or map whose
// elements are pointers or interfaces, `a` a value of any type (`any`), `*` a pointer,
// `.` anything else. It is omitted when every slot is `.`.
//
// `plain` has the slots whose value refers to nothing that can be written to, beside
// those the classes say so of: a struct of texts, or an interface that holds a number.
//
// `bare` has the slots with nothing behind their value that the program reaches in another
// way.
//
// `made` names the interfaces of the library that the body makes objects into, and `has`
// the fields of an object where it is taken out of an interface: the receiver of a
// method, and the value of a type assertion. No other field of the interface's objects
// can be there.
//
// A slot is an index into the body's slots. Operands (`a`, `b`, `args`) are slots,
// or -1-k for the constant k of `consts`; an omitted `a` or `b` is slot 0. The
// destination `d` and the closure value `fv` are encoded as slot+1, so that an
// omitted one means there is none.
type flowBody struct {
	Params  []int       `json:"params"`
	Free    []int       `json:"free,omitempty"`
	Results int         `json:"results,omitempty"`
	Slots   int         `json:"slots"`
	Names   []flowName  `json:"names,omitempty"`
	PTypes  []string    `json:"ptypes,omitempty"`
	Globals []flowName  `json:"globals,omitempty"`
	Consts  []string    `json:"consts,omitempty"`
	Classes string      `json:"classes,omitempty"`
	Plain   []int       `json:"plain,omitempty"`
	Bare    []int       `json:"bare,omitempty"`
	Made    []string    `json:"made,omitempty"`
	Has     []flowHas   `json:"has,omitempty"`
	Stmts   []*flowStmt `json:"stmts"`
}

// flowName names a slot: a parameter, a free variable, an address-taken local,
// or the address of a global.
type flowName struct {
	Slot int    `json:"s"`
	Name string `json:"n"`
}

// flowHas names the fields of the struct that a slot is or points to.
type flowHas struct {
	Slot   int      `json:"s"`
	Fields []string `json:"n"`
}

type flowStmt struct {
	Op        string   `json:"o"`
	Dst       int      `json:"d,omitempty"`
	A         int      `json:"a,omitempty"`
	B         int      `json:"b,omitempty"`
	Step      string   `json:"s,omitempty"`
	P         string   `json:"p,omitempty"`
	Fn        string   `json:"f,omitempty"`
	Args      []int    `json:"args,omitempty"`
	Callees   []string `json:"callees,omitempty"`
	Iface     string   `json:"iface,omitempty"`
	Algorithm string   `json:"alg,omitempty"`
	Builtin   string   `json:"builtin,omitempty"`
	Mode      string   `json:"mode,omitempty"`
	FV        int      `json:"fv,omitempty"`
	Certain   bool     `json:"x,omitempty"`
	Unsure    bool     `json:"u,omitempty"`
	Variadic  []int    `json:"va,omitempty"`
	Spread    int      `json:"sp,omitempty"`
	Error     int      `json:"er,omitempty"`
	OnlyNames bool     `json:"nm,omitempty"`
	Implied   bool     `json:"im,omitempty"`
	Installs  bool     `json:"in,omitempty"`
	Line      int      `json:"l,omitempty"`
	Col       int      `json:"c,omitempty"`
	StartByte int      `json:"sb,omitempty"`
	EndByte   int      `json:"eb,omitempty"`
}

// flowBuilder numbers one body's slots and collects its statements.
type flowBuilder struct {
	e  *emitter
	fn *ssa.Function
	// same are the other functions with the same name and the same statements.
	same   []*ssa.Function
	cg     *callGraphAnalysis
	index  *callIndex
	slots  map[ssa.Value]int
	consts map[string]int
	body   flowBody
	// classes has the kind of value of each slot.
	classes []byte
	certain *certainMoves
	library *libraryCallers
	// last is the last statement's position. What the compiler adds after it
	// belongs to it.
	last token.Position
	// end is where a body ends that does not say so, and placeless one that has no
	// place in a file.
	// made are the interfaces of the library that the body makes objects into.
	made      map[string]bool
	end       token.Pos
	placeless bool
	// linked says that the body has the statement that joins the two default loggers.
	linked bool
}

// emitFlowBodies emits one `flow_body` row per function body of the program:
// the analysed packages' functions, methods, closures and generic instances,
// and the wrappers SSA synthesizes for them. Bodies are emitted whatever the
// scan scope, because a flow between two in-scope places can pass through code
// outside it.
func (e *emitter) emitFlowBodies(prog *ssa.Program) {
	cg := e.callGraphAnalysis(prog)
	var functions []*ssa.Function
	for fn := range cg.funcs {
		if hasBody(fn) {
			functions = append(functions, fn)
		}
	}
	sort.Slice(functions, func(i, j int) bool {
		left, right := functionName(functions[i]), functionName(functions[j])
		if left != right {
			return left < right
		}
		return functions[i].Pos() < functions[j].Pos()
	})
	certain := findCertainMoves(prog, cg)
	library := newLibraryCallers(prog, cg)
	library.stored = newStoredObjects(library)
	library.defaults = newDefaults(library)
	library.defaults.scan()
	for first := 0; first < len(functions); {
		last := first + 1
		for last < len(functions) && functionName(functions[last]) == functionName(functions[first]) {
			last++
		}
		e.emitFlowBody(functions[first:last], cg, certain, library)
		first = last
	}
	library.emit(e)
}

// emitFlowBody emits the body of functions with one name. The compiler makes a wrapper
// for each place that uses a method as a value; they differ in what they can call.
func (e *emitter) emitFlowBody(functions []*ssa.Function, cg *callGraphAnalysis, certain *certainMoves, library *libraryCallers) {
	fn := functions[0]
	b := &flowBuilder{
		e:       e,
		fn:      fn,
		same:    functions[1:],
		cg:      cg,
		index:   newCallIndex(fn.Syntax()),
		slots:   make(map[ssa.Value]int),
		made:    make(map[string]bool),
		consts:  make(map[string]int),
		certain: certain,
		library: library,
	}
	for _, param := range fn.Params {
		slot := b.slot(param)
		b.body.Params = append(b.body.Params, slot)
		b.body.Names = append(b.body.Names, flowName{Slot: slot, Name: param.Name()})
		b.body.PTypes = append(b.body.PTypes, canonicalTypeString(param.Type()))
	}
	if fn.Signature.Recv() != nil && len(fn.Params) > 0 {
		b.has(fn.Params[0])
	}
	for _, free := range fn.FreeVars {
		slot := b.slot(free)
		b.body.Free = append(b.body.Free, slot)
		b.body.Names = append(b.body.Names, flowName{Slot: slot, Name: free.Name()})
	}
	if fn.Signature != nil {
		b.body.Results = fn.Signature.Results().Len()
	}
	if syntax := fn.Syntax(); syntax != nil {
		b.end = syntax.End() - 1
	} else {
		// The compiler made it: where it comes from is another file.
		b.placeless = fn.Name() != "init"
	}
	for _, block := range fn.Blocks {
		if block == fn.Recover && !recovers(fn) {
			continue
		}
		for _, instr := range block.Instrs {
			b.instr(instr)
		}
	}
	b.body.Made = sortedKeys(b.made)
	b.body.Slots = len(b.classes)
	if strings.Trim(string(b.classes), ".") != "" {
		b.body.Classes = string(b.classes)
	}
	pkg := flowPackagePath(fn)
	row := Row{
		"kind":         "flow_body",
		"package_id":   pkg,
		"package_path": pkg,
		"function":     functionName(fn),
		"flow":         &b.body,
		"stable_key":   stableKey(pkg, functionName(fn), "flow"),
	}
	if syntax := fn.Syntax(); syntax != nil {
		if span := e.positionSpan(syntax.Pos(), syntax.End()); span != nil {
			row["file"] = posFile(e.fset, syntax.Pos(), e.root)
			row["span"] = span
		}
	}
	e.add(row)
}

// flowPackagePath is the package a body belongs to: its own, or, for a body SSA
// synthesizes (a method wrapper, a bound-method closure, a generic instance),
// that of the function it stands for.
func flowPackagePath(fn *ssa.Function) string {
	if path := packagePath(fn.Pkg); path != "" {
		return path
	}
	if origin := fn.Origin(); origin != nil {
		if path := packagePath(origin.Pkg); path != "" {
			return path
		}
	}
	if obj := fn.Object(); obj != nil && obj.Pkg() != nil {
		return obj.Pkg().Path()
	}
	return ""
}

// isList says whether a value refers to elements that can be replaced.
func isList(typ types.Type) bool {
	class := valueClass(typ)
	return class == 'l' || class == 'p'
}

// valueClass names the kind of value a type holds: `c` context.Context, `b` a
// boolean, `n` a number, `s` text, `p` a list or map of pointers or interfaces, `l` one
// of other elements, `a` a value of any type, `*` a pointer, `.` anything else.
func valueClass(typ types.Type) byte {
	typ = types.Unalias(typ)
	if named, ok := typ.(*types.Named); ok {
		if obj := named.Obj(); obj != nil && obj.Pkg() != nil && obj.Pkg().Path() == "context" && obj.Name() == "Context" {
			return 'c'
		}
	}
	switch under := typ.Underlying().(type) {
	case *types.Interface:
		if under.Empty() {
			return 'a'
		}
	case *types.Pointer:
		return '*'
	}
	if basic, ok := typ.Underlying().(*types.Basic); ok {
		switch info := basic.Info(); {
		case info&types.IsBoolean != 0:
			return 'b'
		case info&types.IsNumeric != 0:
			return 'n'
		case info&types.IsString != 0:
			return 's'
		}
	}
	if list, ok := typ.Underlying().(interface{ Elem() types.Type }); ok {
		if _, isPointer := typ.Underlying().(*types.Pointer); !isPointer {
			switch list.Elem().Underlying().(type) {
			case *types.Pointer, *types.Interface:
				return 'p'
			}
			return 'l'
		}
	}
	return '.'
}

// slot numbers a value of the body. A global gets one slot per body holding its
// address, named after it.
func (b *flowBuilder) slot(value ssa.Value) int {
	if slot, ok := b.slots[value]; ok {
		return slot
	}
	if grown := grownList(value); grown != nil {
		// The list before and after share their elements, however often it grows.
		slot := b.slot(grown)
		b.slots[value] = slot
		return slot
	}
	slot := b.newSlot(valueClass(value.Type()))
	b.slots[value] = slot
	inside, called := value.Type(), false
	if boxed, ok := value.(*ssa.MakeInterface); ok {
		// A method of an object that refers to nothing can still get what is passed on.
		inside = boxed.X.Type()
		called = len(b.library.methodsOf(inside)) > 0
	}
	if class := b.classes[slot]; (class == '.' || class == 'l' || class == 'a' || class == '*') && !called && !b.library.refers(inside, 0) {
		b.body.Plain = append(b.body.Plain, slot)
	}
	if class := b.classes[slot]; class != 's' && class != 'n' && class != 'b' && b.library.refers(inside, 0) && !b.library.stored.holdsBehind(value, inside) {
		b.body.Bare = append(b.body.Bare, slot)
	}
	if global, ok := value.(*ssa.Global); ok {
		name := global.Name()
		if global.Pkg != nil && global.Pkg.Pkg != nil {
			name = global.Pkg.Pkg.Path() + "." + global.Name()
		}
		b.body.Globals = append(b.body.Globals, flowName{Slot: slot, Name: name})
	}
	return slot
}

func (b *flowBuilder) newSlot(class byte) int {
	b.classes = append(b.classes, class)
	return len(b.classes) - 1
}

// operand is the slot of a value, or -1-k for constant k. A constant keeps its
// text when it is a short string, which is what models and secret names match.
func (b *flowBuilder) operand(value ssa.Value) int {
	if c, ok := value.(*ssa.Const); ok {
		text := ""
		if c.Value != nil && c.Value.Kind() == constant.String {
			if s := constant.StringVal(c.Value); len(s) <= 128 {
				text = s
			}
		}
		key := text
		if text == "" {
			key = "\x00"
		}
		index, ok := b.consts[key]
		if !ok {
			index = len(b.body.Consts)
			b.consts[key] = index
			b.body.Consts = append(b.body.Consts, text)
		}
		return -1 - index
	}
	if fn, ok := value.(*ssa.Function); ok {
		// A declared function used as a value is a closure without bindings.
		_, known := b.slots[value]
		slot := b.slot(value)
		if !known {
			b.add(&flowStmt{Op: "closure", Dst: slotRef(slot), Fn: functionName(fn)}, token.NoPos)
		}
		return slot
	}
	return b.slot(value)
}

func (b *flowBuilder) operands(values []ssa.Value) []int {
	out := make([]int, len(values))
	for i, value := range values {
		out[i] = b.operand(value)
	}
	return out
}

func (b *flowBuilder) add(stmt *flowStmt, pos token.Pos) {
	if pos.IsValid() && !b.placeless {
		position := b.e.fset.Position(pos)
		b.last = position
	}
	stmt.Line, stmt.Col = b.last.Line, b.last.Column
	b.body.Stmts = append(b.body.Stmts, stmt)
}

// slotRef encodes a slot so that 0 stays distinguishable from an absent field:
// destination and closure-value fields carry slot+1, and 0 means none.
func slotRef(slot int) int {
	if slot < 0 {
		return 0
	}
	return slot + 1
}

func (b *flowBuilder) copy(dst ssa.Value, src ssa.Value, pos token.Pos) {
	b.add(&flowStmt{Op: "copy", Dst: slotRef(b.slot(dst)), A: b.operand(src)}, pos)
}

// has notes the fields of an object of a type of the program.
func (b *flowBuilder) has(object ssa.Value) {
	typ := pointee(object.Type())
	named, ok := types.Unalias(typ).(*types.Named)
	structure, isStruct := typ.Underlying().(*types.Struct)
	if !ok || !isStruct || !b.library.isProgram(named) {
		return
	}
	fields := make([]string, structure.NumFields())
	for i := range fields {
		fields[i] = structure.Field(i).Name()
	}
	b.body.Has = append(b.body.Has, flowHas{Slot: b.slot(object), Fields: fields})
}

// change is a copy that may not have what its source was made with.
func (b *flowBuilder) change(dst ssa.Value, src ssa.Value, unsure bool, pos token.Pos) {
	b.add(&flowStmt{Op: "copy", Dst: slotRef(b.slot(dst)), A: b.operand(src), Unsure: unsure}, pos)
}

func (b *flowBuilder) load(dst ssa.Value, base ssa.Value, step string, pos token.Pos) {
	b.add(&flowStmt{Op: "load", Dst: slotRef(b.slot(dst)), A: b.operand(base), Step: step}, pos)
}

func fieldStep(typ types.Type, index int) string {
	if pointer, ok := typ.Underlying().(*types.Pointer); ok {
		typ = pointer.Elem()
	}
	if structure, ok := typ.Underlying().(*types.Struct); ok && index < structure.NumFields() {
		return "f:" + structure.Field(index).Name()
	}
	return "f:" + strconv.Itoa(index)
}

func (b *flowBuilder) instr(instr ssa.Instruction) {
	switch in := instr.(type) {
	case *ssa.Alloc:
		b.add(&flowStmt{Op: "alloc", Dst: slotRef(b.slot(in))}, in.Pos())
		if in.Comment != "" && !in.Heap {
			b.body.Names = append(b.body.Names, flowName{Slot: b.slot(in), Name: in.Comment})
		}
	case *ssa.MakeSlice, *ssa.MakeMap, *ssa.MakeChan:
		value := in.(ssa.Value)
		b.add(&flowStmt{Op: "alloc", Dst: slotRef(b.slot(value))}, in.Pos())
	case *ssa.BinOp:
		switch in.Op {
		case token.EQL, token.NEQ, token.LSS, token.LEQ, token.GTR, token.GEQ:
			return
		}
		b.copy(in, in.X, in.Pos())
		b.copy(in, in.Y, in.Pos())
	case *ssa.UnOp:
		switch in.Op {
		case token.MUL:
			b.add(&flowStmt{Op: "load", Dst: slotRef(b.slot(in)), A: b.operand(in.X), Step: "*", Certain: b.certain.moves[in]}, in.Pos())
		case token.ARROW:
			if !in.CommaOk {
				b.load(in, in.X, "[]", in.Pos())
			}
		default:
			b.copy(in, in.X, in.Pos())
		}
	case *ssa.Phi:
		for _, edge := range in.Edges {
			b.copy(in, edge, in.Pos())
		}
	case *ssa.ChangeType:
		b.copy(in, in.X, in.Pos())
	case *ssa.ChangeInterface:
		b.copy(in, in.X, in.Pos())
	case *ssa.Convert:
		b.change(in, in.X, isList(in.X.Type()) || isList(in.Type()), in.Pos())
	case *ssa.MultiConvert:
		b.change(in, in.X, true, in.Pos())
	case *ssa.MakeInterface:
		b.change(in, in.X, isList(in.X.Type()), in.Pos())
		if !b.library.ownInterface(in.Type()) {
			b.made[canonicalTypeString(in.Type())] = true
		}
	case *ssa.SliceToArrayPointer:
		// The array the result points to is the slice's backing array.
		b.add(&flowStmt{Op: "alias", Dst: slotRef(b.slot(in)), P: "*.[]", A: b.operand(in.X), Step: "[]"}, in.Pos())
	case *ssa.Slice:
		// Slicing an array (through its pointer) makes a slice of that array;
		// slicing a slice or a string shares or copies what the operand has.
		if _, ok := in.X.Type().Underlying().(*types.Pointer); ok {
			b.add(&flowStmt{Op: "alias", Dst: slotRef(b.slot(in)), P: "[]", A: b.operand(in.X), Step: "*.[]"}, in.Pos())
		} else {
			b.change(in, in.X, true, in.Pos())
		}
	case *ssa.TypeAssert:
		if !in.CommaOk {
			b.copy(in, in.X, in.Pos())
			b.has(in)
		}
	case *ssa.Range:
		b.copy(in, in.X, in.Pos())
	case *ssa.Extract:
		b.extract(in)
	case *ssa.Field:
		b.load(in, in.X, fieldStep(in.X.Type(), in.Field), in.Pos())
	case *ssa.FieldAddr:
		b.add(&flowStmt{Op: "addr", Dst: slotRef(b.slot(in)), A: b.operand(in.X), Step: "*." + fieldStep(in.X.Type(), in.Field)}, in.Pos())
	case *ssa.Index:
		b.load(in, in.X, "[]", in.Pos())
	case *ssa.IndexAddr:
		// An element of a slice is reached through the slice value itself; one
		// of an array, through the pointer to it.
		step := "[]"
		if _, ok := in.X.Type().Underlying().(*types.Pointer); ok {
			step = "*.[]"
		}
		b.add(&flowStmt{Op: "addr", Dst: slotRef(b.slot(in)), A: b.operand(in.X), Step: step}, in.Pos())
	case *ssa.Lookup:
		if !in.CommaOk {
			b.load(in, in.X, "[]", in.Pos())
		}
	case *ssa.Select:
		for _, state := range in.States {
			if state.Dir == types.SendOnly {
				b.add(&flowStmt{Op: "store", A: b.operand(state.Chan), B: b.operand(state.Send), Step: "[]"}, in.Pos())
			}
		}
	case *ssa.Store:
		b.add(&flowStmt{Op: "store", A: b.operand(in.Addr), B: b.operand(in.Val), Certain: b.certain.moves[in]}, in.Pos())
	case *ssa.MapUpdate:
		b.add(&flowStmt{Op: "store", A: b.operand(in.Map), B: b.operand(in.Key), Step: "[]"}, in.Pos())
		b.add(&flowStmt{Op: "store", A: b.operand(in.Map), B: b.operand(in.Value), Step: "[]"}, in.Pos())
	case *ssa.Send:
		b.add(&flowStmt{Op: "store", A: b.operand(in.Chan), B: b.operand(in.X), Step: "[]"}, in.Pos())
	case *ssa.MakeClosure:
		fn, _ := in.Fn.(*ssa.Function)
		name := ""
		if fn != nil {
			name = functionName(fn)
		}
		b.add(&flowStmt{Op: "closure", Dst: slotRef(b.slot(in)), Fn: name, Args: b.operands(in.Bindings)}, in.Pos())
	case *ssa.Return:
		b.ret(in)
	case *ssa.Panic:
		// The value goes to whichever caller recovers it, and is not followed there.
		b.add(&flowStmt{Op: "call", Algorithm: "unknown", Iface: "panic", Args: []int{b.operand(in.X)}}, in.Pos())
	case ssa.CallInstruction:
		b.call(in)
	}
}

func (b *flowBuilder) ret(in *ssa.Return) {
	pos := in.Pos()
	if !pos.IsValid() {
		pos = b.end
	}
	b.add(&flowStmt{Op: "ret", Args: b.operands(in.Results)}, pos)
}

// extract takes one value out of a tuple. The tuple of a two-value form
// (`v, ok := m[k]`), of a range step or of a select is no value of its own: what
// is taken out comes from the map, the channel or the interface itself.
func (b *flowBuilder) extract(in *ssa.Extract) {
	switch tuple := in.Tuple.(type) {
	case *ssa.Lookup:
		if in.Index == 0 {
			b.load(in, tuple.X, "[]", tuple.Pos())
		}
	case *ssa.UnOp:
		if in.Index == 0 {
			b.load(in, tuple.X, "[]", tuple.Pos())
		}
	case *ssa.TypeAssert:
		if in.Index == 0 {
			b.copy(in, tuple.X, tuple.Pos())
			b.has(in)
		}
	case *ssa.Next:
		if in.Index > 0 {
			b.load(in, tuple.Iter, "[]", tuple.Pos())
		}
	case *ssa.Select:
		// The chosen case and whether it received come first.
		received := 2
		for _, state := range tuple.States {
			if state.Dir != types.RecvOnly {
				continue
			}
			if received == in.Index {
				b.load(in, state.Chan, "[]", tuple.Pos())
			}
			received++
		}
	default:
		b.load(in, in.Tuple, "r:"+strconv.Itoa(in.Index), in.Pos())
	}
}

// call records a call: its candidate callees with the algorithm that found
// them, its arguments (a method's receiver first) and its result.
func (b *flowBuilder) call(call ssa.CallInstruction) {
	common := call.Common()
	stmt := &flowStmt{Op: "call", Mode: callMode(call)}
	if value := call.Value(); value != nil {
		stmt.Dst = slotRef(b.slot(value))
	}
	args := common.Args
	outside := false
	switch {
	case common.IsInvoke():
		args = append([]ssa.Value{common.Value}, common.Args...)
		stmt.Callees, stmt.Algorithm, outside = b.dynamicCallees(call)
		if common.Method != nil {
			stmt.Iface = "(" + canonicalTypeString(common.Value.Type()) + ")." + common.Method.Name()
			if len(stmt.Callees) > 0 && !b.library.ownInterface(common.Value.Type()) {
				// The library makes objects with an interface it declares, and
				// variable-type analysis sees none of them.
				stmt.Callees = append(stmt.Callees, stmt.Iface)
				outside = true
			}
		}
	default:
		if builtin, ok := common.Value.(*ssa.Builtin); ok {
			stmt.Builtin = builtin.Name()
			b.builtin(call.Value(), builtin.Name(), args, call.Pos())
			break
		}
		if callee := common.StaticCallee(); callee != nil {
			stmt.Callees = []string{functionName(callee)}
			outside = !hasBody(callee)
			stmt.Algorithm = "static"
			// A call through a function value whose one value SSA knows is
			// resolved by value flow, not by the call naming its callee.
			if b.e.callsThroughValue(b.fn.Pkg, b.index.syntaxFor(call)) {
				stmt.Algorithm = "vta"
			}
			if _, ok := common.Value.(*ssa.MakeClosure); ok {
				stmt.FV = slotRef(b.slot(common.Value))
			}
			break
		}
		stmt.Callees, stmt.Algorithm, outside = b.dynamicCallees(call)
		stmt.FV = slotRef(b.operand(common.Value))
		if len(stmt.Callees) > 0 && !outside && !b.library.held.functions(common.Value).known {
			// Variable-type analysis sees no function the library makes.
			stmt.Callees = append(stmt.Callees, "a function that is not of the program")
			outside = true
		}
	}
	stmt.Args = b.operands(args)
	written := packedArguments(args)
	stmt.Variadic = b.operands(written)
	signature := common.Signature()
	if last := len(args) - 1; signature.Variadic() && written == nil && last >= 0 {
		if _, ok := args[last].(*ssa.Const); !ok {
			stmt.Spread = 1 + last
		}
	}
	stmt.Error = errorResult(signature)
	pos := call.Pos()
	if syntax := b.index.syntaxFor(call); syntax != nil {
		if span := b.e.positionSpan(syntax.Pos(), syntax.End()); span != nil {
			stmt.StartByte, stmt.EndByte = span.StartByte, span.EndByte
		}
		pos = syntax.Pos()
	}
	stmt.Installs = b.library.stored.installs(call)
	implied := b.defaultCalls(call, stmt)
	b.add(stmt, pos)
	for _, stmt := range implied {
		b.add(stmt, pos)
	}
	if outside {
		values := append([]ssa.Value{}, args...)
		if written != nil {
			values = append(values[:len(args)-1], written...)
		}
		if stmt.FV != 0 {
			// A function the library made gives back, and passes on, what it was
			// made of (the sequence `strings.SplitSeq` returns).
			values = append(values, common.Value)
			if call.Value() != nil {
				b.load(call.Value(), common.Value, "[]", call.Pos())
			}
		}
		b.libraryCalls(call, values, len(stmt.Callees) > 0)
		if fn := common.StaticCallee(); fn != nil && b.library.runsTemplate(fn) {
			b.add(&flowStmt{Op: "call", Algorithm: "assumed", Iface: b.library.templateCalls(), Args: b.operands(args)}, call.Pos())
		}
	}
}

// errorResult says which result of a function is an error, as `er` does.
func errorResult(signature *types.Signature) int {
	results := signature.Results()
	for i := range results.Len() {
		if types.Identical(results.At(i).Type(), types.Universe.Lookup("error").Type()) {
			if results.Len() == 1 {
				return 1
			}
			return 2 + i
		}
	}
	return 0
}

// isText says whether a list is of bytes or runes.
func isText(list *types.Slice) bool {
	basic, ok := list.Elem().Underlying().(*types.Basic)
	return ok && (basic.Kind() == types.Uint8 || basic.Kind() == types.Int32)
}

// grownList is the list that `append` makes a value of, or nil when it makes a new one.
func grownList(value ssa.Value) ssa.Value {
	call, ok := value.(*ssa.Call)
	if !ok {
		return nil
	}
	if builtin, ok := call.Call.Value.(*ssa.Builtin); !ok || builtin.Name() != "append" || len(call.Call.Args) == 0 {
		return nil
	}
	if _, ok := call.Call.Args[0].(*ssa.Const); ok {
		return nil
	}
	return call.Call.Args[0]
}

// into writes the elements of a list, or the bytes of a text, over those of another.
func (b *flowBuilder) into(list, elements ssa.Value, pos token.Pos) {
	if _, ok := list.(*ssa.Const); ok {
		return
	}
	// A byte is a part of a text, whatever a question thinks of numbers.
	class := byte('s')
	if typ, ok := elements.Type().Underlying().(*types.Slice); ok && !isText(typ) {
		class = valueClass(typ.Elem())
	}
	element := b.newSlot(class)
	b.add(&flowStmt{Op: "load", Dst: slotRef(element), A: b.operand(elements), Step: "[]"}, pos)
	b.add(&flowStmt{Op: "store", A: b.operand(list), B: element, Step: "[]"}, pos)
}

// builtin writes what a builtin moves.
func (b *flowBuilder) builtin(result ssa.Value, name string, args []ssa.Value, pos token.Pos) {
	if len(args) == 0 {
		return
	}
	if name == "copy" {
		b.into(args[0], args[1], pos)
	}
	if result == nil {
		return
	}
	switch name {
	case "append":
		// What is added can be written over what is behind the end of the first list.
		if grownList(result) == nil {
			b.change(result, args[0], true, pos)
		}
		if written := packedArguments(args); written != nil {
			for _, value := range written {
				b.add(&flowStmt{Op: "store", A: b.slot(result), B: b.operand(value), Step: "[]"}, pos)
			}
		} else if len(args) > 1 {
			b.into(result, args[1], pos)
		}
	case "ssa:wrapnilchk", "Add":
		b.copy(result, args[0], pos)
	case "real", "imag", "complex", "min", "max":
		// The result need not be of this argument.
		for _, arg := range args {
			b.change(result, arg, true, pos)
		}
	case "String":
		b.load(result, args[0], "*", pos)
	case "StringData":
		b.add(&flowStmt{Op: "store", A: b.operand(result), B: b.operand(args[0])}, pos)
	case "Slice":
		b.add(&flowStmt{Op: "alias", Dst: slotRef(b.slot(result)), P: "[]", A: b.operand(args[0]), Step: "*"}, pos)
	case "SliceData":
		b.add(&flowStmt{Op: "alias", Dst: slotRef(b.slot(result)), P: "*", A: b.operand(args[0]), Step: "[]"}, pos)
	}
}

// sameCall is the call at the same place of another function with the same statements.
func sameCall(call ssa.CallInstruction, fn *ssa.Function) ssa.CallInstruction {
	block := call.Block()
	if block.Index >= len(fn.Blocks) || len(fn.Blocks[block.Index].Instrs) != len(block.Instrs) {
		return nil
	}
	for i, instr := range block.Instrs {
		if instr == call {
			other, _ := fn.Blocks[block.Index].Instrs[i].(ssa.CallInstruction)
			return other
		}
	}
	return nil
}

// dynamicCallees are the candidates variable-type analysis gives a call, or,
// when it gives none, class-hierarchy analysis up to chaCandidateLimit. The call can
// also be one of a function without a body when some candidate has none, or when no
// candidate is known.
func (b *flowBuilder) dynamicCallees(call ssa.CallInstruction) ([]string, string, bool) {
	targets := b.cg.callees(b.fn, call)
	for _, fn := range b.same {
		if other := sameCall(call, fn); other != nil {
			targets = append(targets[:len(targets):len(targets)], b.cg.callees(fn, other)...)
		}
	}
	algorithm := "vta"
	if len(targets) == 0 {
		targets = b.cg.hierarchyCallees(call)
		algorithm = "cha"
		if len(targets) > chaCandidateLimit {
			return nil, "unknown", true
		}
	}
	if len(targets) == 0 {
		return nil, "unknown", true
	}
	names := make([]string, 0, len(targets))
	seen := make(map[string]bool, len(targets))
	outside := false
	for _, target := range targets {
		outside = outside || !hasBody(target)
		name := functionName(target)
		if !seen[name] {
			seen[name] = true
			names = append(names, name)
		}
	}
	sort.Strings(names)
	return names, algorithm, outside
}
