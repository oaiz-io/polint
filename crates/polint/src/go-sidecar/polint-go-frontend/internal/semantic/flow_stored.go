package semantic

import (
	"go/token"
	"go/types"
	"strings"

	"golang.org/x/tools/go/ssa"
	"golang.org/x/tools/go/types/typeutil"
)

// storedObjects says where in the program an object can be reached that it also reaches
// in another way. A library function that fills an object fills what is stored in it too.
// That only matters where the program put something there that it knows by another name:
// not `nil`, and not an object made for that place. It is a fact about the fields and the
// types of elements, and the same for every question.
//
// It takes reports away, so a value counts as known by another name unless the way it came
// here and all its uses are understood.
type storedObjects struct {
	library *libraryCallers
	scanned bool
	// What is stored, for each field, each package variable, each type of element, and
	// each type of a variable whose address is used.
	fields    map[*types.Var][]ssa.Value
	globals   map[*ssa.Global][]ssa.Value
	elements  typeutil.Map
	variables typeutil.Map
	// known says of a place whether such an object is stored there.
	known map[any]bool
	// shared are the fields and element types of values that were copied with what they
	// refer to.
	sharedFields   map[*types.Var]bool
	sharedElements typeutil.Map
	// handed are the fields whose address is used for more than a load or a store, by type.
	handed typeutil.Map
	named  map[ssa.Value]bool
	// structures has one type for all that are written the same and have no name.
	structures typeutil.Map
	// reflected are the types of what is stored by reflection, and anything says that the
	// type of such a value is not known.
	reflected typeutil.Map
	anything  bool
	// reflects says that the program stores something by reflection.
	reflects bool
	holding  typeutil.Map
}

func newStoredObjects(library *libraryCallers) *storedObjects {
	return &storedObjects{
		library:      library,
		fields:       make(map[*types.Var][]ssa.Value),
		globals:      make(map[*ssa.Global][]ssa.Value),
		known:        make(map[any]bool),
		sharedFields: make(map[*types.Var]bool),
		named:        make(map[ssa.Value]bool),
	}
}

// isReference says whether a value of a type is an address, or has one that is not in a
// field of its own.
func isReference(typ types.Type) bool {
	switch typ.Underlying().(type) {
	case *types.Pointer, *types.Slice, *types.Map, *types.Chan, *types.Interface:
		return true
	}
	return false
}

func addTo(into *typeutil.Map, value ssa.Value) {
	typ := value.Type()
	known, _ := into.At(typ).([]ssa.Value)
	into.Set(typ, append(known, value))
}

func (s *storedObjects) scan() {
	if s.scanned {
		return
	}
	s.scanned = true
	for fn := range s.library.cg.funcs {
		for _, block := range fn.Blocks {
			for _, instr := range block.Instrs {
				switch instr := instr.(type) {
				case *ssa.Store:
					s.store(instr.Addr, instr.Val)
				case *ssa.MapUpdate:
					s.element(instr.Key)
					s.element(instr.Value)
				case *ssa.Send:
					s.element(instr.X)
				case *ssa.Select:
					for _, state := range instr.States {
						if state.Dir == types.SendOnly {
							s.element(state.Send)
						}
					}
				case ssa.CallInstruction:
					s.copied(instr)
				}
			}
		}
	}
	s.library.held.scan()
	for place := range s.library.held.handed {
		if field, ok := place.(*types.Var); ok {
			known, _ := s.handed.At(field.Type()).([]*types.Var)
			s.handed.Set(field.Type(), append(known, field))
		}
	}
}

func (s *storedObjects) store(address, value ssa.Value) {
	if !s.library.refers(value.Type(), 0) || isFunction(value.Type()) {
		return
	}
	if !isReference(value.Type()) {
		s.share(value)
		return
	}
	switch address := address.(type) {
	case *ssa.FieldAddr:
		if field := s.fieldOf(address.X.Type(), address.Field); field != nil {
			s.fields[field] = append(s.fields[field], value)
		}
	case *ssa.Global:
		s.globals[address] = append(s.globals[address], value)
		addTo(&s.variables, value)
	case *ssa.Alloc, *ssa.FreeVar:
		addTo(&s.variables, value)
	default:
		addTo(&s.elements, value)
	}
}

