package semantic

import (
	"go/types"
	"slices"
	"sort"

	"golang.org/x/tools/go/ssa"
	"golang.org/x/tools/go/types/typeutil"
)

// heldValues finds what a function value can be: it follows the value back through
// the program, into the callers of a function that gets it, the bodies that return
// it, and all that is stored where it was read from. Memory is told apart by the
// field, the package variable, or else only by the type of the function. A field or a
// variable whose address goes elsewhere can also get what is stored through any
// pointer to such a function.
type heldValues struct {
	prog *ssa.Program
	cg   *callGraphAnalysis
	// What the program stores, found on first use.
	scanned bool
	fields  map[*types.Var][]ssa.Value
	globals map[*ssa.Global][]ssa.Value
	// elements has the function values stored anywhere else, and boxed those made
	// into an interface, by type.
	elements typeutil.Map
	boxed    typeutil.Map
	closures map[*ssa.Function][]*ssa.MakeClosure
	// handed are the fields and package variables whose address is used for more than a
	// load or a store, and other the fields of a struct that is converted to another.
	handed map[any]bool
	other  map[*types.Var]bool
	found  map[ssa.Value]*heldFunctions
}

// heldFunctions are the functions of the program a value can be, and whether it can be
// no other.
type heldFunctions struct {
	names []string
	known bool
}

// maxHeldFunctions is the most functions a value is said to be. Of more, a call names
// none of them.
const maxHeldFunctions = 16

// maxHeldSteps bounds the search for one value.
const maxHeldSteps = 4096

func newHeldValues(prog *ssa.Program, cg *callGraphAnalysis) *heldValues {
	return &heldValues{
		prog:     prog,
		cg:       cg,
		fields:   make(map[*types.Var][]ssa.Value),
		globals:  make(map[*ssa.Global][]ssa.Value),
		closures: make(map[*ssa.Function][]*ssa.MakeClosure),
		handed:   make(map[any]bool),
		other:    make(map[*types.Var]bool),
		found:    make(map[ssa.Value]*heldFunctions),
	}
}

func isFunction(typ types.Type) bool {
	_, ok := typ.Underlying().(*types.Signature)
	return ok
}

func (h *heldValues) scan() {
	if h.scanned {
		return
	}
	h.scanned = true
	add := func(into *typeutil.Map, value ssa.Value) {
		typ := value.Type().Underlying()
		known, _ := into.At(typ).([]ssa.Value)
		into.Set(typ, append(known, value))
	}
	// What is stored in a field or a package variable is also read through a pointer to it.
	type named struct {
		place any
		value ssa.Value
	}
	var places []named
	for _, fn := range h.cg.inOrder() {
		for _, block := range fn.Blocks {
			for _, instr := range block.Instrs {
				h.scanAddresses(instr)
				switch instr := instr.(type) {
				case *ssa.Select:
					for _, state := range instr.States {
						if state.Dir == types.SendOnly && isFunction(state.Send.Type()) {
							add(&h.elements, state.Send)
						}
					}
				case *ssa.Store:
					if !isFunction(instr.Val.Type()) {
						continue
					}
					switch address := instr.Addr.(type) {
					case *ssa.FieldAddr:
						if field := fieldVariable(address.X.Type(), address.Field); field != nil {
							h.fields[field] = append(h.fields[field], instr.Val)
							places = append(places, named{field, instr.Val})
						}
					case *ssa.Global:
						h.globals[address] = append(h.globals[address], instr.Val)
						places = append(places, named{address, instr.Val})
					default:
						add(&h.elements, instr.Val)
					}
				case *ssa.MapUpdate:
					if isFunction(instr.Value.Type()) {
						add(&h.elements, instr.Value)
					}
				case *ssa.Send:
					if isFunction(instr.X.Type()) {
						add(&h.elements, instr.X)
					}
				case *ssa.MakeInterface:
					if isFunction(instr.X.Type()) {
						add(&h.boxed, instr.X)
					}
				case *ssa.MakeClosure:
					if made, ok := instr.Fn.(*ssa.Function); ok {
						h.closures[made] = append(h.closures[made], instr)
					}
				}
			}
		}
	}
	for _, stored := range places {
		if h.handed[stored.place] {
			add(&h.elements, stored.value)
		}
	}
}

