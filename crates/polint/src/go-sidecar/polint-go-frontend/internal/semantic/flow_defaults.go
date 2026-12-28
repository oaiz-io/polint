package semantic

import (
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
	// hidden says that the object can be changed in a way that is not followed.
	hidden bool
}

// defaults finds the packages whose object the program gives something.
type defaults struct {
	library *libraryCallers
	objects map[*types.Package]*defaultObject
	changed map[*types.Package]bool
	// named are the functions of such packages that a call can reach by a value.
	named map[string]*types.Func
	// plain and structured are the default objects of the two loggers of the library.
	plain, structured *defaultObject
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
	for _, fn := range d.library.cg.inOrder() {
		for _, block := range fn.Blocks {
			for _, instr := range block.Instrs {
				call, _ := instr.(ssa.CallInstruction)
				if store, ok := instr.(*ssa.Store); ok {
					// `*log.Default() = *other`.
					if object := d.of(libraryPackage(store.Addr.Type())); object != nil && types.Identical(store.Addr.Type(), object.typ) {
						object.hidden, set[libraryPackage(store.Addr.Type())] = true, true
					}
				}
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
					}
					if _, ok := instr.(*ssa.MakeInterface); ok {
						d.of(pkg).hidden = true // Reflection can call it.
					}
				}
				// Behind an interface, it is not seen what the object is given.
				if boxed, ok := instr.(*ssa.MakeInterface); ok {
					if pkg := libraryPackage(boxed.X.Type()); d.of(pkg) != nil && types.Identical(boxed.X.Type(), d.of(pkg).typ) {
						set[pkg] = true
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
	// The two loggers of the library write to one another until both are replaced: a
	// structured one to the plain one, and the plain one to one that is set as the default.
	for _, pkg := range d.library.prog.AllPackages() {
		if object := d.of(pkg.Pkg); object != nil && pkg.Pkg.Path() == "log" {
			d.plain = object
		} else if object != nil && pkg.Pkg.Path() == "log/slog" {
			d.structured = object
		}
	}
	if d.plain != nil && d.structured != nil {
		either := false
		for pkg := range d.changed {
			either = either || d.objects[pkg] == d.plain || d.objects[pkg] == d.structured
		}
		for pkg, object := range d.objects {
			if either && object != nil && (object == d.plain || object == d.structured) {
				d.changed[pkg] = true
			}
		}
	} else {
		d.plain, d.structured = nil, nil
	}
}

// libraryPackage is the package that declares the type a pointer points to.
func libraryPackage(typ types.Type) *types.Package {
	if named, ok := types.Unalias(pointee(typ)).(*types.Named); ok {
		return named.Obj().Pkg()
	}
	return nil
}

// givesObject says whether a call gives a function an object whose content the program can
// read: not one that writes to a variable of the library (`os.Stderr`).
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
		if !d.library.stores.goesAway(arg) {
			return true
		}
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
		if object == defaults.structured && !b.linked {
			b.linked = true
			value := b.newSlot('.')
			stmts = append(stmts,
				&flowStmt{Op: "load", Dst: slotRef(value), A: b.packageVariable(defaults.plain), Step: "*"},
				&flowStmt{Op: "store", A: b.packageVariable(object), B: value, Step: "*"})
		}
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
			if object.hidden || object == defaults.structured && defaults.plain.hidden {
				stmts = append(stmts, &flowStmt{Op: "call", Algorithm: "assumed", Iface: "a default logger that is changed", Args: row.Args})
			}
			if row.Spread > 0 {
				twin.Spread = row.Spread + 1
			}
			stmts = append(stmts, twin)
		} else if fn.Name() == "Default" {
			_, value := held(object)
			stmts = append(stmts, &flowStmt{Op: "copy", Dst: row.Dst, A: value})
		} else if object.replaces(fn) {
			stmts = append(stmts, &flowStmt{Op: "store", A: b.packageVariable(object), B: row.Args[0], Step: "*"})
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