func (s *storedObjects) element(value ssa.Value) {
	if !s.library.refers(value.Type(), 0) || isFunction(value.Type()) {
		return
	}
	if isReference(value.Type()) {
		addTo(&s.elements, value)
		return
	}
	s.share(value)
}

// share notes that a struct is copied: what its fields refer to is then in two places,
// unless it was made for this one.
func (s *storedObjects) share(value ssa.Value) {
	if loaded, ok := value.(*ssa.UnOp); ok && loaded.Op == token.MUL {
		if made, ok := loaded.X.(*ssa.Alloc); ok && s.madeFor(made, 1) {
			return
		}
	}
	if _, ok := value.(*ssa.Const); ok {
		return
	}
	s.shareType(value.Type(), 0)
}

// shareType notes that values of a type are copied, with what their parts refer to.
func (s *storedObjects) shareType(typ types.Type, depth int) {
	if depth > maxTypeDepth {
		s.anything = true
		return
	}
	if isReference(typ) {
		s.sharedElements.Set(typ, true)
		return
	}
	switch under := typ.Underlying().(type) {
	case *types.Struct:
		for i := range under.NumFields() {
			field := s.fieldOf(typ, i)
			if isReference(field.Type()) {
				s.sharedFields[field] = true
			} else {
				s.shareType(field.Type(), depth+1)
			}
		}
	case *types.Array:
		s.shareType(under.Elem(), depth+1)
	}
}

// fieldOf is a field of a struct, the same one for all types that are written the same and
// have no name.
func (s *storedObjects) fieldOf(typ types.Type, index int) *types.Var {
	typ = pointee(typ)
	if structure, ok := types.Unalias(typ).(*types.Struct); ok {
		known, ok := s.structures.At(structure).(*types.Struct)
		if !ok {
			known = structure
			s.structures.Set(structure, structure)
		}
		typ = known
	}
	return fieldVariable(typ, index)
}

// copied notes what a builtin or the library copies from a list or a map to another place,
// and what is stored by reflection.
func (s *storedObjects) copied(call ssa.CallInstruction) {
	common := call.Common()
	if builtin, ok := common.Value.(*ssa.Builtin); ok {
		if (builtin.Name() == "append" || builtin.Name() == "copy") && len(common.Args) > 1 {
			if slice, ok := common.Args[1].(*ssa.Slice); !ok || !isPacked(slice) {
				s.shareParts(common.Args[1].Type())
			}
		}
		return
	}
	callee := common.StaticCallee()
	if callee == nil || hasBody(callee) {
		return
	}
	if receiver := callee.Signature.Recv(); receiver != nil {
		if isReflectValue(receiver.Type()) && strings.HasPrefix(callee.Name(), "Set") {
			s.reflects = true
			for _, arg := range common.Args[1:] {
				s.reflect(arg)
			}
		} else if isReflectValue(receiver.Type()) && strings.Contains(callee.Name(), "Addr") {
			// What is stored through the address is not seen as one of a field.
			s.reflects, s.anything = true, true
		}
	} else if packagePath(callee.Pkg) == "reflect" && (strings.HasPrefix(callee.Name(), "Append") || callee.Name() == "Copy") {
		s.reflects, s.anything = true, true
		return
	}
	results := callee.Signature.Results()
	gives := false
	for i := range results.Len() {
		gives = gives || s.library.refers(results.At(i).Type(), 0) && !isError(results.At(i).Type())
	}
	if !gives {
		return
	}
	args := common.Args
	if written := packedArguments(args); written != nil {
		args = append(args[:len(args)-1:len(args)-1], written...)
	}
	for _, arg := range args {
		s.shareParts(boxedType(arg))
	}
}

func isError(typ types.Type) bool {
	return types.Identical(typ, types.Universe.Lookup("error").Type())
}

func isReflectValue(typ types.Type) bool {
	named, ok := types.Unalias(pointee(typ)).(*types.Named)
	return ok && named.Obj().Name() == "Value" && named.Obj().Pkg() != nil && named.Obj().Pkg().Path() == "reflect"
}

// boxedType is the type of what an interface holds, where it is seen.
func boxedType(value ssa.Value) types.Type {
	if boxed, ok := beforeAny(value).(*ssa.MakeInterface); ok {
		return boxed.X.Type()
	}
	return value.Type()
}

