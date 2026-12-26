# Answer `flows()` for TypeScript and JavaScript: summary

- The first `flows()` call lowers the scanned files again with their value moves (string building, destructuring, defaults, compound assignment) and translates each body. The stored MIR stays the same for every other reader, so the call graph does not depend on which rules run.
- An exact flow is a whole value over local steps and exact calls into a sink named by its import or global. Library functions, properties, captured variables, callbacks, arguments after a spread and steps that need an exception are conservative. A plain JavaScript handler is recognised by its `req` and `res` parameters and is heuristic.
- Four unknowns are new: a value that leaves the program, a sink's value of unknown origin, a construct or a write to a shared object that is not followed, and a kind without a model. A function handed to unknown code has parameters of unknown origin, also when the program calls it itself.
- A table of small programs with the truth and the expected answer guards both directions: no flow is lost in silence, and none is claimed that is not there.
- Go answers do not change. What can change one applies to strict programs only, and Go shares the parts that save work.
- `forbidden()` still answers TypeScript from the value-flow graph.
