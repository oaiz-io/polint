package semantic

import (
	"go/types"

	"golang.org/x/tools/go/ssa"
)

// keepers says of the methods of the program what a call by the library can leave
// behind: in the object, or anywhere else that is there before.
type keepers struct {
	cg    *callGraphAnalysis
	reads map[keptCall]*kept
	// round has the calls read in this round, and done those that no further round
	// changes. A recursive call is read with what the round before found.
	round, done map[keptCall]bool
	changed     bool
}

func newKeepers(cg *callGraphAnalysis) *keepers {
	return &keepers{cg: cg, reads: make(map[keptCall]*kept), done: make(map[keptCall]bool)}
}

// keptCall is a function with those of its parameters that have a part of the object,
// and those that have what the library gives, one bit each.
type keptCall struct {
	fn            *ssa.Function
	object, given uint64
}

// kept is what a call leaves behind.
type kept struct {
	// stays says that what the library gives stays in the object or elsewhere.
	stays bool
	// leaves says that a part of the object is written outside it.
	leaves bool
	// moves says that a part of the object is written to another part of it.
	moves bool
	// fills says that something is written to what the library gives.
	fills bool
}

func (k *kept) add(other *kept) {
	k.stays = k.stays || other.stays
	k.leaves = k.leaves || other.leaves
	k.moves = k.moves || other.moves
	k.fills = k.fills || other.fills
}

// method says what a method that the library calls leaves behind.
func (k *keepers) method(fn *ssa.Function) *kept {
	return k.settle(keptCall{fn: fn, object: 1, given: ^uint64(1)})
}

// function says the same of a function that the library calls with what it has.
func (k *keepers) function(fn *ssa.Function) *kept {
	return k.settle(keptCall{fn: fn, given: ^uint64(0)})
}

func (k *keepers) settle(call keptCall) *kept {
	for k.changed = !k.done[call]; k.changed; {
		k.changed = false
		k.round = make(map[keptCall]bool)
		k.read(call)
	}
	for read := range k.round {
		k.done[read] = true
	}
	k.round = nil
	return k.reads[call]
}

// madeOf finds the values of a body that can hold a part of some of its parameters.
func (k *keepers) madeOf(fn *ssa.Function, params uint64) map[ssa.Value]bool {
	made := make(map[ssa.Value]bool)
	for i, param := range fn.Params {
		if (i > 63 || params&(1<<i) != 0) && carries(param) {
			made[param] = true
		}
	}
	for _, free := range fn.FreeVars {
		made[free] = true
	}
	changed := len(made) > 0
	mark := func(value ssa.Value) {
		if !made[value] && carries(value) {
			made[value] = true
			changed = true
		}
	}
	for changed {
		changed = false
		for _, block := range fn.Blocks {
			for _, instr := range block.Instrs {
				holds := false
				for _, operand := range instr.Operands(nil) {
					holds = holds || *operand != nil && made[*operand]
				}
				if !holds {
					continue
				}
				if value, ok := instr.(ssa.Value); ok {
					mark(value)
				}
				// What is written to has it from then on.
				var written []ssa.Value
				switch instr := instr.(type) {
				case *ssa.Store:
					written = append(written, instr.Addr)
				case *ssa.MapUpdate:
					written = append(written, instr.Map)
				case *ssa.Send:
					written = append(written, instr.Chan)
				case *ssa.Select:
					for _, state := range instr.States {
						if state.Dir == types.SendOnly && made[state.Send] {
							written = append(written, state.Chan)
						}
					}
				case ssa.CallInstruction:
					if k.fillsArguments(fn, instr, made) {
						for _, arg := range instr.Common().Args {
							if _, ok := unboxed(arg).Type().Underlying().(*types.Pointer); ok {
								mark(unboxed(arg))
							}
						}
					}
				}
				for _, into := range written {
					for into != nil {
						mark(into)
						switch part := into.(type) {
						case *ssa.FieldAddr:
							into = part.X
						case *ssa.IndexAddr:
							into = part.X
						case *ssa.Slice:
							into = part.X
						default:
							into = nil
						}
					}
				}
			}
		}
	}
	return made
}

// unboxed is what a value was before it was made into an interface (`json.Unmarshal(b, &x)`).
func unboxed(value ssa.Value) ssa.Value {
	if boxed, ok := beforeAny(value).(*ssa.MakeInterface); ok {
		return boxed.X
	}
	return value
}