// shareParts notes that the elements of a list or a map are copied.
func (s *storedObjects) shareParts(typ types.Type) {
	switch under := typ.Underlying().(type) {
	case *types.Slice:
		s.shareType(under.Elem(), 0)
	case *types.Map:
		s.shareType(under.Key(), 0)
		s.shareType(under.Elem(), 0)
	}
}

// reflect notes a value that is stored by reflection.
func (s *storedObjects) reflect(value ssa.Value) {
	if !s.library.refers(value.Type(), 0) {
		return
	}
	if call, ok := value.(*ssa.Call); ok {
		if callee := call.Call.StaticCallee(); callee != nil && callee.Name() == "ValueOf" && len(call.Call.Args) == 1 {
			if boxed, ok := beforeAny(call.Call.Args[0]).(*ssa.MakeInterface); ok {
				if s.library.refers(boxed.X.Type(), 0) {
					s.reflected.Set(boxed.X.Type(), true)
				}
				return
			}
		}
	}
	s.anything = true
}

// madeFor says whether an object is only filled where it is made, and then used `uses`
// times: the program has no other name for it.
func (s *storedObjects) madeFor(object ssa.Value, uses int) bool {
	referrers := object.Referrers()
	if referrers == nil {
		return false
	}
	for _, use := range *referrers {
		switch use := use.(type) {
		case *ssa.DebugRef:
		case *ssa.FieldAddr:
			if !onlyStoredTo(use) {
				return false
			}
		case *ssa.IndexAddr:
			if !onlyStoredTo(use) {
				return false
			}
		case *ssa.MapUpdate:
			if use.Map != object {
				uses--
			}
		case *ssa.MakeInterface, *ssa.ChangeType, *ssa.ChangeInterface, *ssa.Slice:
			if !s.madeFor(use.(ssa.Value), 1) {
				return false
			}
			uses--
		case *ssa.Store:
			if use.Val == object {
				uses--
			}
		case *ssa.UnOp, *ssa.Send, *ssa.Return:
			uses--
		default:
			return false
		}
	}
	return uses >= 0
}

func onlyStoredTo(address ssa.Value) bool {
	for _, use := range *address.Referrers() {
		switch use := use.(type) {
		case *ssa.DebugRef:
		case *ssa.Store:
			if use.Addr != address {
				return false
			}
		case *ssa.FieldAddr:
			if !onlyStoredTo(use) {
				return false
			}
		case *ssa.IndexAddr:
			if !onlyStoredTo(use) {
				return false
			}
		default:
			return false
		}
	}
	return true
}

// hasName says whether the program can reach what a value refers to in another way than
// by the place the value is stored in.
func (s *storedObjects) hasName(value ssa.Value) bool {
	if known, ok := s.named[value]; ok {
		return known
	}
	s.named[value] = false // While a loop is read.
	found := s.findName(value)
	s.named[value] = found
	return found
}

func (s *storedObjects) findName(value ssa.Value) bool {
	if !s.library.refers(value.Type(), 0) {
		return false
	}
	switch value := value.(type) {
	case *ssa.Const, *ssa.Function:
		return false
	case *ssa.MakeInterface:
		if !isReference(value.X.Type()) {
			s.share(value.X) // The struct in it is a copy.
			return false
		}
		return s.hasName(value.X)
	case *ssa.ChangeType:
		return s.hasName(value.X)
	case *ssa.ChangeInterface:
		return s.hasName(value.X)
	case *ssa.Alloc, *ssa.MakeMap, *ssa.MakeSlice, *ssa.MakeChan:
		return !s.madeFor(value, 1)
	case *ssa.Slice:
		if made, ok := value.X.(*ssa.Alloc); ok {
			return !s.madeFor(made, 1)
		}
		return s.hasName(value.X)
	case *ssa.Phi:
		for _, edge := range value.Edges {
			if s.hasName(edge) {
				return true
			}
		}
		return false
	case *ssa.Call:
		return s.resultHasName(value, 0, value)
	case *ssa.Extract:
		if call, ok := value.Tuple.(*ssa.Call); ok {
			return s.resultHasName(call, value.Index, value)
		}
	}
	return true
}

