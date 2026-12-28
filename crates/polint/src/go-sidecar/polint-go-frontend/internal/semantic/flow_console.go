package semantic

import (
	"go/token"
	"go/types"
	"slices"
	"strings"

	"golang.org/x/tools/go/ssa"
)

// What a default logger writes can end there only where the program cannot read it back.
// That is said of a closed list: a value that is nothing but the standard output or error
// of the process or `io.Discard`, and what the library makes of those alone. Anything else,
// a writer of the program first of all, keeps the calls of the logger followed.

// programStores has what the program stores in the fields of its types and in package
// variables.
type programStores struct {
	library *libraryCallers
	scanned bool
	fields  map[*types.Var][]ssa.Value
	globals map[*ssa.Global][]ssa.Value
	// reflects says that the program stores something by reflection, and redirects that it
	// gives a logger object another writer after it was made, or can do so unseen.
	reflects, redirects bool
}

func newProgramStores(library *libraryCallers) *programStores {
	return &programStores{
		library: library,
		fields:  make(map[*types.Var][]ssa.Value),
		globals: make(map[*ssa.Global][]ssa.Value),
	}
}

func (s *programStores) scan() {
	if s.scanned {
		return
	}
	s.scanned = true
	for _, fn := range s.library.cg.inOrder() {
		for _, block := range fn.Blocks {
			for _, instr := range block.Instrs {
				if store, ok := instr.(*ssa.Store); ok {
					switch address := store.Addr.(type) {
					case *ssa.FieldAddr:
						if field := fieldVariable(address.X.Type(), address.Field); field != nil {
							s.fields[field] = append(s.fields[field], store.Val)
						}
					case *ssa.Global:
						s.globals[address] = append(s.globals[address], store.Val)
					}
				}
				if boxed, ok := instr.(*ssa.MakeInterface); ok && canonicalTypeString(boxed.X.Type()) == "*log.Logger" {
					s.redirects = true
				}
				for _, operand := range instr.Operands(nil) {
					used, ok := (*operand).(*ssa.Function)
					if !ok || used.Object() == nil || used.Object().Pkg() == nil {
						continue
					}
					switch used.Object().Pkg().Path() {
					case "reflect":
						s.reflects = s.reflects || storesByReflection(used.Name())
					case "log":
						s.redirects = s.redirects || used.Name() != "SetOutput" && strings.HasPrefix(used.Name(), "SetOutput") || used.Name() == "SetOutput" && used.Signature.Recv() != nil
					}
				}
			}
		}
	}
}

// storesByReflection says whether a function of `reflect` stores something, or gives an
// address to store something at.
func storesByReflection(name string) bool {
	return strings.HasPrefix(name, "Set") || strings.HasPrefix(name, "Append") || strings.Contains(name, "Addr") || name == "Copy"
}

// installs says whether a call gives reflection an object to store something in, in a
// program that does so.
func (s *programStores) installs(call *flowStmt) bool {
	if !slices.Contains(call.Callees, "reflect.ValueOf") {
		return false
	}
	s.scan()
	return s.reflects
}

// console are the variables of the library whose content goes away.
var console = map[string]bool{"os.Stdout": true, "os.Stderr": true, "io.Discard": true}

// madeOfWriters are the functions of the library that give a writer, a handler or a logger
// that writes to nothing but the ones it is given. The handlers also get options.
var madeOfWriters = map[string]bool{
	"io.MultiWriter":                    true,
	"log.New":                           true,
	"log/slog.New":                      true,
	"log/slog.NewJSONHandler":           true,
	"log/slog.NewTextHandler":           true,
	"(*log.Logger).Writer":              true,
	"(*log/slog.Logger).Handler":        true,
	"(*log/slog.Logger).With":           true,
	"(*log/slog.Logger).WithGroup":      true,
	"(*log/slog.JSONHandler).WithAttrs": true,
	"(*log/slog.JSONHandler).WithGroup": true,
	"(*log/slog.TextHandler).WithAttrs": true,
	"(*log/slog.TextHandler).WithGroup": true,
	"(log/slog.Handler).WithAttrs":      true,
	"(log/slog.Handler).WithGroup":      true,
}

// defaultLoggers give a default logger, or one that writes where it does. What that is given
// is looked at where it is given.
var defaultLoggers = map[string]bool{"log.Default": true, "log.Writer": true, "log/slog.Default": true, "log/slog.With": true}

// goesAway says whether all that is written to a value, or logged by it, goes to the
// console.
func (s *programStores) goesAway(value ssa.Value) bool {
	s.scan()
	seen := make(map[ssa.Value]bool)
	work := []ssa.Value{value}
	for len(work) > 0 {
		value := work[len(work)-1]
		work = work[:len(work)-1]
		if seen[value] {
			continue
		}
		seen[value] = true
		from, ok := s.writesTo(value)
		if !ok || len(seen) > maxHeldSteps {
			return false
		}
		work = append(work, from...)
	}
	return true
}

// writesTo are the values that a writer or a logger is or writes to, or not ok when it is
// none of the known ones. The console writes to none.
func (s *programStores) writesTo(value ssa.Value) ([]ssa.Value, bool) {
	switch value := value.(type) {
	case *ssa.MakeInterface:
		return []ssa.Value{value.X}, true
	case *ssa.ChangeInterface:
		return []ssa.Value{value.X}, true
	case *ssa.Phi:
		return value.Edges, true
	case *ssa.Parameter:
		return s.given(value)
	case *ssa.UnOp:
		if value.Op != token.MUL {
			return nil, false
		}
		return s.storedAt(value.X)
	case *ssa.Field:
		return s.storedInField(fieldVariable(value.X.Type(), value.Field))
	case *ssa.Call:
		return s.madeBy(value, 0)
	case *ssa.Extract:
		if call, ok := value.Tuple.(*ssa.Call); ok {
			return s.madeBy(call, value.Index)
		}
	}
	return nil, false
}

