# RFC 0001: Quantum-inspired state-centric agent computing

- Status: Proposed research; not an implementation or compatibility commitment
- Date: 2026-12-23
- Scope: Agent state semantics, scheduling, and optional inference co-design

## Motivation

Quantum Agent should investigate agents as evolving sets of possible execution states, rather than treating a sequence of conversation turns as the fundamental computational unit. Mutable context is a consequence of state transitions, not the primary objective. A transcript remains useful for audit, replay, and user interfaces, but need not be the authoritative execution state.

As agents spawn subagents and operate in changing environments, candidate actions may become obsolete before execution. Unbounded branching can also cause exponential resource growth. The hypothesis is that explicit state lifecycles and bounded scheduling can improve useful work per unit of compute without sacrificing task quality or correctness.

The term quantum-inspired refers to a classical computational abstraction. This RFC makes no claim of physical quantum superposition, interference, entanglement, or quantum speedup.

## Current foundation

The [README](../../README.md) and [runtime architecture](../RUNTIME_ARCHITECTURE.md) describe a Rust stateful graph framework with reducers, checkpoints, interrupts, streaming, subgraphs, parallel tasks, and a ChatModel abstraction. The harness builds agents on this runtime. These are foundations for experimentation, not evidence that the proposed semantics already exist. The README explicitly distinguishes archived benchmark results from measurements of this repository.

Preserve existing graph, harness, provider, and API behavior. The research should be opt-in and must not block downstream product migrations.

## Proposed state model

Define an agent at logical time t as a set S(t) of candidate states. A candidate has a stable identity, parent/version, immutable observation references, task hypothesis, proposed continuation, dependencies, resource budget, policy scope, and lifecycle status. Scores may express utility or uncertainty; they are not quantum amplitudes or necessarily calibrated probabilities.

An observation o and policy p induce a transition T(S, o, p) -> S'. A collapse rule C selects a permitted subset of candidates for commitment, or defers commitment if evidence is insufficient. Multiple compatible candidates may survive; collapse is not necessarily a single winner.

Suggested lifecycle: proposed -> eligible -> running -> suspended/completed -> committed or discarded. Observation changes can invalidate stale candidates. A new state may fork from a checkpoint using copy-on-write logical state; merge requires explicit reducers and conflict handling, not arbitrary concatenation.

### Distinction from ordinary parallel execution

Parallel execution runs multiple tasks simultaneously. The proposed abstraction instead gives competing or compatible continuations an explicit shared lifecycle, observation-dependent eligibility, deferred execution, and commitment semantics. A candidate can exist without consuming model compute. The research must demonstrate whether these semantics provide measurable benefits over a conventional graph scheduler with equivalent policies; renaming parallel branches is not a contribution.

## Scheduler and invariants

- Maintain a bounded frontier, per-agent and global budgets, depth limits, deadlines, and fair admission. Never assume exponential growth is affordable.
- Prioritize expected utility, dependency readiness, observation freshness, and estimated cost; start with deterministic policies and compare alternatives.
- Cancel or suspend stale work and release resources. Cancellation is best-effort for remote inference; account for work already spent.
- Separate speculative reasoning from externally visible effects. Only committed, authorized actions may execute irreversible effects; enforce scope and approval at execution time.
- Use version checks, idempotency keys, durable checkpoints, and explicit conflict resolution. Do not claim exactly-once external effects without provider support.
- Preserve audit history separately from active state. Record selection reasons, observations, resource use, and cancellation outcomes. Bound active state and separately account for durable storage.

## Context as a projection

Define a provider-specific projection P(state, observation, policy) -> model request. Context may be assembled from stable instructions, relevant observations, working memory, and selected history. Keep stable prefixes where practical, but do not compromise state semantics solely for cache hits. Preserve tool-call/result consistency and provenance. Editing earlier tokens can invalidate downstream KV entries in causal Transformers; context mutation is not free.

## Optional inference co-design

Question: can inference systems treat agent state identity, candidate lifecycles, and transitions as first-class scheduling inputs instead of only independent token sequences?