// resultHasName says the same of a result of a call, which is `used` in the caller.
func (s *storedObjects) resultHasName(call *ssa.Call, at int, used ssa.Value) bool {
	if !s.madeFor(used, 1) {
		return true
	}
	if builtin, ok := call.Call.Value.(*ssa.Builtin); ok {
		if builtin.Name() != "append" {
			return true
		}
		// A list that grows stays where it was, if it goes back there.
		if loaded, ok := call.Call.Args[0].(*ssa.UnOp); ok && len(*call.Referrers()) == 1 {
			if store, ok := (*call.Referrers())[0].(*ssa.Store); ok && samePlace(store.Addr, loaded.X) {
				return false
			}
		}
		return s.hasName(call.Call.Args[0])
	}
	callee := call.Call.StaticCallee()
	if callee == nil || !hasBody(callee) {
		return true
	}
	for _, block := range callee.Blocks {
		if ret, ok := block.Instrs[len(block.Instrs)-1].(*ssa.Return); ok && (at >= len(ret.Results) || s.hasName(ret.Results[at])) {
			return true
		}
	}
	return false
}

// samePlace says whether two addresses are of the same variable or field.
func samePlace(left, right ssa.Value) bool {
	if left == right {
		return true
	}
	first, ok := left.(*ssa.FieldAddr)
	second, same := right.(*ssa.FieldAddr)
	return ok && same && first.Field == second.Field && first.X == second.X
}

func (s *storedObjects) anyNamed(values []ssa.Value) bool {
	for _, value := range values {
		if s.hasName(value) {
			return true
		}
	}
	return false
}

// holdsBehind says the same of a value. The address of a field is of what is stored in
// that field.
func (s *storedObjects) holdsBehind(value ssa.Value, typ types.Type) bool {
	if address, ok := value.(*ssa.FieldAddr); ok {
		if field := s.fieldOf(address.X.Type(), address.Field); field != nil {
			s.scan()
			return s.fieldReaches(field, make(map[string]bool), 0)
		}
	}
	return s.holds(typ)
}

// holds says whether behind a value of a type there can be an object that the program
// reaches in another way.
func (s *storedObjects) holds(typ types.Type) bool {
	switch typ.Underlying().(type) {
	case *types.Struct, *types.Array:
	default:
		if !isReference(typ) {
			return true // One the compiler made, such as an iterator.
		}
	}
	s.scan()
	return s.reaches(typ, make(map[string]bool), 0)
}

func (s *storedObjects) reaches(typ types.Type, seen map[string]bool, depth int) bool {
	if known, ok := s.holding.At(typ).(bool); ok {
		return known
	}
	name := types.TypeString(typ, nil)
	if seen[name] {
		return false
	}
	if depth > 4*maxTypeDepth {
		return true
	}
	seen[name] = true
	found := s.findReached(typ, seen, depth)
	if found || depth == 0 {
		s.holding.Set(typ, found)
	}
	return found
}

func (s *storedObjects) findReached(typ types.Type, seen map[string]bool, depth int) bool {
	if !s.library.refers(typ, 0) || isFunction(typ) {
		return false
	}
	element := func(typ types.Type, variables bool) bool {
		if isReference(typ) {
			if s.isReflected(typ) {
				return true
			}
			if shared, _ := s.sharedElements.At(typ).(bool); shared {
				return true
			}
			stored, _ := s.elements.At(typ).([]ssa.Value)
			if variables {
				more, _ := s.variables.At(typ).([]ssa.Value)
				stored = append(stored[:len(stored):len(stored)], more...)
				// It can be the address of a field.
				fields, _ := s.handed.At(typ).([]*types.Var)
				for _, field := range fields {
					if s.sharedFields[field] {
						return true
					}
					stored = append(stored, s.fields[field]...)
				}
			}
			if s.anyNamed(stored) || s.boxedReaches(typ, stored, seen, depth) {
				return true
			}
			if _, ok := typ.Underlying().(*types.Interface); ok {
				return false
			}
		}
		return s.reaches(typ, seen, depth+1)
	}
	switch under := typ.Underlying().(type) {
	case *types.Pointer:
		return element(under.Elem(), true)
	case *types.Slice:
		return element(under.Elem(), false)
	case *types.Array:
		return element(under.Elem(), false)
	case *types.Chan:
		return element(under.Elem(), false)
	case *types.Map:
		return element(under.Key(), false) || element(under.Elem(), false)
	case *types.Struct:
		for i := range under.NumFields() {
			if s.fieldReaches(s.fieldOf(typ, i), seen, depth) {
				return true
			}
		}
		return false
	}
	return true // An interface, or a type that is not known.
}

