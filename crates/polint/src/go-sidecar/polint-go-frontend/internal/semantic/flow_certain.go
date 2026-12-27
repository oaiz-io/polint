package semantic

import (
	"go/types"
	"strconv"
	"strings"

	"golang.org/x/tools/go/ssa"
	"golang.org/x/tools/go/types/typeutil"
)

// certainMoves are the stores and loads through an address that move the value
// they name, whatever else the program does: no other store can replace what is
// stored before a load sees it, and no load can see another value.
//
// Two kinds of memory are that simple. One is a local variable whose address goes
// nowhere: every store to it is known. The other is a field no statement assigns
// once the object that has it is made. All other memory, elements included, can
// hold another value by the time it is read.
type certainMoves struct {
	moves map[ssa.Instruction]bool
	// changed holds the fields that can get another value after their object is
	// made.
	changed map[*types.Var]bool
	// handed holds the types whose objects were looked through already, as a value
	// and behind a pointer.
	handed [2]typeutil.Map
}

// maxTypeDepth stops at a generic type that holds ever larger instances of itself.
const maxTypeDepth = 32

func findCertainMoves(funcs map[*ssa.Function]bool) *certainMoves {
	c := &certainMoves{
		moves:   make(map[ssa.Instruction]bool),
		changed: make(map[*types.Var]bool),
	}
	fills := make(map[*ssa.Store]bool)
	for fn := range funcs {
		for _, block := range fn.Blocks {
			for at, instr := range block.Instrs {
				if alloc, ok := instr.(*ssa.Alloc); ok {
					findFills(alloc, block.Instrs[at+1:], fills)
					c.ownVariable(alloc)
				}
			}
		}
	}
	for fn := range funcs {
		for _, block := range fn.Blocks {
			for _, instr := range block.Instrs {
				c.findChanges(instr, fills)
			}
		}
	}
	for fn := range funcs {
		for _, block := range fn.Blocks {
			for _, instr := range block.Instrs {
				switch instr := instr.(type) {
				case *ssa.UnOp:
					if isLoad(instr) && c.settled(instr.X) {
						c.moves[instr] = true
					}
				case *ssa.Store:
					if fills[instr] && c.settled(instr.Addr) {
						c.moves[instr] = true
					}
				}
			}
		}
	}
	return c
}

// findFills adds the stores that make a new object: the first to each of its
// places, before anything else uses the object. rest is the block after it.
func findFills(alloc *ssa.Alloc, rest []ssa.Instruction, fills map[*ssa.Store]bool) {
	places := map[ssa.Value]string{alloc: ""}
	var filled []string
	for _, instr := range rest {
		switch instr := instr.(type) {
		case *ssa.DebugRef:
			continue
		case *ssa.FieldAddr:
			if place, ok := places[instr.X]; ok {
				places[instr] = fieldPlace(place, instr.Field)
				continue
			}
		case *ssa.Store:
			_, self := places[instr.Val]
			if place, ok := places[instr.Addr]; ok && !self && !overlapsAny(place, filled) {
				filled = append(filled, place)
				fills[instr] = true
				continue
			}
		}
		for _, operand := range instr.Operands(nil) {
			if _, ok := places[*operand]; ok {
				return
			}
		}
	}
}

// findChanges notes the fields an instruction can give another value: one it
// assigns, one whose address it passes on, and those of an object it hands over
// as an interface, which is how the library gets an object to fill, or as an
// unsafe pointer.
func (c *certainMoves) findChanges(instr ssa.Instruction, fills map[*ssa.Store]bool) {
	switch instr := instr.(type) {
	case *ssa.Store:
		if !fills[instr] {
			c.changePlace(instr.Addr)
		}
	case *ssa.FieldAddr:
		for _, use := range *instr.Referrers() {
			switch use := use.(type) {
			case *ssa.DebugRef, *ssa.FieldAddr, *ssa.UnOp:
				continue
			case *ssa.Store:
				if use.Addr == instr && use.Val != instr {
					continue
				}
			}
			c.changePlace(instr)
			return
		}
	case *ssa.MakeInterface:
		c.changeBehind(instr.X.Type(), false, 0)
	case *ssa.Convert:
		// An unsafe pointer can be written through as any type.
		if basic, ok := instr.Type().Underlying().(*types.Basic); ok && basic.Kind() == types.UnsafePointer {
			c.changeBehind(instr.X.Type(), false, 0)
		}
	}
}

func (c *certainMoves) changePlace(address ssa.Value) {
	if field, ok := address.(*ssa.FieldAddr); ok {
		if variable := fieldVariable(field.X.Type(), field.Field); variable != nil {
			c.changed[variable] = true
		}
	}
	eachField(pointee(address.Type()), func(field *types.Var) bool {
		c.changed[field] = true
		return true
	})
}

