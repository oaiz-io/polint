# Answer `flows()` for TypeScript and JavaScript

- Translate every TypeScript and JavaScript function into the flow program the existing taint solver reads, on the first question a rule asks. Callees come from the refined call graph and its tiers.
- Never lose a value in silence: what is not followed is an unknown, and an answer is complete only when every tracked value was followed and every sink's value has a known origin.
- Keep library knowledge in data: a first set of models for Node and the web platform, in the format Go uses, and `[[ts_flow_*]]` tables for a repository's own.
- Go answers stay as they are, and a rule that asks for no flows pays nothing.