func (s *storedObjects) fieldReaches(field *types.Var, seen map[string]bool, depth int) bool {
	typ := field.Type()
	if !s.library.refers(typ, 0) || isFunction(typ) {
		return false
	}
	of := field.Origin()
	_, isInterface := typ.Underlying().(*types.Interface)
	if isReference(typ) {
		held := s.library.held
		held.scan()
		if s.isReflected(typ) || s.sharedFields[of] || held.other[of] || s.anyNamed(s.fields[of]) || s.boxedReaches(typ, s.fields[of], seen, depth) {
			return true
		}
		if held.handed[of] {
			// A pointer to the field goes elsewhere: what is stored through it is not told
			// apart from the elements of a list.
			stored, _ := s.elements.At(typ).([]ssa.Value)
			if s.anyNamed(stored) || s.boxedReaches(typ, stored, seen, depth) {
				return true
			}
		}
		if isInterface {
			// The library puts its own objects into its own types.
			return field.Pkg() == nil || !hasSource(s.library.prog, field.Pkg())
		}
	}
	return s.reaches(typ, seen, depth+1)
}

// installs says whether a call gives reflection an object to store something in, in a
// program that does so.
func (s *storedObjects) installs(call ssa.CallInstruction) bool {
	callee := call.Common().StaticCallee()
	if callee == nil || packagePath(callee.Pkg) != "reflect" || callee.Name() != "ValueOf" {
		return false
	}
	s.scan()
	return s.reflects
}

// isReflected says whether reflection can store something in a place of a type.
func (s *storedObjects) isReflected(typ types.Type) bool {
	if s.anything {
		return true
	}
	if _, ok := typ.Underlying().(*types.Interface); ok {
		return s.reflected.Len() > 0
	}
	known, _ := s.reflected.At(typ).(bool)
	return known
}

// boxedReaches follows an interface into the objects that are stored as one.
func (s *storedObjects) boxedReaches(typ types.Type, stored []ssa.Value, seen map[string]bool, depth int) bool {
	if _, ok := typ.Underlying().(*types.Interface); !ok {
		return false
	}
	for _, value := range stored {
		if _, ok := value.(*ssa.Const); ok {
			continue
		}
		boxed, ok := beforeAny(value).(*ssa.MakeInterface)
		if !ok || s.reaches(boxed.X.Type(), seen, depth+1) {
			return true
		}
	}
	return false
}

// canRead says whether the program can read back what is written to a writer, or a logger
// that writes to one. It cannot where all that the value can be writes to a variable of
// the library, such as `os.Stderr`.
func (s *storedObjects) canRead(value ssa.Value) bool {
	s.scan()
	seen := make(map[ssa.Value]bool)
	work := []ssa.Value{value}
	add := func(values ...ssa.Value) { work = append(work, values...) }
	for len(work) > 0 {
		if len(seen) > maxHeldSteps {
			return true
		}
		value := work[len(work)-1]
		work = work[:len(work)-1]
		if seen[value] {
			continue
		}
		seen[value] = true
		switch value := value.(type) {
		case *ssa.Const:
		case *ssa.MakeInterface:
			add(value.X)
		case *ssa.ChangeInterface:
			add(value.X)
		case *ssa.ChangeType:
			add(value.X)
		case *ssa.Phi:
			add(value.Edges...)
		case *ssa.Parameter:
			given, ok := s.given(value)
			if !ok {
				return true
			}
			add(given...)
		case *ssa.Field:
			field := s.fieldOf(value.X.Type(), value.Field)
			if field == nil || !s.isSeen(field) {
				return true
			}
			add(s.fields[field]...)
		case *ssa.UnOp:
			stored, ok := s.storedAt(value)
			if !ok {
				return true
			}
			add(stored...)
		case *ssa.Call:
			given, ok := s.writersOf(value, 0)
			if !ok {
				return true
			}
			add(given...)
		case *ssa.Extract:
			call, ok := value.Tuple.(*ssa.Call)
			if !ok {
				return true
			}
			given, ok := s.writersOf(call, value.Index)
			if !ok {
				return true
			}
			add(given...)
		default:
			return true
		}
	}
	return false
}