// scanAddresses notes the places an instruction makes writable from elsewhere.
func (h *heldValues) scanAddresses(instr ssa.Instruction) {
	plain := func(address ssa.Value) bool {
		switch instr := instr.(type) {
		case *ssa.UnOp, *ssa.DebugRef:
			return true
		case *ssa.Store:
			return instr.Addr == address && instr.Val != address
		}
		return false
	}
	for _, operand := range instr.Operands(nil) {
		switch address := (*operand).(type) {
		case *ssa.Global:
			if !plain(address) {
				h.handed[address] = true
			}
		case *ssa.FieldAddr:
			if field := fieldVariable(address.X.Type(), address.Field); field != nil && !plain(address) {
				h.handed[field] = true
			}
		}
	}
	var from, to types.Type
	switch instr := instr.(type) {
	case *ssa.ChangeType:
		from, to = instr.X.Type(), instr.Type()
	case *ssa.Convert:
		from, to = instr.X.Type(), instr.Type()
	case *ssa.MultiConvert:
		from, to = instr.X.Type(), instr.Type()
	default:
		return
	}
	for _, typ := range []types.Type{from, to} {
		eachField(pointee(typ), func(field *types.Var) bool {
			h.other[field] = true
			return true
		})
	}
}

// functions names the functions of the program a value can be. That it can be none is
// never known of a value that is called: then something writes it that was not read.
func (h *heldValues) functions(value ssa.Value) *heldFunctions {
	if known, ok := h.found[value]; ok {
		return known
	}
	h.scan()
	s := &heldSearch{h: h, known: true, names: make(map[string]bool), seen: make(map[ssa.Value]bool)}
	s.add(value)
	for steps := 0; len(s.work) > 0; steps++ {
		if steps > maxHeldSteps {
			s.known = false
			break
		}
		next := s.work[len(s.work)-1]
		s.work = s.work[:len(s.work)-1]
		s.visit(next)
	}
	found := &heldFunctions{names: sortedKeys(s.names), known: s.known && (len(s.names) > 0 || s.library)}
	h.found[value] = found
	return found
}

type heldSearch struct {
	h     *heldValues
	work  []ssa.Value
	seen  map[ssa.Value]bool
	names map[string]bool
	known bool
	// library says that the value can be a function of the library.
	library bool
}

func (s *heldSearch) add(values ...ssa.Value) {
	for _, value := range values {
		if !s.seen[value] {
			s.seen[value] = true
			s.work = append(s.work, value)
		}
	}
}

func (s *heldSearch) visit(value ssa.Value) {
	switch value := value.(type) {
	case *ssa.Const:
	case *ssa.Function:
		if hasBody(value) {
			s.names[functionName(value)] = true
		} else {
			s.library = true
		}
	case *ssa.MakeClosure:
		s.add(value.Fn)
	case *ssa.ChangeType:
		s.add(value.X)
	case *ssa.Phi:
		s.add(value.Edges...)
	case *ssa.Parameter:
		s.parameter(value)
	case *ssa.FreeVar:
		s.add(s.bindings(value)...)
	case *ssa.Call:
		s.returned(value, 0)
	case *ssa.UnOp:
		s.address(value.X, value.Type())
	case *ssa.Field:
		s.field(fieldVariable(value.X.Type(), value.Field), value.Type())
	case *ssa.Index, *ssa.Lookup:
		s.stored(&s.h.elements, value.Type())
	case *ssa.TypeAssert:
		s.stored(&s.h.boxed, value.Type())
	case *ssa.Extract:
		switch tuple := value.Tuple.(type) {
		case *ssa.Call:
			s.returned(tuple, value.Index)
		case *ssa.TypeAssert:
			s.stored(&s.h.boxed, value.Type())
		default:
			s.stored(&s.h.elements, value.Type())
		}
	default:
		s.known = false
	}
}

func (s *heldSearch) stored(where *typeutil.Map, typ types.Type) {
	values, _ := where.At(typ.Underlying()).([]ssa.Value)
	s.add(values...)
}

