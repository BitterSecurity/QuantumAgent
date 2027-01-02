# Changelog

## Unreleased

- PostgreSQL conversation searches now advertise another page only when an additional matching row exists. A full final page reports its actual end, consistent with memory storage. No database migration is required ([PR #73](https://github.com/BitterSecurity/QuantumAgent/pull/73)).

- Individual thread GET responses now include a strong ETag. Clients can send it in If-Match on PATCH to prevent overwriting a newer conversation. A stale tag returns 412 without writing. No migration is required. External metadata stores must implement thread_modify_if to accept conditional writes ([PR #72](https://github.com/BitterSecurity/QuantumAgent/pull/72)).
- Order threads with equal search values by descending thread ID in memory and wrapped metadata stores, matching PostgreSQL for canonical UUIDs. Tied results may change pages. No data migration is needed ([PR #71](https://github.com/BitterSecurity/QuantumAgent/pull/71)).
- Update the CLI manifest reader to TOML 1.2.3. Existing project manifests require no conversion ([PR #38](https://github.com/BitterSecurity/QuantumAgent/pull/38)).
- Update the isolated server load benchmark lockfile to Tokio 1.55.1, Serde 1.0.230, IndexMap 2.15.0 and UUID 1.30.0. No application upgrade or data migration is required ([PR #49](https://github.com/BitterSecurity/QuantumAgent/pull/49)).
- Proposed `PgMeta::connect_existing` for metadata verification without automatic schema migrations. Missing, duplicate and unsupported migration histories are refused. Existing server startup behavior is unchanged ([PR #69](https://github.com/BitterSecurity/QuantumAgent/pull/69)).
- Install from Git in the README, CLI guide and harness README until 0.0.5 is published, because crates.io has no such version. State that the CLI does not build on Windows. Redesign the README as one linked page, and let the public source audit skip its Korean-text check for binary files ([PR #70](https://github.com/BitterSecurity/QuantumAgent/pull/70)).
- Update CLI termination signal handling to signal-hook 0.4.7. No project configuration changes are required ([PR #39](https://github.com/BitterSecurity/QuantumAgent/pull/39)).
- Proposed server-owned config for active default assistants. A registered graph can set its default assistant config at startup, reconcile changes on restart, and clear stale config when removed while client PATCH remains restricted. Consumers can set per-graph recursion limits through the framework once they qualify a new source pin; Decepticon's current pin and WorkV1 compatibility are unchanged ([PR #68](https://github.com/BitterSecurity/QuantumAgent/pull/68); [Decepticon #2044](https://github.com/BitterSecurity/Decepticon/issues/2044)).
- Add opt-in authentication for fresh PostgreSQL cron imports and later API writes. A host-held key binds the verified source digest, mutation count, and complete live cron state; same-credential SQL edits and disabled-trigger edits fail verification and cannot be signed by a later API write. Decepticon must provision and preserve `QUANTUM_CRON_AUTH_KEY_HEX`, enable the counter before import, then seal and verify its source. Existing populated targets need a verified reimport; host-key compromise and whole-database rollback require separate recovery checks ([PR #67](https://github.com/BitterSecurity/QuantumAgent/pull/67); [Decepticon #2107](https://github.com/BitterSecurity/Decepticon/pull/2107)).
- Proposed authenticated PostgreSQL Store mutation history for fresh non-vector imports. A key kept outside the database signs the source-bound import and each API or TTL mutation before commit; same-credential SQL cause spoofing now fails the authenticated check, and a wrong key rolls writes back. Existing unsigned journals remain diagnostic. Consumers must provision the key, bind a verified source receipt, and qualify backup recovery separately ([PR #66](https://github.com/BitterSecurity/QuantumAgent/pull/66); [Decepticon #2105](https://github.com/BitterSecurity/Decepticon/pull/2105)).
- Refresh compatible workspace lockfile versions including Tokio 1.55.1, rustls 0.23.49 and UUID 1.30.0. Dependency requirements and persisted data formats are unchanged ([PR #63](https://github.com/BitterSecurity/QuantumAgent/pull/63)).
- Proposed import-key binding for authenticated assistant journals. An API mutation now checks that its installed signing key matches the sealed import before commit, so key loss or accidental replacement cannot append a mixed-key history; signed experimental rows without the binding fail closed and need verified reimport ([PR #65](https://github.com/BitterSecurity/QuantumAgent/pull/65); [Decepticon #2099](https://github.com/BitterSecurity/Decepticon/pull/2099)).
- Proposed authenticated assistant journal transitions for fresh imported PostgreSQL targets. A per-install key held outside PostgreSQL signs the import and each API mutation before commit; a read-only verifier rejects the measured same-credential SQL `api_delete` cause spoof. Existing unsigned journals remain diagnostic. The key must be provisioned and preserved by the consuming installer; whole-database rollback and host-key compromise remain separate recovery boundaries ([PR #64](https://github.com/BitterSecurity/QuantumAgent/pull/64); [Decepticon #2099](https://github.com/BitterSecurity/Decepticon/pull/2099)).
- Proposed deterministic coverage of the PostgreSQL checkpoint batch-window boundary and timing-independent integration checks for concurrent save durability. No production saver behavior changes ([PR #62](https://github.com/BitterSecurity/QuantumAgent/pull/62)).
- Update the checkpoint encryption dependencies to EAX 0.6.1 and AES 0.9.4 together. Existing encrypted checkpoints retain the same byte format and need no migration ([PR #37](https://github.com/BitterSecurity/QuantumAgent/pull/37)).
- Proposed opt-in PostgreSQL assistant/version mutation journal for empty targets. It records row keys and SHA-256 before/after digests in the mutation transaction, rejects unclassified SQL writes, and checks a sealed import baseline plus live rows without blocking classified assistant API edits. A disposable PostgreSQL 17 restart and logical schema restore were tested. Existing populated targets cannot be retroactively certified; any SQL writer able to set the custom cause setting can spoof a classified change. Whole-volume rollback, Decepticon importer wiring, and production backup restore remain separate gates ([PR #61](https://github.com/BitterSecurity/QuantumAgent/pull/61); [Decepticon #2034](https://github.com/BitterSecurity/Decepticon/issues/2034)).
- Proposed value-free framework diagnostics for invalid tool arguments, `Command.update` results and list result counts. The default `ToolNode` and `ValidationNode` messages retain field paths, error kinds, expected shapes and a corrective retry step; the previous Pydantic-style input values and detailed text are no longer emitted. Custom `HandleToolErrors` and `FormatError` callbacks and raw tool start or successful output events keep their existing contracts ([PR #60](https://github.com/BitterSecurity/QuantumAgent/pull/60)).
- Update JSON Schema validation to 0.68.0 for A2UI and synchronize the benchmark lockfile. Remote reference fetching remains disabled ([PR #40](https://github.com/BitterSecurity/QuantumAgent/pull/40)).

- Report invalid tool output as `tool-error` before any graph update, with a bounded diagnostic that does not include tool data. Emit `tool-finished` only after output normalization succeeds. Tool execution and graph results are unchanged ([PR #59](https://github.com/BitterSecurity/QuantumAgent/pull/59)).

- Proposed opt-in PostgreSQL Store mutation journal for an empty, non-vector Store. It records original and changed Item rows atomically with API writes and TTL deletion, then verifies them after restart. Existing Stores are refused instead of inventing history. Full-volume rollback and assistant, cron, and vector recovery remain separate gates ([PR #58](https://github.com/BitterSecurity/QuantumAgent/pull/58); [Decepticon #2034](https://github.com/BitterSecurity/Decepticon/issues/2034)).

- Proposed fail-closed `quantum-agent dev` state restore: report malformed or rejected records, preserve the original file after a failed reload, and reject PostgreSQL import of JSON that lacks absolute assistant-version ordinals. Store export now reports read errors instead of saving an incomplete snapshot ([PR #57](https://github.com/BitterSecurity/QuantumAgent/pull/57); [issue #56](https://github.com/BitterSecurity/QuantumAgent/issues/56)).

- Preserve duplicate assistant version rows and first-match restore behavior with a PostgreSQL source ordinal key. Existing unique-version rows upgrade in place at ordinal zero; new rows append past occupied ordinals. Creating an assistant rejects a requested order that conflicts with stored history without changing the current record. In-memory listings and dev-state roundtrips keep equal-version order, but dev-state export does not retain absolute PostgreSQL ordinals and full-history restore requires an empty target. Decepticon migration must supply its absolute source indexes through a verified importer, and its graph-id restore semantics remain a separate compatibility gate ([PR #55](https://github.com/BitterSecurity/quantum-agent/pull/55)).

- Proposed preservation of a delayed run's stored due time when a worker restarts. Pending runs imported from v2 retain their remaining wait or become eligible immediately after the due time; retries of runs already started keep their existing behavior ([PR #54](https://github.com/BitterSecurity/QuantumAgent/pull/54)).

- Restore Decepticon-compatible bounded thread transcripts using selected checkpoint channels, scope binding and a 1 MiB page cap. Unsupported savers fail closed; PostgreSQL and memory savers implement the projection ([PR #53](https://github.com/BitterSecurity/QuantumAgent/pull/53)).

- Prepare the 0.0.5 lockstep workspace release and update installation examples for the grouped activation API ([PR #52](https://github.com/BitterSecurity/QuantumAgent/pull/52)). This is proposed until registry publication.
- Add grouped activation for known optional API graphs. The batch prepares graphs and applies default assistant metadata atomically before changing active flags; active system defaults reject deletion and non-description mutations. Coordination is process-local; release and live host verification remain pending ([issue #8](https://github.com/BitterSecurity/QuantumAgent/issues/8), [PR #51](https://github.com/BitterSecurity/QuantumAgent/pull/51)).
- Prepare the 0.0.4 lockstep crate release so `quantum-agent-harness` can publish `FileInfo.is_symlink`. Refresh `benchmarks/server-load/Cargo.lock` so the separate server-load workspace records the new path crate versions ([PR #48](https://github.com/BitterSecurity/QuantumAgent/pull/48)).

## 0.0.4 (2026-12-26)

- Put every published workspace crate, including `quantum-agent-harness`, on version 0.0.4 ([PR #48](https://github.com/BitterSecurity/QuantumAgent/pull/48)). Harness listing rows now include last-component `is_symlink` from [PR #47](https://github.com/BitterSecurity/QuantumAgent/pull/47). crates.io `quantum-agent-harness` 0.0.3 has no `is_symlink` field. The lockstep version is 0.0.4 because a harness-only 0.0.4 cannot package against published `quantum-agent-llm` 0.0.1, which has no `gateway` feature.
- Enforce the shared SDK version and historical consumer contract. Render local PNGs from the completed Mermaid drawing rather than fetching the script twice ([PR #41](https://github.com/BitterSecurity/quantum-agent/pull/41)).

- Report subscription errors through the fallible SDK API. Check offline consumer compatibility across feature sets, compare dependency inventories and export CycloneDX SBOMs and Rustdoc in [PR #41](https://github.com/BitterSecurity/quantum-agent/pull/41).

- Add a gateway connection to `quantum-agent-llm` (feature `gateway`): every model call goes through one LLM gateway, a LiteLLM proxy first, chosen by `QUANTUM_AGENT_GATEWAY_*` variables. A model's wire (Chat Completions, Responses or Anthropic Messages) comes from the gateway's `/model/info`, then the model name, then the wires the gateway serves, and the existing `ChatOpenAi` and `ChatAnthropic` are built for it. `init_chat_model` uses the gateway when one is configured, with keyword arguments. Errors, streams, prices, the serving deployment, sessions and reasoning round trips follow the LiteLLM v1.113.0 behavior documented in `crates/quantum-agent-llm/GATEWAY.md`. The harness reads the vendor behind a gateway alias and the gateway's context limit, and no longer retries a gateway's budget refusal.
- Move `quantum-agent-harness` into this workspace with its history, as `crates/quantum-agent-harness`, `examples/harness`, `examples/fs-agent`, `templates/`, and `docs/harness/`. The graph examples moved to `examples/graph`. The harness keeps version 0.0.3 and depends on the workspace crates by path. `quantum-agent new` now fetches the agent templates from this repository, and `--harness-rev` is now `--templates-rev`.
- Declare the internal dependencies once in `[workspace.dependencies]`, check the crate layers in `tools/layers.toml`, keep the formatting and Clippy ceilings per package in `tools/budgets.txt`, and run `cargo deny` from `tools/check.sh`.
- Harness: Move the runnable examples to `examples/` and the file-agent comparison to `examples/fs-agent/` as workspace members tested against this checkout, check the README example with a test, rename `tools/consumer-check.sh` to `tools/template-check.sh`, and rename the changelog file to `CHANGELOG.md` in [PR #14](https://github.com/BitterSecurity/quantum-agent-harness/pull/14).
- Harness: Add a security policy, code of conduct, issue and pull request templates, Dependabot updates, and a `cargo deny` license, source, and advisory check. Update `serde_json` to 1.0.157 for RUSTSEC-2026-0649 and RUSTSEC-2026-0650. See [PR #13](https://github.com/BitterSecurity/quantum-agent-harness/pull/13).
- Harness: Record the verified 0.0.3 publication and registry consumer in [PR #12](https://github.com/BitterSecurity/quantum-agent-harness/pull/12).
- Label the README benchmark results as measurements of an earlier Rust runtime, show every recorded result where it is worse or no different, add the December 4 Postgres and Redis per-run counts, and generate the README table from the recorded data.
- Add a server load benchmark in `benchmarks/server-load` that builds this repository's API server and the Python LangGraph Agent Server and measures both under the same open-loop load, with its method, environment, and cost model.
- Add a security policy, code of conduct, issue and pull request templates, Dependabot updates, and a `cargo deny` license, source, and advisory check. Update `serde_json` to 1.0.157 for RUSTSEC-2026-0650.
- Document the `quantum-agent` CLI: installation, commands, `quantum-agent.json`, and how it selects the Quantum Agent source.
- Add `tests-integration`, which rebuilds four LangGraph tutorials on the workspace crates and checks their transcripts offline. Wait for PostgreSQL's final ready line in `tools/check.sh --services`.
- Test every UUID spelling on the thread routes, run stream join, and thread WebSocket, including exact stored keys on the WebSocket.
- Add a security policy, code of conduct, issue and pull request templates, Dependabot updates, and a `cargo deny` license, source, and advisory check. Update `serde_json` to 1.0.157 for RUSTSEC-2026-0650.
- Document the `quantum-agent` CLI: installation, commands, `quantum-agent.json`, and how it selects the Quantum Agent source.
- Add `tests-integration`, which rebuilds four LangGraph tutorials on the workspace crates and checks their transcripts offline. Wait for PostgreSQL's final ready line in `tools/check.sh --services`.
- Normalize thread and run UUIDs for API lookups and streaming while preserving the requested spelling in response headers. Existing exact thread keys remain addressable.
- Test every UUID spelling on the thread routes, run stream join, and thread WebSocket, including exact stored keys on the WebSocket.
- Resolve thread state with its latest run's graph, enforce cron references, and record cancellations of pending runs before answering.
- Upgrade PostgreSQL API and worker processes together. The cron migration removes records whose assistant or thread is missing and adds foreign keys for those references.
- Attribute database failures to the failed thread or assistant operation.
- Require a matching `release/v<version>` PR branch for workspace version changes. Keep crates.io uploads under the maintainer's control.
- Add a Rust CI workflow and document the release process for the published workspace crates.

## 0.0.1 (2026-12-06)

- Publish the Quantum Agent runtime, checkpoint backends, graph building blocks, SDK, API server, CLI, and runnable examples as public source.
- Document installation, examples, API mapping, source provenance, and third-party license terms.
- Exclude private development plans, local benchmark material, and a consumer fixture pinned to a private Git commit from the public source tree.

The private development history contains the detailed pre-public change record. This public repository begins with one initial commit.

## Quantum Agent Harness

Release history of the `quantum-agent-harness` crate, imported from its former repository. Its versions are 0.0.1 to 0.0.3. Version 0.0.4 is the first lockstep release with the other workspace crates.

### 0.0.3 (2026-12-08)

Published from [PR #11](https://github.com/BitterSecurity/quantum-agent-harness/pull/11) as [v0.0.3](https://github.com/BitterSecurity/quantum-agent-harness/releases/tag/v0.0.3). A separate Cargo consumer compiled against the registry checksum `431d7bd3143be983d9b5fb263a77f275ceb62994a9826c5e72de44081c5fc116`.

- Add a request-scoped summarization observer so hosts can report compaction progress and distinguish a summarizer failure from a main-model failure. See [PR #10](https://github.com/BitterSecurity/quantum-agent-harness/pull/10) and [Decepticon #1303](https://github.com/BitterSecurity/Decepticon/issues/1303).
- Consolidate release history into the repository-root `CHANGELOG.md` of that repository and update the release procedure to use it in [PR #10](https://github.com/BitterSecurity/quantum-agent-harness/pull/10).
- Include graph configuration in all three Harness templates so projects scaffolded by `quantum-agent new` can run with `quantum-agent dev`.
- Upgrade note: `SummarizationMiddleware` constructors retain their behavior. A direct struct literal must set the new `observer` field, usually to `None`.

[Compare 0.0.2 to 0.0.3](https://github.com/BitterSecurity/quantum-agent-harness/compare/v0.0.2...v0.0.3).

### 0.0.2 (2026-12-07)

- Make `create_quantum_agent(model, AgentOpts)` the tool-free composition entry point. The former preassembled constructor is now `create_quantum_agent_preset(model, QuantumAgentOpts)`. When upgrading from 0.0.1, rename calls that pass `QuantumAgentOpts` to `create_quantum_agent_preset`.
- Add opt-in core file tools, a shell tool for executing backends, and an application-owned browser tool.
- Add pull request and `main` CI, contribution guidance, and a manual release procedure.

### 0.0.1 (2026-12-06)

- Publish the Rust harness on GitHub and crates.io with English documentation and examples.
- Add `SandboxBackend` and `SandboxTransport` for remote file operations. Searches have time and result limits, and media reads return typed content blocks. The transport host supplies access controls.
- Expose a snapshot of run state through `BackendCx::state`, while `BackendCx::files` includes pending writes.
- Allow middleware to exclude declared checkpoint channels from external graph input with `omit_from_input`. Middleware updates and checkpoint resumes retain access.
- Stabilize the `apps/fs-agent` UTF-8 golden search case by searching the error file directly.
- Add three standalone Rust example projects and `templates/index.json` as their catalogue.
- Add external consumer examples and offline recorded-model checks.
- Re-export the Quantum Agent runtime and LLM crates from the library root.
- Rename the public Rust API to `create_quantum_agent`, `QuantumAgentOpts`, and `default_summary_prompt`, and provide a prelude.
- Add workspace checks for formatting, build, tests, Clippy, documentation, dependency boundaries, naming, examples, and templates.
- Port the Deep Agents 0.7.41 API and behavior to Rust on Quantum Agent. See [PROVENANCE.md](PROVENANCE.md#harness).