// given are the arguments that a parameter can be, if all of them are seen.
func (s *storedObjects) given(value *ssa.Parameter) ([]ssa.Value, bool) {
	search := &heldSearch{h: s.library.held, known: true, seen: make(map[ssa.Value]bool)}
	search.parameter(value)
	return search.work, search.known
}

// storedAt are the values a variable can have, if all of them are seen.
func (s *storedObjects) storedAt(loaded *ssa.UnOp) ([]ssa.Value, bool) {
	if loaded.Op != token.MUL {
		return nil, false
	}
	held := s.library.held
	held.scan()
	switch address := loaded.X.(type) {
	case *ssa.Global:
		// One of the library has what the library puts there, and what the program does.
		return s.globals[address], !held.handed[address]
	case *ssa.FieldAddr:
		field := s.fieldOf(address.X.Type(), address.Field)
		if field == nil || !s.isSeen(field) {
			return nil, false
		}
		return s.fields[field], true
	case *ssa.Alloc:
		var stored []ssa.Value
		for _, use := range *address.Referrers() {
			switch use := use.(type) {
			case *ssa.Store:
				if use.Addr != address {
					return nil, false
				}
				stored = append(stored, use.Val)
			case *ssa.UnOp, *ssa.DebugRef:
			default:
				return nil, false
			}
		}
		return stored, true
	}
	return nil, false
}

// isSeen says whether all that a field gets is stored there by name.
func (s *storedObjects) isSeen(field *types.Var) bool {
	held := s.library.held
	return !held.handed[field] && !held.other[field] && !s.isReflected(field.Type()) && len(s.fields[field]) > 0
}

// writersOf are the writers, handlers and loggers that the result of a call can write to.
func (s *storedObjects) writersOf(call *ssa.Call, at int) ([]ssa.Value, bool) {
	callee := call.Call.StaticCallee()
	if callee == nil {
		return nil, false
	}
	var found []ssa.Value
	if hasBody(callee) {
		for _, block := range callee.Blocks {
			if ret, ok := block.Instrs[len(block.Instrs)-1].(*ssa.Return); ok && at < len(ret.Results) {
				found = append(found, ret.Results[at])
			}
		}
		return found, true
	}
	args := call.Call.Args
	if written := packedArguments(args); written != nil {
		args = append(args[:len(args)-1:len(args)-1], written...)
	}
	for _, arg := range args {
		if s.library.refers(arg.Type(), 0) && s.library.prog.MethodSets.MethodSet(arg.Type()).Len() > 0 {
			found = append(found, arg)
		} else if s.canKeep(arg) {
			return nil, false
		}
	}
	// One that is made of no other can be a file.
	return found, len(found) > 0
}

// canKeep says whether an argument that is no writer has a function of the program, which
// can keep what the library calls it with (one that changes the attributes of a log line).
func (s *storedObjects) canKeep(value ssa.Value) bool {
	if _, ok := value.(*ssa.Const); ok {
		return false
	}
	if isFunction(value.Type()) {
		fn := functionOf(value)
		return fn == nil || hasBody(fn)
	}
	has := false
	eachField(pointee(value.Type()), func(field *types.Var) bool {
		has = has || isFunction(field.Type())
		return true
	})
	if !has {
		return false
	}
	if param, ok := value.(*ssa.Parameter); ok {
		given, seen := s.given(param)
		for _, value := range given {
			// One step is enough: options are made where a helper is called.
			if _, ok := value.(*ssa.Parameter); ok || s.canKeep(value) {
				return true
			}
		}
		return !seen
	}
	made, ok := value.(*ssa.Alloc)
	if !ok {
		return true
	}
	for _, use := range *made.Referrers() {
		address, ok := use.(*ssa.FieldAddr)
		if !ok {
			continue
		}
		for _, use := range *address.Referrers() {
			if store, ok := use.(*ssa.Store); ok && isFunction(store.Val.Type()) && s.canKeep(store.Val) {
				return true
			}
		}
	}
	return false
}