Propose a capability-negotiated adapter beside the existing ChatModel abstraction. Candidate metadata may include tenant, model/tokenizer revision, state/version, parent, deadline, priority, budget, and cancellation token. Operations below are conceptual, not existing APIs:

| Operation | Meaning |
| --- | --- |
| fork | Register a candidate with shared ancestry; reuse only valid common computation |
| materialize | Project state and submit inference when eligible |
| invalidate | Mark stale state versions and dependent requests |
| commit | Select authorized continuation and release losing candidates |
| release | Drop resource leases; preserve durable audit state |

Ordinary OpenAI-compatible providers must continue working without these capabilities. Treat cache handles as opaque, scoped, revocable hints; never share private KV across tenants or incompatible model, tokenizer, position, attention, or adapter configurations.

At the serving layer, investigate state-aware admission, cancellation, cache affinity, common-prefix sharing, and adaptive GPU allocation. At the backend layer, investigate non-prefix reuse and selective recomputation only with explicit accuracy validation. Arbitrary exact KV reuse after edits is generally not possible in a causal Transformer without respecting downstream dependencies. More radical persistent latent-state or modular-attention designs may require model architecture and training changes.

## Related work and collaboration questions

- [LangGraph](https://github.com/langchain-ai/langgraph): graph state, checkpointing and branching baseline.
- [MemGPT](https://arxiv.org/abs/2310.08560): agent-managed memory; related to context projection, not equivalent to candidate-state semantics.
- [CacheBlend](https://arxiv.org/abs/2405.16444): non-prefix KV reuse with selective recomputation; relevant to backend experiments, not a complete agent state model.
- [SGLang](https://arxiv.org/abs/2312.07104): structured generation and prefix sharing; useful inference baseline.
- [Narwhal](https://narwhal-inference.com/): investigate adaptive disaggregated inference as a complementary serving layer. Can a scheduler consume state lifecycle hints and dynamically allocate resources as candidates become eligible, stale, or committed? Which operations require backend changes rather than routing changes?

These are starting points, not an exhaustive literature review or a novelty claim. No collaboration, benchmark result, or support for proposed APIs is asserted. Verify current upstream implementations and additional related work before publishing research claims.

## Evaluation plan

1. Formalize lifecycle and collapse semantics; build a deterministic simulator using fake models and changing observations.
2. Prototype opt-in state management using existing graph/checkpoint primitives; test fork isolation, stale observations, cancellation, recovery, policy enforcement, and reducer conflicts.
3. Compare conventional sequential ReAct, parallel graph execution with equivalent budgets, and the proposed scheduler. Run 10, 100, and 1,000 logical agents under fixed hardware budgets, varying branching depth, observation rate, context size, and tool latency.
4. Add real-model tests with identical model versions, tasks, tool permissions, sampling settings, and resource limits. Compare stable-prefix projection against state projection with caching on/off; report quality and cost trade-offs.
5. Evaluate optional inference adapter on supported serving backends; compare default routing against lifecycle-aware scheduling, then test selective reuse separately.

Report task success and quality, p50/p95/p99 latency, TTFT, inter-token latency, throughput, input/output/recomputed tokens, cache hit rate, CPU/RAM/VRAM, GPU utilization, wasted speculative work, cancellation latency, checkpoint cost, and cost per successful task. Include repeated runs, variance, hardware/configuration, failures, and reproducible scripts. Distinguish logical candidates from active GPU requests. Do not reuse archived runtime measurements as evidence.

Success requires demonstrated improvement on at least one meaningful workload at comparable task quality and policy correctness, with regressions and limits documented. Negative results are valid; no speedup is assumed.

## Open questions

- What state representation and collapse rule provide advantages over ordinary bounded graph execution?
- How should conflicting observations, stale candidates, and irreversible actions be handled?
- When does speculative work cost more than it saves?
- Which state metadata can inference providers consume without exposing sensitive context?
- Which improvements are achievable with existing models versus requiring new attention or training mechanisms?

## Non-goals

No quantum hardware, mandatory custom inference engine, replacement of all conversation history, unbounded speculation, or immediate changes to public APIs. This RFC does not authorize implementation, claim novelty, or establish benchmark results. Review the state semantics before committing to an inference backend.
