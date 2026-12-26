# Runtime graph activation

The API server can keep known optional graphs dormant and compile them later. A host enables or disables one graph id at a time after serve. Bundle names stay in the host.

## Startup

Register the default catalog with [`Setup::graph`](../crates/quantum-agent-api/src/launch.rs) or [`GraphRegistry::register`](../crates/quantum-agent-api/src/registry.rs). Those graphs compile before serve and get a default assistant.

Declare a known optional graph with [`Setup::dormant_graph`](../crates/quantum-agent-api/src/launch.rs). The factory does not run at default startup. [`Setup::initially_enable`](../crates/quantum-agent-api/src/launch.rs) compiles that graph and marks it active before serve.

[`GraphRegistry::ids`](../crates/quantum-agent-api/src/registry.rs) lists graphs that can run now. [`GraphRegistry::known_ids`](../crates/quantum-agent-api/src/registry.rs) lists every declared id.

## After serve

Custom routes receive `Extension<App>`. Call [`AppState::set_graph_active`](../crates/quantum-agent-api/src/state.rs) with one graph id.

Enable compiles the dormant factory once, writes the deterministic system default assistant, then sets the active flag. Disable clears the flag and keeps the stored assistant row. Repeating the same toggle returns `changed = false`. An unknown id, a factory error, or a metadata error does not return success.

Disable hides that system default assistant from search and count before pagination, from MCP tool listing, and from direct UUID reads. `GET`, `DELETE`, graph, schemas, and subgraphs go through the authorized assistant lookup. `PATCH`, versions, and latest apply the same hide in those handlers. Cron create treats the hidden default UUID as missing on in-memory and PostgreSQL stores. A new run fails because the graph is inactive. A run that already holds `Arc<Graph>` may finish.

Custom assistants of a disabled graph stay listed, including after restart when that graph is dormant and uncompiled. Listing does not compile the graph. Their runs fail while the graph is inactive.

## Scope

Activation is single-process. Runtime toggles do not survive restart. After restart the process uses the startup catalog. Leftover default assistant rows stay stored and stay hidden while the graph is inactive.