// changeBehind notes the fields of every object that can be reached from a value
// of a type through a pointer, a list or a map.
func (c *certainMoves) changeBehind(typ types.Type, behind bool, depth int) {
	handed := &c.handed[0]
	if behind {
		handed = &c.handed[1]
	}
	if depth > maxTypeDepth || handed.At(typ) != nil {
		return
	}
	handed.Set(typ, true)
	switch typ := typ.Underlying().(type) {
	case *types.Pointer:
		c.changeBehind(typ.Elem(), true, depth+1)
	case *types.Slice:
		c.changeBehind(typ.Elem(), true, depth+1)
	case *types.Map:
		c.changeBehind(typ.Elem(), true, depth+1)
	case *types.Array:
		c.changeBehind(typ.Elem(), behind, depth+1)
	case *types.Struct:
		for i := range typ.NumFields() {
			field := typ.Field(i)
			if behind {
				c.changed[field.Origin()] = true
			}
			c.changeBehind(field.Type(), behind, depth+1)
		}
	}
}

// settled says whether what an address points to stays as it was made: a field,
// or a whole struct, of which no part is changed.
func (c *certainMoves) settled(address ssa.Value) bool {
	field, isField := address.(*ssa.FieldAddr)
	if isField {
		variable := fieldVariable(field.X.Type(), field.Field)
		if variable == nil || c.changed[variable] {
			return false
		}
	}
	typ := pointee(address.Type())
	if _, isStruct := typ.Underlying().(*types.Struct); !isField && !isStruct {
		return false
	}
	return eachField(typ, func(field *types.Var) bool { return !c.changed[field] })
}

// memoryUse is a store to or a load from a place of a variable. A load in a
// closure counts from where the closure is made.
type memoryUse struct {
	place string
	instr ssa.Instruction
	at    ssa.Instruction
}

// ownVariable finds the certain moves of a variable whose address goes nowhere
// but into closures that only read it.
func (c *certainMoves) ownVariable(alloc *ssa.Alloc) {
	var stores, loads []memoryUse
	var follow func(address ssa.Value, place string, closure ssa.Instruction) bool
	follow = func(address ssa.Value, place string, closure ssa.Instruction) bool {
		// The list the compiler makes of variadic arguments is read as elements.
		packed := alloc.Comment == "varargs"
		for _, use := range *address.Referrers() {
			at := closure
			if at == nil {
				at = use
			}
			switch use := use.(type) {
			case *ssa.DebugRef:
			case *ssa.UnOp:
				loads = append(loads, memoryUse{place, use, at})
			case *ssa.Store:
				if use.Val == address || closure != nil {
					return false
				}
				stores = append(stores, memoryUse{place, use, at})
			case *ssa.FieldAddr:
				if !follow(use, fieldPlace(place, use.Field), closure) {
					return false
				}
			case *ssa.IndexAddr:
				if !packed || !follow(use, place+use.Index.String()+".", closure) {
					return false
				}
			case *ssa.Slice:
				if !packed {
					return false
				}
			case *ssa.MakeClosure:
				fn, ok := use.Fn.(*ssa.Function)
				if !ok {
					return false
				}
				for i, binding := range use.Bindings {
					if binding == address && !follow(fn.FreeVars[i], place, at) {
						return false
					}
				}
			default:
				return false
			}
		}
		return true
	}
	if !follow(alloc, "", nil) {
		return
	}
	for _, load := range loads {
		c.moves[load.instr] = true
	}
	for i, store := range stores {
		certain := true
		for j, other := range stores {
			certain = certain && (i == j || !overlaps(store.place, other.place))
		}
		for _, load := range loads {
			certain = certain && (!overlaps(store.place, load.place) || comesBefore(store.at, load.at))
		}
		if certain {
			c.moves[store.instr] = true
		}
	}
}

func isLoad(instr *ssa.UnOp) bool {
	_, ok := instr.X.Type().Underlying().(*types.Pointer)
	return ok
}

func pointee(typ types.Type) types.Type {
	if pointer, ok := typ.Underlying().(*types.Pointer); ok {
		return pointer.Elem()
	}
	return typ
}

// fieldVariable is the field an access names, the same one for each instance of a
// generic type.
func fieldVariable(typ types.Type, index int) *types.Var {
	structure, ok := pointee(typ).Underlying().(*types.Struct)
	if !ok || index >= structure.NumFields() {
		return nil
	}
	return structure.Field(index).Origin()
}

// eachField visits the fields a value of a type holds itself, not behind a
// pointer, until visit says no. It says whether every visit said yes.
func eachField(typ types.Type, visit func(*types.Var) bool) bool {
	switch typ := typ.Underlying().(type) {
	case *types.Array:
		return eachField(typ.Elem(), visit)
	case *types.Struct:
		for i := range typ.NumFields() {
			field := typ.Field(i)
			if !visit(field.Origin()) || !eachField(field.Type(), visit) {
				return false
			}
		}
	}
	return true
}

// A place is a path of fields below a variable (`0.2.`); one holds another when
// it begins with it.
func fieldPlace(place string, field int) string {
	return place + strconv.Itoa(field) + "."
}

func overlaps(left, right string) bool {
	return strings.HasPrefix(left, right) || strings.HasPrefix(right, left)
}

func overlapsAny(place string, others []string) bool {
	for _, other := range others {
		if overlaps(place, other) {
			return true
		}
	}
	return false
}

// comesBefore says whether each run that gets to second passed first before.
func comesBefore(first, second ssa.Instruction) bool {
	if first.Block() != second.Block() {
		return first.Block().Dominates(second.Block())
	}
	for _, instr := range first.Block().Instrs {
		switch instr {
		case first:
			return true
		case second:
			return false
		}
	}
	return false
}
