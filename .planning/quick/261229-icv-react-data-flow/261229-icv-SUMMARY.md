---
status: complete
---

# Answer `flows()` for React apps: summary

- A place that takes a value has a name that ends with `=`: `location.href=`, `(?).href=`, `jsx#a.href=`, `react-router-dom#Link.to=`. The value is argument 0, so models and questions work as for a call. The `=` keeps these names apart from functions: a question about `open` does not find `<Dialog open={...}>`. A property of an object that is not known is a heuristic sink.
- A tag calls its component with the object of its attributes and children, at the edge the call graph already had. A tag whose variable can hold anything but one function of the program also gets an open call named after the tag, so a wrapped component, a class and a component of a package are always reported.
- `useState` gives a list of a value and an object that stands for its setter. The solver's shared memory then carries the setter through closures, custom hooks and props. A call that can reach nothing but a setter is closed; any other stays open.
- What a hook or a query gives back is data: `value` in `[[app.callbacks]]`, in the vocabulary of the platform methods. The call graph does not read it.
- An awaited value and its promise no longer widen each other, lists that are written out keep positions, and a shared variable that only holds constants or variables of the environment has nothing below it. These were the causes of most false flows.
- The steps of a query, the other methods of the client, the function that sets a state and `navigate` are named inside the first `flows()` call (`ts/flow/objects.rs`): their objects are followed through the flow program. In the call graph the same names cost every rule memory and time, also one that asks no flow question.
- Not followed, and reported: `memo`, `forwardRef`, classes, context, reducers, `<a {...rest}>`, a function given to a component that calls it with a value. Not told apart: what one query returns for several kinds of page, and the callers of a helper that takes a callback.
- Go answers are the same as before to the byte.