// field follows what a field can have. The library can fill one of its own types, and
// a field of a struct that is converted has another name too.
func (s *heldSearch) field(field *types.Var, typ types.Type) {
	if field == nil {
		s.known = false
		return
	}
	s.add(s.h.fields[field]...)
	if s.h.handed[field] {
		s.stored(&s.h.elements, typ)
	}
	if field.Pkg() == nil || !hasSource(s.h.prog, field.Pkg()) || s.h.other[field] {
		s.known = false
	}
}

func (s *heldSearch) parameter(value *ssa.Parameter) {
	fn := value.Parent()
	node := s.h.cg.graph.Nodes[fn]
	at := -1
	for i, param := range fn.Params {
		if param == value {
			at = i
		}
	}
	if node == nil || len(node.In) == 0 || at < 0 {
		s.known = false
		return
	}
	for _, edge := range node.In {
		if edge.Site == nil {
			s.known = false
			continue
		}
		common := edge.Site.Common()
		args := common.Args
		if common.IsInvoke() {
			args = append([]ssa.Value{common.Value}, args...)
		}
		if at < len(args) {
			s.add(args[at])
		} else {
			s.known = false
		}
	}
}

func (s *heldSearch) bindings(value *ssa.FreeVar) []ssa.Value {
	var bound []ssa.Value
	for i, free := range value.Parent().FreeVars {
		if free == value {
			for _, closure := range s.h.closures[value.Parent()] {
				bound = append(bound, closure.Bindings[i])
			}
		}
	}
	return bound
}

// returned follows result `at` of a call into the bodies it can reach.
func (s *heldSearch) returned(call *ssa.Call, at int) {
	callees := s.h.cg.callees(call.Parent(), call)
	if callee := call.Common().StaticCallee(); callee != nil {
		callees = []*ssa.Function{callee}
	}
	if len(callees) == 0 {
		s.known = false
	}
	for _, callee := range callees {
		if !hasBody(callee) {
			s.known = false
			continue
		}
		for _, block := range callee.Blocks {
			if ret, ok := block.Instrs[len(block.Instrs)-1].(*ssa.Return); ok && at < len(ret.Results) {
				s.add(ret.Results[at])
			}
		}
	}
}

// address follows what is read at an address to what is stored there.
func (s *heldSearch) address(address ssa.Value, typ types.Type) {
	seen := make(map[ssa.Value]bool)
	work := []ssa.Value{address}
	for len(work) > 0 {
		address := work[len(work)-1]
		work = work[:len(work)-1]
		if seen[address] {
			continue
		}
		seen[address] = true
		switch address := address.(type) {
		case *ssa.FieldAddr:
			s.field(fieldVariable(address.X.Type(), address.Field), typ)
		case *ssa.Global:
			s.add(s.h.globals[address]...)
			if s.h.handed[address] {
				s.stored(&s.h.elements, typ)
			}
			if address.Pkg != nil && !hasSource(s.h.prog, address.Pkg.Pkg) {
				s.known = false
			}
		case *ssa.FreeVar:
			work = append(work, s.bindings(address)...)
		case *ssa.Alloc:
			// Every store to the variable, those in closures too. Where its address goes
			// elsewhere, something is stored there that is not read here.
			uses := []ssa.Value{address}
			for len(uses) > 0 {
				use := uses[len(uses)-1]
				uses = uses[:len(uses)-1]
				for _, instr := range *use.Referrers() {
					read := false
					switch instr := instr.(type) {
					case *ssa.UnOp, *ssa.DebugRef:
						read = true
					case *ssa.Store:
						read = instr.Val != use
						if instr.Addr == use {
							s.add(instr.Val)
						}
					case *ssa.MakeClosure:
						fn, ok := instr.Fn.(*ssa.Function)
						read = ok
						for i, binding := range instr.Bindings {
							if ok && binding == use && !seen[fn.FreeVars[i]] {
								seen[fn.FreeVars[i]] = true
								uses = append(uses, fn.FreeVars[i])
							}
						}
					case ssa.CallInstruction:
						s.stored(&s.h.elements, typ)
						callee := instr.Common().StaticCallee()
						read = callee != nil && hasBody(callee)
					}
					if !read {
						s.stored(&s.h.elements, typ)
						s.known = false
					}
				}
			}
		default:
			s.stored(&s.h.elements, typ)
		}
	}
}

