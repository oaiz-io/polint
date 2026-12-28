package semantic

import (
	"go/token"
	"go/types"
	"strings"

	"golang.org/x/tools/go/ssa"
)

// A library package can keep an object that its functions work on: `log.Print` is
// `Print` of the logger that `log.Default` gives. Such an object is a variable of the
// package. Where the program gives it something of its own (`log.SetOutput(&b)`), a call
// of such a function is written as one of the method on what the variable holds. The call
// that the program has stays, and only names the function. A program that never does so
// has no use for the variable, and its calls stay as they are.

// defaultObject is the object of one package.
type defaultObject struct {
	// name is the package variable that holds it. No name of the program is like it.
	name string
	typ  *types.Pointer
}

// defaults finds the packages whose object the program gives something.
type defaults struct {
	library *libraryCallers
	objects map[*types.Package]*defaultObject
	changed map[*types.Package]bool
	// named are the functions of such packages that a call can reach by a value.
	named map[string]*types.Func
}

func newDefaults(library *libraryCallers) *defaults {
	return &defaults{
		library: library,
		objects: make(map[*types.Package]*defaultObject),
		changed: make(map[*types.Package]bool),
		named:   make(map[string]*types.Func),
	}
}

// of is the object of a package, if a function `Default` gives one.
func (d *defaults) of(pkg *types.Package) *defaultObject {
	if pkg == nil {
		return nil
	}
	object, ok := d.objects[pkg]
	if !ok {
		if fn, isFunc := pkg.Scope().Lookup("Default").(*types.Func); isFunc && !hasSource(d.library.prog, pkg) {
			signature := fn.Type().(*types.Signature)
			if signature.Params().Len() == 0 && signature.Results().Len() == 1 {
				if typ, isPointer := signature.Results().At(0).Type().(*types.Pointer); isPointer {
					object = &defaultObject{name: pkg.Path() + ".*", typ: typ}
				}
			}
		}
		d.objects[pkg] = object
	}
	return object
}

// method is the method of the object that a function of its package stands for: it has
// the same name and the same parameters.
func (o *defaultObject) method(fn *types.Func) *types.Func {
	signature := fn.Type().(*types.Signature)
	if signature.Recv() != nil {
		return nil
	}
	found, _, _ := types.LookupFieldOrMethod(o.typ, false, fn.Pkg(), fn.Name())
	method, ok := found.(*types.Func)
	if !ok || !types.Identical(method.Type().(*types.Signature).Params(), signature.Params()) {
		return nil
	}
	return method
}

// replaces says whether a function puts another object in the place of the package's.
func (o *defaultObject) replaces(fn *types.Func) bool {
	params := fn.Type().(*types.Signature).Params()
	return fn.Name() == "SetDefault" && params.Len() == 1 && types.Identical(params.At(0).Type(), o.typ)
}

// scan reads which objects the program changes, and by what name a function of their
// packages can be called.
func (d *defaults) scan() {
	asked, set := make(map[*types.Package]bool), make(map[*types.Package]bool)
	for fn := range d.library.cg.funcs {
		for _, block := range fn.Blocks {
			for _, instr := range block.Instrs {
				call, _ := instr.(ssa.CallInstruction)
				for _, operand := range instr.Operands(nil) {
					used, ok := (*operand).(*ssa.Function)
					if !ok {
						continue
					}
					declared, ok := used.Object().(*types.Func)
					if !ok || d.of(declared.Pkg()) == nil {
						continue
					}
					pkg := declared.Pkg()
					method := declared.Type().(*types.Signature).Recv() != nil
					if !method {
						d.named[functionName(used)] = declared
						asked[pkg] = asked[pkg] || declared.Name() == "Default"
					}
					if !strings.HasPrefix(declared.Name(), "Set") || !d.givesObject(declared, call) {
						continue
					}
					if method {
						set[pkg] = true
					} else {
						d.changed[pkg] = true
						if pkg.Path() == "log/slog" {
							// The other logger then writes to this one.
							for _, other := range d.library.prog.AllPackages() {
								if other.Pkg.Path() == "log" && d.of(other.Pkg) != nil {
									d.changed[other.Pkg] = true
								}
							}
						}
					}
				}
			}
		}
	}
	for pkg := range set {
		if asked[pkg] {
			d.changed[pkg] = true
		}
	}
}

