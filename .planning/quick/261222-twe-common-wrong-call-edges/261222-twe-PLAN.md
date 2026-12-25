# Correct the most common wrong call edges of the TypeScript engine

- Resolve `this.m()`, `this.#m()` and private fields only within the class that declares them, and pair each receiver with the method its own lookup finds.
- Read a local at the value it had when it was copied. Treat React's `useCallback` as returning its argument, not calling it. Follow `.call`, `.apply` and forwarded `arguments`.
- Follow functions stored in an object's own properties or an array's elements when a dynamic key reads them. Keep such calls open and conservative.
- Serve every result through the existing `CallGraph` view. Cover each construct with a fixture that failed first, keep joined graphs equal to the whole program, and compare accuracy and cost with the previous release.