// carries says whether a value can hold more than a number or a yes and no, which are
// not followed here.
func carries(value ssa.Value) bool {
	class := valueClass(value.Type())
	return class != 'n' && class != 'b'
}

// fillsArguments says whether a call can write what it gets to another argument.
func (k *keepers) fillsArguments(fn *ssa.Function, call ssa.CallInstruction, made map[ssa.Value]bool) bool {
	callee := call.Common().StaticCallee()
	if callee == nil || !hasBody(callee) {
		return true
	}
	var given uint64
	for i, arg := range call.Common().Args {
		if made[arg] && i < 64 {
			given |= 1 << i
		}
	}
	found := k.read(keptCall{fn: callee, object: ^given, given: given})
	return found.stays || found.fills
}

func (k *keepers) read(call keptCall) *kept {
	before, ok := k.reads[call]
	if k.done[call] || k.round[call] {
		return before
	}
	if !ok {
		before = &kept{}
		k.reads[call] = before
	}
	k.round[call] = true
	found := &kept{}
	object, given := k.madeOf(call.fn, call.object), k.madeOf(call.fn, call.given)
	note := func(where ssa.Value, value ssa.Value) {
		if !object[value] && !given[value] {
			return
		}
		switch memoryOf(where, call, make(map[ssa.Value]bool)) {
		case memoryOfCall:
		case memoryGiven:
			found.fills = true
		case memoryOfObject:
			found.stays = found.stays || given[value]
			found.moves = found.moves || object[value]
		default:
			found.stays = found.stays || given[value]
			found.leaves = found.leaves || object[value]
		}
	}
	for _, block := range call.fn.Blocks {
		for _, instr := range block.Instrs {
			switch instr := instr.(type) {
			case *ssa.Store:
				note(instr.Addr, instr.Val)
			case *ssa.MapUpdate:
				note(instr.Map, instr.Key)
				note(instr.Map, instr.Value)
			case *ssa.Send:
				note(instr.Chan, instr.X)
			case *ssa.Select:
				for _, state := range instr.States {
					if state.Dir == types.SendOnly {
						note(state.Chan, state.Send)
					}
				}
			case *ssa.MakeClosure:
				if closure, ok := instr.Fn.(*ssa.Function); ok {
					found.add(k.read(keptCall{fn: closure}))
				}
			case ssa.CallInstruction:
				k.call(call.fn, instr, found, object, given, note)
			default:
				if keepsNothing(instr) {
					continue
				}
				for _, operand := range instr.Operands(nil) {
					if *operand != nil {
						found.stays = found.stays || given[*operand]
						found.leaves = found.leaves || object[*operand]
					}
				}
			}
		}
	}
	if *found != *before {
		*before = *found
		k.changed = true
	}
	return before
}

// keepsNothing says whether an instruction is known to put nothing anywhere: it only makes a
// value of others, which is followed by itself, or says where the body goes on.
func keepsNothing(instr ssa.Instruction) bool {
	switch instr.(type) {
	case *ssa.Alloc, *ssa.BinOp, *ssa.ChangeInterface, *ssa.ChangeType, *ssa.Convert, *ssa.Extract,
		*ssa.Field, *ssa.FieldAddr, *ssa.Index, *ssa.IndexAddr, *ssa.Lookup, *ssa.MakeChan,
		*ssa.MakeInterface, *ssa.MakeMap, *ssa.MakeSlice, *ssa.MultiConvert, *ssa.Next, *ssa.Phi,
		*ssa.Range, *ssa.Slice, *ssa.SliceToArrayPointer, *ssa.TypeAssert, *ssa.UnOp,
		*ssa.DebugRef, *ssa.If, *ssa.Jump, *ssa.Return, *ssa.RunDefers:
		return true
	}
	return false
}