// givesObject says whether a call gives a function an object that the program can have:
// not one that is a variable of the library (`os.Stderr`).
func (d *defaults) givesObject(fn *types.Func, call ssa.CallInstruction) bool {
	params := fn.Type().(*types.Signature).Params()
	refers := false
	for i := range params.Len() {
		refers = refers || d.library.refers(params.At(i).Type(), 0)
	}
	if !refers || call == nil || call.Common().StaticCallee() == nil {
		return refers
	}
	for _, arg := range call.Common().Args[len(call.Common().Args)-params.Len():] {
		value := beforeAny(arg)
		if boxed, ok := value.(*ssa.MakeInterface); ok {
			value = boxed.X
		}
		if loaded, ok := value.(*ssa.UnOp); ok && loaded.Op == token.MUL {
			if global, ok := loaded.X.(*ssa.Global); ok && !hasSource(d.library.prog, global.Pkg.Pkg) {
				continue
			}
		}
		return true
	}
	return false
}

// defaultCalls are the statements for what a call does to the object of a package. `row`
// is the call as it is written.
func (b *flowBuilder) defaultCalls(call ssa.CallInstruction, row *flowStmt) []*flowStmt {
	defaults := b.library.defaults
	var stmts []*flowStmt
	for _, name := range row.Callees {
		fn := defaults.named[name]
		if fn == nil || !defaults.changed[fn.Pkg()] {
			continue
		}
		object := defaults.of(fn.Pkg())
		held := func(object *defaultObject) (variable, value int) {
			variable, value = b.packageVariable(object), b.newSlot('.')
			stmts = append(stmts, &flowStmt{Op: "load", Dst: slotRef(value), A: variable, Step: "*"})
			return variable, value
		}
		on := func(value int, method string, args []int) *flowStmt {
			return &flowStmt{
				Op: "call", Callees: []string{method}, Algorithm: row.Algorithm, Mode: row.Mode,
				Args: append([]int{value}, args...), Implied: true,
			}
		}
		if method := object.method(fn); method != nil {
			_, value := held(object)
			twin := on(value, declaredName(method), row.Args)
			twin.Dst, twin.Error, twin.Variadic = row.Dst, row.Error, row.Variadic
			if row.Spread > 0 {
				twin.Spread = row.Spread + 1
			}
			stmts = append(stmts, twin)
		} else if fn.Name() == "Default" {
			_, value := held(object)
			stmts = append(stmts, &flowStmt{Op: "copy", Dst: row.Dst, A: value})
		} else if object.replaces(fn) {
			stmts = append(stmts, &flowStmt{Op: "store", A: b.packageVariable(object), B: row.Args[0], Step: "*"})
			for pkg := range defaults.changed {
				if other := defaults.of(pkg); fn.Pkg().Path() == "log/slog" && pkg.Path() == "log" {
					_, value := held(other)
					stmts = append(stmts, on(value, "(*log.Logger).SetOutput", row.Args))
				}
			}
		} else {
			continue
		}
		row.OnlyNames = len(row.Callees) == 1
	}
	return stmts
}

// packageVariable is the slot for the address of the variable that holds an object.
func (b *flowBuilder) packageVariable(object *defaultObject) int {
	for _, global := range b.body.Globals {
		if global.Name == object.name {
			return global.Slot
		}
	}
	slot := b.newSlot('.')
	b.body.Globals = append(b.body.Globals, flowName{Slot: slot, Name: object.name})
	return slot
}

// declaredName is the name of a method in the way functionName writes it.
func declaredName(method *types.Func) string {
	return "(" + canonicalTypeString(method.Type().(*types.Signature).Recv().Type()) + ")." + method.Name()
}