// hasBody says whether the program has the body of a function. The compiler makes one
// for a library method that is called through a pointer or an interface, which only
// calls the method: that is the library too.
func hasBody(fn *ssa.Function) bool {
	if len(fn.Blocks) == 0 {
		return false
	}
	if fn.Synthetic == "" || fn.Signature.Recv() == nil {
		return true
	}
	named, ok := types.Unalias(pointee(fn.Signature.Recv().Type())).(*types.Named)
	return !ok || named.Obj().Pkg() == nil || hasSource(fn.Prog, named.Obj().Pkg())
}

// hasSource says whether the program has the bodies of a package.
func hasSource(prog *ssa.Program, pkg *types.Package) bool {
	built := prog.Package(pkg)
	if built == nil {
		return false
	}
	init := built.Func("init")
	return init != nil && len(init.Blocks) > 0
}

// libraryField is a field of a library type that the program puts an object or a
// function of its own into (`exec.Cmd.Stdout`), and what it puts there.
type libraryField struct {
	index  int
	values []ssa.Value
	// handed says that its address goes elsewhere, and that more can be put there.
	handed bool
}

// libraryFields finds those fields, by the type that has them.
func (l *libraryCallers) libraryFields(typ types.Type) []libraryField {
	if !l.filled {
		l.filled = true
		l.fills = make(map[*types.Named][]libraryField)
		filled := func(address *ssa.FieldAddr) *libraryField {
			named, ok := types.Unalias(pointee(address.X.Type())).(*types.Named)
			if !ok || l.isProgram(named) {
				return nil
			}
			fields := l.fills[named.Origin()]
			at := slices.IndexFunc(fields, func(field libraryField) bool { return field.index == address.Field })
			if at < 0 {
				at = len(fields)
				fields = append(fields, libraryField{index: address.Field})
				l.fills[named.Origin()] = fields
			}
			return &fields[at]
		}
		for _, fn := range l.cg.inOrder() {
			for _, block := range fn.Blocks {
				for _, instr := range block.Instrs {
					switch instr := instr.(type) {
					case *ssa.FieldAddr:
						held := pointee(instr.Type())
						if !isFunction(held) && !types.IsInterface(held) || !isHanded(instr) {
							continue
						}
						if field := filled(instr); field != nil {
							field.handed = true
						}
					case *ssa.Store:
						address, ok := instr.Addr.(*ssa.FieldAddr)
						if !ok || !l.canHide(instr.Val) {
							continue
						}
						if field := filled(address); field != nil {
							field.values = append(field.values, instr.Val)
						}
					}
				}
			}
		}
		for _, fields := range l.fills {
			sort.Slice(fields, func(i, j int) bool { return fields[i].index < fields[j].index })
		}
	}
	named, ok := types.Unalias(pointee(typ)).(*types.Named)
	if !ok {
		return nil
	}
	return l.fills[named.Origin()]
}

// isHanded says whether the address of a field is used for more than to read the field or
// to store something there.
func isHanded(field *ssa.FieldAddr) bool {
	for _, use := range *field.Referrers() {
		switch use := use.(type) {
		case *ssa.DebugRef, *ssa.UnOp, *ssa.FieldAddr:
		case *ssa.Store:
			if use.Addr != field {
				return true
			}
		default:
			return true
		}
	}
	return false
}

// canHide says whether a value that goes into a library type can be a function of the
// program, or an object with methods there.
func (l *libraryCallers) canHide(value ssa.Value) bool {
	if _, ok := value.(*ssa.Const); ok {
		return false
	}
	if isFunction(value.Type()) {
		return true
	}
	value = beforeAny(value)
	if boxed, ok := value.(*ssa.MakeInterface); ok {
		return isFunction(boxed.X.Type()) || len(l.methodsOf(boxed.X.Type())) > 0
	}
	return types.IsInterface(value.Type())
}
