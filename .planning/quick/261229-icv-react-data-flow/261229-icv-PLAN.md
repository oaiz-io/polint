# Answer `flows()` for React apps

- Name the places of a page that are no call, so that a rule can ask for them: an attribute of a tag, a property write such as `location.href = x`, and a method chosen between two constant names.
- Follow a value where React moves it: props, children and spread props into a component, state and its setter, and the hooks and queries that give back what a function returns.
- Remove the false flows that would grow with that: positions and fields lost at `await`, and constant text taken for an object.
- Add source and sink kinds for the browser, React Router and `@oaiz/sdk` as rows in the existing model files. No new public name.
- A flow through a component, a state, a hook or a query is never exact. What is not followed is named by its own unknown, so an answer that lost a value is not called complete.
- Go answers stay as they are, and a rule that asks for no flows pays nothing.
- Each step starts with a failing program in the table tests. The rule-author surface gets a test that behaves like an outside user.