// given are the arguments that a parameter can be, if all of them are seen.
func (s *programStores) given(value *ssa.Parameter) ([]ssa.Value, bool) {
	search := &heldSearch{h: s.library.held, known: true, seen: make(map[ssa.Value]bool)}
	search.parameter(value)
	return search.work, search.known && len(search.work) > 0
}

// storedAt are the values that are stored in a variable, if all of them are seen. The
// program stores nothing in a variable of the console, and gives its address to nobody.
func (s *programStores) storedAt(address ssa.Value) ([]ssa.Value, bool) {
	held := s.library.held
	held.scan()
	switch address := address.(type) {
	case *ssa.Global:
		if held.handed[address] {
			return nil, false
		}
		stored := s.globals[address]
		if console[address.Pkg.Pkg.Path()+"."+address.Name()] {
			return nil, len(stored) == 0
		}
		return stored, hasSource(s.library.prog, address.Pkg.Pkg) && len(stored) > 0
	case *ssa.FieldAddr:
		return s.storedInField(fieldVariable(address.X.Type(), address.Field))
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
		return stored, len(stored) > 0
	}
	return nil, false
}

func (s *programStores) storedInField(field *types.Var) ([]ssa.Value, bool) {
	held := s.library.held
	held.scan()
	if field == nil || held.handed[field] || held.other[field] || s.reflects || field.Pkg() == nil || !hasSource(s.library.prog, field.Pkg()) {
		return nil, false
	}
	return s.fields[field], len(s.fields[field]) > 0
}

// madeBy are the writers, handlers and loggers that the result of a call writes to.
func (s *programStores) madeBy(call *ssa.Call, at int) ([]ssa.Value, bool) {
	common := call.Common()
	name, args := "", common.Args
	if common.IsInvoke() {
		name = "(" + canonicalTypeString(common.Value.Type()) + ")." + common.Method.Name()
		args = append([]ssa.Value{common.Value}, args...)
	} else if callee := common.StaticCallee(); callee != nil {
		if hasBody(callee) {
			var given []ssa.Value
			for _, block := range callee.Blocks {
				if ret, ok := block.Instrs[len(block.Instrs)-1].(*ssa.Return); ok && at < len(ret.Results) {
					given = append(given, ret.Results[at])
				}
			}
			return given, len(given) > 0
		}
		name = functionName(callee)
	}
	if defaultLoggers[name] {
		return nil, true
	}
	if !madeOfWriters[name] {
		return nil, false
	}
	switch name {
	case "log.New", "(*log.Logger).Writer":
		return args[:1], !s.redirects
	case "io.MultiWriter":
		written := packedArguments(args)
		return written, written != nil
	case "log/slog.NewJSONHandler", "log/slog.NewTextHandler":
		return args[:1], s.callNothing(args[1])
	}
	return args[:1], true
}

// callNothing says whether options of a handler are known to have no function: under every
// name they have, they are nil or made by a literal that gives none, and are only read
// from then on.
func (s *programStores) callNothing(options ssa.Value) bool {
	seen := make(map[ssa.Value]bool)
	work := []ssa.Value{options}
	for len(work) > 0 {
		options := work[len(work)-1]
		work = work[:len(work)-1]
		if seen[options] {
			continue
		}
		seen[options] = true
		switch options := options.(type) {
		case *ssa.Const:
			continue
		case *ssa.Phi:
			work = append(work, options.Edges...)
		case *ssa.Parameter:
			given, ok := s.given(options)
			if !ok {
				return false
			}
			work = append(work, given...)
		case *ssa.Alloc:
		default:
			return false
		}
		names, ok := onlyRead(options)
		if !ok || len(seen) > maxHeldSteps {
			return false
		}
		work = append(work, names...)
	}
	return true
}

// onlyRead are the further names that options get where they are used, if they are used for
// nothing but to give fields other than a function a value, and as the options of a handler.
func onlyRead(options ssa.Value) (names []ssa.Value, ok bool) {
	for _, use := range *options.Referrers() {
		switch use := use.(type) {
		case *ssa.DebugRef:
		case *ssa.Phi:
			names = append(names, use)
		case *ssa.FieldAddr:
			if !givesNoFunction(use) {
				return nil, false
			}
		case *ssa.Call:
			callee := use.Call.StaticCallee()
			if callee == nil {
				return nil, false
			}
			if name := functionName(callee); name == "log/slog.NewJSONHandler" || name == "log/slog.NewTextHandler" {
				continue
			}
			if !hasBody(callee) || len(callee.Params) != len(use.Call.Args) {
				return nil, false
			}
			for at, arg := range use.Call.Args {
				if arg == options {
					names = append(names, callee.Params[at])
				}
			}
		default:
			return nil, false
		}
	}
	return names, true
}

// givesNoFunction says whether the address of a field is used for nothing but to store
// something there that is not a function.
func givesNoFunction(field *ssa.FieldAddr) bool {
	for _, use := range *field.Referrers() {
		switch use := use.(type) {
		case *ssa.DebugRef:
		case *ssa.Store:
			_, isNil := use.Val.(*ssa.Const)
			if use.Addr != field || isFunction(use.Val.Type()) && !isNil {
				return false
			}
		default:
			return false
		}
	}
	return true
}
