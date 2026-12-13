# TS app call graph and honest data flow

`CallGraph::edges` serves conservative package targets through import
bindings and conservative application callbacks and client targets through
the platform model. The same graph powers walks and CLI rules. The TS
frontend now visits JSX handlers in both function discovery and lowering,
and handles the app constructs covered by the recorded cases. The file and
syntax layer cache versions changed with the extracted facts.

`DataFlow::flows` records missing coverage for JS and TS files while keeping
any Go results. The dominance ceiling stays visible on control flow.
An outside rule exercises each model and the coverage change through JSON
diagnostics. The pinned app lane compares calls observed in Vitest workers.
The local census prints pooled totals and separates package imports from
other external targets.

The initial package comparison exposed the cost of linking object spread
to an unknown source's entire prototype chain. Copying known own fields
and leaving the result open restored all measured library tiers, with no
lost edges or wrong exact targets in either plan. Shared owner and module
indexes remove repeated scans. The pull request carries the measurements
and review evidence.