// call adds what a call leaves behind: a body of the program is read, and a library
// function can keep in an object what it is given beside it. A reader keeps nothing of
// the list it fills.
func (k *keepers) call(fn *ssa.Function, call ssa.CallInstruction, found *kept, object, given map[ssa.Value]bool, note func(where, value ssa.Value)) {
	common := call.Common()
	if builtin, ok := common.Value.(*ssa.Builtin); ok {
		if name := builtin.Name(); (name == "copy" || name == "append") && len(common.Args) == 2 {
			note(common.Args[0], common.Args[1])
		}
		return
	}
	callees := k.cg.callees(fn, call)
	if callee := common.StaticCallee(); callee != nil {
		callees = []*ssa.Function{callee}
	}
	outside := len(callees) == 0
	name := ""
	args := common.Args
	if common.IsInvoke() {
		name = common.Method.Name()
		args = append([]ssa.Value{common.Value}, args...)
	}
	inside := keptCall{}
	for i, arg := range args {
		if i > 63 {
			// It has no bit, so what is done with it is not known.
			found.stays = found.stays || given[arg]
			found.leaves = found.leaves || object[arg]
			continue
		}
		if object[arg] {
			inside.object |= 1 << i
		}
		if given[arg] {
			inside.given |= 1 << i
		}
	}
	for _, callee := range callees {
		if !hasBody(callee) {
			outside = true
			name = callee.Name()
			continue
		}
		inside.fn = callee
		found.add(k.read(inside))
	}
	if !outside || name == "Read" || name == "ReadAt" {
		return
	}
	for i, holder := range args {
		holder = unboxed(holder)
		switch typ := holder.Type().Underlying().(type) {
		case *types.Pointer, *types.Map, *types.Chan:
		case *types.Interface:
			if typ.NumMethods() == 0 {
				continue
			}
		default:
			continue
		}
		for j, value := range args {
			if i != j {
				note(holder, value)
			}
		}
	}
}

// Whose the memory is that a value refers to.
type memoryOwner int

const (
	// memoryOfCall is made by the body, or by a caller that is not the library.
	memoryOfCall memoryOwner = iota
	memoryGiven
	memoryOfObject
	memoryElsewhere
)

// memoryOf says whose memory a value refers to. `seen` has the values on the way to it: one
// that a loop comes back to adds nothing to what its other sources say.
func memoryOf(value ssa.Value, call keptCall, seen map[ssa.Value]bool) memoryOwner {
	if seen[value] {
		return memoryOfCall
	}
	seen[value] = true
	switch value := value.(type) {
	case *ssa.Alloc, *ssa.MakeMap, *ssa.MakeSlice, *ssa.MakeChan, *ssa.Const:
		return memoryOfCall
	case *ssa.Parameter:
		for i, param := range call.fn.Params {
			if param != value {
				continue
			}
			switch {
			case i > 63:
				return memoryElsewhere
			case call.object&(1<<i) != 0:
				return memoryOfObject
			case call.given&(1<<i) != 0:
				return memoryGiven
			}
			return memoryOfCall
		}
	case *ssa.UnOp:
		// What is read from an own variable can be of any other object.
		if owner := memoryOf(value.X, call, seen); owner != memoryOfCall {
			return owner
		}
	case *ssa.FieldAddr:
		return memoryOf(value.X, call, seen)
	case *ssa.Field:
		return memoryOf(value.X, call, seen)
	case *ssa.IndexAddr:
		return memoryOf(value.X, call, seen)
	case *ssa.Slice:
		return memoryOf(value.X, call, seen)
	case *ssa.ChangeType:
		return memoryOf(value.X, call, seen)
	case *ssa.ChangeInterface:
		return memoryOf(value.X, call, seen)
	case *ssa.MakeInterface:
		return memoryOf(value.X, call, seen)
	case *ssa.Convert:
		return memoryOf(value.X, call, seen)
	case *ssa.Phi:
		most := memoryOfCall
		for _, edge := range value.Edges {
			most = max(most, memoryOf(edge, call, seen))
		}
		return most
	case *ssa.Call:
		// An append makes its list longer.
		if builtin, ok := value.Call.Value.(*ssa.Builtin); ok && builtin.Name() == "append" {
			return memoryOf(value.Call.Args[0], call, seen)
		}
	}
	return memoryElsewhere
}

// recovers says whether a function deferred in a body can end a panic, after which the
// body returns what its named results have.
func recovers(fn *ssa.Function) bool {
	for _, block := range fn.Blocks {
		for _, instr := range block.Instrs {
			deferred, ok := instr.(*ssa.Defer)
			if !ok {
				continue
			}
			callee := deferred.Call.StaticCallee()
			if callee == nil {
				return true
			}
			for _, block := range callee.Blocks {
				for _, instr := range block.Instrs {
					if call, ok := instr.(*ssa.Call); ok {
						if builtin, ok := call.Call.Value.(*ssa.Builtin); ok && builtin.Name() == "recover" {
							return true
						}
					}
				}
			}
		}
	}
	return false
}
