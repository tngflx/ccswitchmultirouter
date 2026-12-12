<div align="center">

# CCSwitchMulti Router

### Provider management, Codex MultiRouter, and multi-model routing for eight coding agents

[![Version](https://img.shields.io/github/v/release/tngflx/ccswitchmultirouter?color=blue&label=version)](https://github.com/tngflx/ccswitchmultirouter/releases)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](https://github.com/tngflx/ccswitchmultirouter/releases)
[![Built with Tauri](https://img.shields.io/badge/built%20with-Tauri%202-orange.svg)](https://tauri.app/)
[![Downloads](https://img.shields.io/github/downloads/tngflx/ccswitchmultirouter/total)](https://github.com/tngflx/ccswitchmultirouter/releases/latest)

[Why this fork](#2-why-this-fork-exists) · [Detailed comparison](#3-detailed-comparison) · [Workflows](#4-what-changes-in-practice) · [Speed and diagnostics](#5-speed-and-diagnostics) · [Screenshots](#6-screenshots) · [Getting started](#7-getting-started) · [Development](#8-development-verification-and-guardrails) · [Limits](#9-limitations-and-honest-boundaries) · [中文概览](#10-中文概览) · [Changelog](CHANGELOG.md) · [Issues](https://github.com/tngflx/ccswitchmultirouter/issues)

</div>

> **Status snapshot — 2026-12-12.** Published release: `v3.20.4-18` (`package.json` version `3.20.4-18`). Committed `main` is `56c02a15e`. Against the locally available `upstream/main` (`8c2fff8ce`, BigStrongSun), this fork is **106 commits ahead and 65 commits behind**; the merge base is `b4741adea` (2026-09-30). A second upstream ref, `ccswitchmulti-upstream/main`, is one commit newer (`35ba0f76c`). This is a **divergence**, not a strict superset: upstream has work this branch has not merged. Items marked **In development** exist in this working tree (183 tracked modifications and roughly 69 untracked files at the time of writing) and are **not** in the published release. No build, install, or live provider verification was performed while writing this document.

---

## 1. What this project is

CCSwitchMulti is a Tauri desktop application that manages provider connections for coding agents and, for Codex, runs a local routing layer so one Codex provider can serve many upstream models.

```
CC Switch (farion1231)
    │  provider database, local proxy, model aggregation, MCP/skills/sessions
    ▼
BigStrongSun CCSwitchMulti (direct upstream)
    │  Codex MultiRouter workbench, schema-v2 routes, mixed official/third-party
    │  models in Codex Desktop, third-party Sub-Agent roles
    ▼
tngflx/ccswitchmultirouter (this fork)
       key-group routing, provider-scoped reasoning, independent Sub-Agent
       effort, opt-in orchestration, guarded turn recovery, Cockpit diagnostics
```

The fork keeps the upstream architecture — one local Codex MultiRouter entry, a database-backed provider/catalog source of truth, and a Rust proxy that compiles effective requests — and changes how credentials, model identity, reasoning effort, recovery, and diagnostics are handled.

**Who it is for.** Users who want a strong main model (often an official GPT/Codex account) to plan and review, while cheaper API models, local vLLM/Qwen, DeepSeek, or GLM models execute the bulk of the work. The statistics page lets you compare requests, tokens, and estimated cost per model; actual savings depend on your task mix, routes, and upstream pricing.

---

## 2. Why this fork exists

The short version of the delta, relative to BigStrongSun's CCSwitchMulti:

1. **Credentials can be a routing dimension.** A single model can round-robin across a pool of API keys, or be exposed as separate group aliases that each select a fixed credential group. Upstream routes select a provider; this fork also lets the chosen model select *which account* pays for it. (`fdbb7263a`, `a253fd795`)
2. **Model catalogs have one authoritative reader and explicit emptiness semantics.** A structurally valid `modelCatalog`, including `{ models: [] }`, wins; legacy `model_catalog` is only a fallback when the canonical field is absent or malformed. Failed refreshes preserve the last usable catalog. Disabled rows stay editable but never enter routes, probes, pickers, or Sub-Agent candidates. (`6eca103ff`, `eb1e51435`, `c41b0fe17`)
3. **Reasoning effort is provider-scoped and parent-independent.** Saved Sub-Agent effort is not overwritten by a parent turn using Max; High, native Max, and **Profile settings** are distinct choices, and maintained Sublyx defaults are applied across request paths. (`4229e8e86`, `c7cdce51c`, `382e19c41`, `49127c262`)
4. **Orchestration is an explicit opt-in profile**, not a catalog trick: a separate orchestrator, worker, optional verifier, and bounded calls/rounds/runtime/output. (`53930dd13`, `docs/orchestration-routing-profiles.md`)
5. **Interrupted turns have a second, narrower recovery layer.** Upstream can reconnect a stream before substantive output; this fork can also submit a guarded `continue` for an eligible interrupted Codex Desktop turn, with separate reconnect and continuation budgets. (`0532ee16d`, `29d9ae805`, `c810d643a`)
6. **Production recovery and development supervision have separate owners.** Rust owns the installed recovery lifecycle; Node owns dev watching and release tooling. A fail-closed pre-push guard keeps pushes on `tngflx/ccswitchmultirouter`, and upstream remotes are fetch-only. (`6fe4be40e`, `55fba0ff6`)
7. **Diagnostics are being consolidated into a Cockpit.** Bounded throughput cohorts, TTFT, reasoning-effort telemetry, scored trials, agent activity, and request outcomes are presented together instead of being scattered across Settings pages. **In development.**
8. **Deterministic work-bound regressions accompany forwarding/session changes.** `pnpm performance:verify` runs a frozen list of tests that fail if redundant whole-history work returns. (`docs/audits/2026-11-23-coordinated-final-source-checks.json`)

These are source-level facts. Where live verification exists it is narrow and called out in [§9](#9-limitations-and-honest-boundaries).

---

## 3. Detailed comparison

### 3.0 How to read these tables

- **Original CC Switch** refers to the pinned upstream snapshot in [the reference index](#11-reference-index).
- **BigStrongSun CCSwitchMulti** is this fork's direct upstream; the comparison uses the linked snapshot plus the local `upstream/main` ref described in the status snapshot.
- **This fork** describes the published `v3.20.4-18` behavior unless a row is marked **In development**.
- Links point to source, tests, guides, or audits so each claim can be checked rather than taken on trust.

### 3.1 Provider, credentials, catalog, and routing

| Capability | Original CC Switch | BigStrongSun CCSwitchMulti | This fork |
| --- | --- | --- | --- |
| Provider selection | **Direct** writes connection settings into the client; **Routing** sends traffic through a local proxy with failover. | Adds a Codex MultiRouter Provider and a workbench for model sources and route rules. | Keeps the same local Codex entry and adds credential-group controls to provider setup and model discovery. |
| Multiple providers in one picker | **Aggregation** merges provider model lists; the selected model determines the provider, with a default for unmatched requests. | Schema-v2 routes select a target provider and either all included models (`all`) or a fixed set (`include`), with prefixes and aliases. | Adds **group-specific aliases** so a model choice also selects the credential group. Exact assignments beat prefixes; longest prefix wins on overlap. ([routing helper](src/components/providers/forms/codexApiKeyGroupRouting.ts)) |
| API keys and OAuth | One connection per provider; official accounts can be registered as providers. | Routes reference providers and auth policies, including managed Codex OAuth. | Third-party keys can be **pooled for shared round robin** or **isolated behind aliases**. A disabled or empty group makes its alias unavailable. (`fdbb7263a`) |
| Catalog source of truth | Aggregation combines configured model lists. | Provider model entries hold IDs, capabilities, and protocol overrides; the picker and Sub-Agent candidates are projected from them. | Adds a single canonical reader contract: a structurally valid `modelCatalog` wins even when empty; legacy fields are fallback-only; disabled rows are preserved but never routable. ([schema helper](src/lib/codexCatalogSchema.ts), [Rust catalog](src-tauri/src/codex_multirouter/catalog.rs)) |
| Refresh and reconciliation | Aggregated lists are refreshed from upstream providers. | Provider refresh updates model entries and route projections. | Group-aware discovery; a failed refresh keeps the last usable catalog; only a complete successful refresh disables models that disappeared upstream. Removed/renamed aliases, candidates, overrides, and key groups are reconciled at save and runtime boundaries. (`6eca103ff`, `eb1e51435`, `a253fd795`) |
| Model identity | Model IDs and aliases are mostly provider-local. | Aliases and `upstreamModel` can differ; target identity is resolved per route. | Unified identity matching prevents alias/canonical mismatches from silently changing the selected credential or protocol. (`c41b0fe17`) |
| Protocol handling | Local routing converts supported formats, including Claude in Codex. | Responses, Chat Completions, and Anthropic Messages with per-model protocol selection. | Mixed-protocol refresh binds API-declared protocol data to the current endpoint and model; routed parent and child requests use the selected model's native reasoning controls. (`c7cdce51c`, `92a862509`) |
| Provider save workflow | Standard validation before save. | Provider form with protocol/model settings. | Unverified-save path with an explicit confirm dialog, error handling, and protocol overrides, so a partial catalog does not block configuration. (`264eb3a3f`, `2f135ba05`, `083cb8653`) |
| Traffic admission | Proxy failover/breaker behavior. | Route-level provider selection. | Ported traffic-admission policy with bounded per-route permits and explicit rejection replay; generic 503s are not blindly retried. (`6b133760d`, `c810d643a`) |
| Contract checking | No versioned schema snapshot in the manager. | Request Health checks and protocol probes. | Versioned OpenAI Responses contract snapshot plus a read-only drift checker; catalog recommendations are derived from declared capabilities. (`b10cfdc48`, [contracts](contracts/README.md)) |

### 3.2 Reasoning, Sub-Agents, and orchestration

| Capability | Original CC Switch | BigStrongSun CCSwitchMulti | This fork |
| --- | --- | --- | --- |
| Sub-Agent candidates | Aggregation supplies a combined model picker. | Third-party candidates and managed roles are configured in the router plan. | V2 candidates are reconciled from the current provider catalog; blocked models are reported instead of silently inheriting a parent capability. (`26639371d`, `c0747ff0b`) |
| Parent/child effort | Client-side model selection only. | Role-level reasoning settings exist. | A plan-level setting offers **High**, **native Max**, or **Profile settings**. Saved lower effort stays independent of a parent using Max; unknown or unsupported efforts preserve the child's existing policy. ([guide](docs/guides/subagent-reasoning-effort.md), `4229e8e86`) |
| Provider-scoped effort contracts | Not applicable. | Generic reasoning capability data. | Provider-scoped contracts and Ultra mappings are isolated so one gateway's declaration cannot leak into another provider's picker or wire claims. (`c7cdce51c`, `959a5414a`) |
| Maintained Sublyx defaults | Not applicable. | Sublyx models appear as third-party rows. | Maintained default effort is applied consistently across request paths, including replay and Sub-Agent turns. (`382e19c41`, `49127c262`, `d4fb4c48c`) |
| Orchestration | No separate planning/execution/review model roles. | Sub-Agent roles exist but are not a bounded orchestration profile. | Opt-in profile with orchestrator, worker, optional verifier, and call/round/runtime/output caps; tools use a shared protocol and client-side approval. ([contract](docs/orchestration-routing-profiles.md), `53930dd13`) |
| Sub-Agent concurrency | Client-controlled. | Codex role configuration. | **In development:** a card reads/writes `agents.max_concurrent_threads_per_session` (1–6) with format-preserving atomic writes and legacy-key cleanup. |
| Agent activity | Not exposed in the manager. | No dedicated activity surface. | **In development:** opt-in Codex `hooks.json`, bounded hook input (256 KiB), local activity DB, and generated `AGENTS.md` template preview/write. |
| Suspicious instruction monitoring | Not exposed. | No tripwire. | **In development:** opt-in tripwire (`CCSWITCH_INSTRUCTION_TRIPWIRE=1`), 64 KiB per stream / 8 KiB per frame caps, three category bits; no raw text crosses the IPC boundary. |

### 3.3 Recovery, reliability, and diagnostics

| Capability | Original CC Switch | BigStrongSun CCSwitchMulti | This fork |
| --- | --- | --- | --- |
| Stream retry | Failover to another configured provider. | Reconnect eligible streams before substantive output, with a retry policy. | Adds an **unlimited reconnect** option for eligible reconnects, shared terminal-error classification, and a check that replay evidence has settled before spending the retry budget. (`ac4e83f19`, `c810d643a`) |
| Interrupted turn recovery | No turn-level continuation. | Stream-level recovery only. | Aggressive mode can submit a guarded `continue` after partial output, rechecking the turn, current activity, and a separate one-to-three attempt budget. Hard limits, billing/auth errors, and user cancellation stop recovery. (`0532ee16d`, `29d9ae805`) |
| Recovery ownership | Proxy-side failover. | Proxy and desktop lifecycle handlers. | Rust owns installed recovery; Node owns dev supervision. Watchdog is armed before proxy startup so a port failure cannot block recovery. ([recovery audit](docs/audits/2026-11-17-recovery-ownership-reaudit.md)) |
| Dev lifecycle safety | Manual restart workflows. | Guarded rebuild/watchdog paths. | `pnpm dev` no longer schedules backend rebuilds by default; build fingerprinting, typed native-exit outcomes, one reserved retry pause, and process-identity-verified exit observation prevent PID reuse mistakes. |
| Request Health | Basic request/usage tracking. | MultiRouter listener/takeover status and recent forwarding. | Large-request diagnostics with structural size/token findings, actual input and cache token counts when reported, and redacted findings. (`337efbb27`, `f2be3f20b`) |
| Session history | Browse, search, reopen sessions. | Codex history repair for provider/index changes. | Adds a session handover path and marks compressed sessions as viewable but **not exportable** by Backup & Restore. |
| Owner Remote | Not available. | Not available. | Opt-in, passkey-protected local browser console for viewing a selected conversation and a guarded Continue action. ([guide](docs/guides/codex-owner-remote-access.md)) |
| Storage hygiene / compatibility | Not exposed. | Not exposed. | **In development:** Cockpit cards for Codex storage hygiene, compatibility checks, and OpenAI status. |
| Usage accounting | Tracks requests, tokens, estimated cost, quotas where available. | Per-model usage alongside router status. | Successful completions with missing usage are logged as **Usage unavailable** and excluded from token, cost, and throughput totals; the UI shows an explicit unavailable state rather than a misleading zero. ([contracts](contracts/README.md)) |

### 3.4 Observability and measurement (in development)

These items are present in the working tree but not in `v3.20.4-18`.

| Capability | Before | What this working tree adds |
| --- | --- | --- |
| Health UI | Settings-embedded Request Health panel. | A dedicated **Cockpit** dashboard with reorderable cards: summary, request outcomes, throughput, reasoning effort, OpenAI status, watchdog, and compatibility/hygiene cards. Watchdog status moved from Settings to Cockpit. |
| Throughput triage | A single rate or no rate. | Bounded 24 h/7 d cohorts with p50 output rate, TTFT p50/p95, and input-token p50. Causes are ranked as rate limit, upstream unavailable, stream interrupted, delayed start, or unknown, using error counts from the same bounded window. ([panel](src/components/cockpit/CockpitThroughput.tsx), [backend](src-tauri/src/proxy/request_health/throughput.rs)) |
| Reasoning-effort telemetry | Effort was configured but not compared. | Requested/forwarded effort, protocol, service tier, Sub-Agent flag, first-visible time, visible/reasoning tokens, and cost availability, aggregated into comparable cohorts. |
| Scored trials | No paired comparison tool. | `scripts/compare-reasoning-efforts.mjs` compares matched trials offline and supports a benchmark mode with task-level pass/quality scores, per-attempt cost, retries, and child calls. ([guide](docs/guides/reasoning-effort-benchmark.md)) |
| Work-count regressions | Correctness tests only. | `pnpm performance:verify` fails closed if an expected work-bound test is missing or skipped; `pnpm scripts:check` inventories cached and untracked sources. |

### 3.5 Tooling, ownership, release, and localization

| Capability | Original CC Switch | BigStrongSun CCSwitchMulti | This fork |
| --- | --- | --- | --- |
| Remote ownership | Upstream-managed remotes. | Upstream-managed remotes. | `origin` is the only writable remote and points at `tngflx/ccswitchmultirouter`; BigStrongSun remotes are fetch-only with disabled push URLs. A fail-closed pre-push guard and `pnpm git:remotes:check` enforce this. (`6fe4be40e`) |
| Tooling language | Mixed legacy scripts. | Legacy install verification scripts. | Repository-owned `.ps1/.psm1/.psd1` files are prohibited; new tooling is Rust or JavaScript with Node tests. `pnpm scripts:check` enforces the boundary. (`55fba0ff6`) |
| Release workflow | Tag push publishes; manual dispatch is a dry run. | Tag push or manual run against an existing tag can publish. | Manual run on `main` checks full CI for the selected commit, builds and validates five platform targets, verifies updater signatures, generates `latest.json`, tags the verified commit, and publishes. ([workflow](.github/workflows/release.yml)) |
| Verification gates | Standard frontend/backend checks. | Standard checks. | Adds `typecheck`, `catalog:verify`, `contract:check`, `performance:verify`, `scripts:check`, `git:remotes:check`, `upstream:check`, lifecycle/dev-recovery suites, and a fail-closed unit-test runner. See [§8](#8-development-verification-and-guardrails). |
| Localization | Multiple locale files. | Localized upstream UI. | Four locales (en, zh, ja, zh-TW), English-first shell metadata, persisted language as the only startup override, and quick language switching; drafts survive language re-renders. (`276b7c851`, `135c7d201`) |
| Source organization | Large monolithic modules. | Large backend/frontend modules. | Large test bodies are extracted into `include!`-backed files (not deleted tests), keeping implementation files readable while preserving coverage. |

### 3.6 Representative commits

The comparison above is implemented across 106 commits ahead of `upstream/main`. Useful anchors:

| Theme | Commits |
| --- | --- |
| Key groups and provider save | `fdbb7263a`, `a253fd795`, `264eb3a3f`, `2f135ba05`, `083cb8653` |
| Catalog authority and reconciliation | `c41b0fe17`, `6eca103ff`, `7e725813b`, `48c04fef3`, `eb1e51435` |
| Reasoning and Sub-Agents | `92a862509`, `c7cdce51c`, `c0747ff0b`, `4229e8e86`, `49127c262`, `382e19c41` |
| Orchestration | `c7184b8b8`, `53930dd13` |
| Retry, recovery, continuation | `ac4e83f19`, `c810d643a`, `0532ee16d`, `29d9ae805` |
| Request Health and contracts | `337efbb27`, `f2be3f20b`, `b10cfdc48` |
| Tooling, CI, release, ownership | `6fe4be40e`, `55fba0ff6`, `593d0ffc6`, `4cdccfeb6`, `5d473b16b`, `56c02a15e` |
| Localization | `276b7c851`, `135c7d201`, `68fef3561` |

---

## 4. What changes in practice

### Run an official main model alongside third-party workers

Activate one local MultiRouter Provider in Codex Desktop. Map an official GPT model to managed Codex OAuth, a DeepSeek model to its API provider, and a local Qwen model to vLLM. A schema-v2 route can follow all included models of a provider (`all`) or stay pinned to a selected subset (`include`). Provider edits supply the updated endpoint, protocol, and capabilities to the next request; restart Codex Desktop to reload the picker.

```mermaid
flowchart LR
    Picker["Codex model picker"] --> Router["One local MultiRouter Provider"]
    Router -->|Official GPT model| Official["Codex OAuth provider"]
    Router -->|DeepSeek model| Remote["DeepSeek API provider"]
    Router -->|Local Qwen model| Local["Local vLLM provider"]
```

### Choose pooled or isolated API keys per model

Two accounts on the same gateway both serve `team-model`. The provider form can fetch a model list with each group's credentials, then choose how the accounts are used:

| Mode | What you select in Codex | What the proxy does |
| --- | --- | --- |
| **Shared round robin** | `team-model` | Pools eligible keys for that model, removes duplicates, and rotates through the pool. |
| **Isolated aliases** | `team-model--ccg-team-a` or `team-model--ccg-team-b` | Sends the original upstream model ID `team-model` with a key from the selected group. Disabled or empty groups have no usable alias. |

Exact model assignments take precedence over prefixes; among overlapping prefixes, the longest match wins. Each group has its own key-selection strategy.

### Refresh a provider with mixed protocols

When one gateway serves some models over Responses and others over Chat Completions, protocol information is tied to the current endpoint and model. Unresolved models can be probed, and separately configured Responses/Chat providers can be grouped as one model source after mixed-protocol support is confirmed. A complete refresh can disable disappeared remote models while keeping custom rows editable; a failed or partial refresh preserves the saved selection.

### Set main-agent and Sub-Agent reasoning independently

A main turn can use Max while a marked Sub-Agent uses High on a model that declares High support. Choose **High**, **Max**, or **Profile settings** under *All Sub-Agent reasoning effort* for the router plan. Max requires native Max from the child's model; unknown or unsupported efforts leave the child's saved policy untouched. The V2 preview shows when a model cannot use the override. Saved lower/extra-high/Ultra values from older configurations remain read-only legacy values rather than being silently migrated.

### Run a profile with separate planning, execution, and review

An enabled profile's picker entry can use one model for planning, another for execution, and an optional third for review. Worker calls, rounds, runtime, and output tokens are capped. For requests with tools, client and worker use the same protocol for native tool calls and the client approves execution.

```mermaid
flowchart LR
    Profile["Selected profile"] --> Plan["Orchestrator plans"]
    Plan --> Work["Worker executes"]
    Work -->|Verifier disabled| Reply["Return result"]
    Work -->|Verifier enabled| Verify["Verifier reviews"]
    Verify -->|Accepted| Reply
    Verify -->|Revision within budget| Work
    Verify -->|Budget exhausted| Stop["End the run"]
```

### Recover a dropped stream and inspect what happened

| Scenario | Behavior in this fork |
| --- | --- |
| Temporary overload or disconnect before substantive output | Safe and Aggressive modes can retry an eligible request through the proxy. |
| Codex Desktop turn interrupted after partial output | Aggressive mode can submit a `continue` for an eligible failed turn after rechecking the turn, current activity, and the separate continuation budget. |
| Hard usage limit, billing/authentication error, or user cancellation | Automatic recovery stops. |

**Stream Retry Activity** shows the route or model, attempt, and retry wait. **Request Health** identifies retained history, tool schemas, and media as contributors to request size, and uses reported input/cache counts when available. The opt-in **Owner Remote** console adds a passkey-protected local view and guarded Continue action.

### Connect other clients to the local endpoint

The OpenAI-compatible API page provides a base URL, API key, and model ID for Cline's **OpenAI Compatible** provider. For Kilo it produces environment variables and an OpenAI SDK example using `http://127.0.0.1:15722/v1`. This sidecar is a different entry point from the Codex takeover proxy; its health check does not prove Codex takeover succeeded. ([templates](src/lib/openai/externalProfile.ts))

### Publish from main with one workflow

Push an unused version with matching package, Tauri, and Cargo versions, then run **Actions → Release → Run workflow** on `main`. The workflow checks full CI for that commit, validates the updater signing key, builds Windows x64/ARM64, Linux x64/ARM64, and universal macOS, validates packages and signatures, generates `latest.json`, tags the verified commit, and publishes the draft. ([instructions](CONTRIBUTING.md#batch-github-releases))

```mermaid
flowchart LR
    Main["Run workflow on main"] --> CI["Check full CI for selected commit"]
    CI --> Build["Build five platform targets"]
    Build --> Validate["Validate packages and updater signatures"]
    Validate --> Tag["Tag the verified commit"]
    Tag --> Publish["Publish the GitHub release"]
```

---

## 5. Speed and diagnostics

A recurring source of confusion is that the app exposes several different "tokens per second" numbers. They are not interchangeable:

| Surface | What it computes | What it does **not** mean |
| --- | --- | --- |
| Usage → *Last 5 min output rate* | Output tokens in a rolling 5-minute window ÷ 300. | Not per-stream decode speed. One 60-second request emitting 2,000 tokens reads as 6.7 tok/s even if the live stream ran at ~33 tok/s. The working tree relabels it as wall-clock traffic. |
| Usage → request log/detail rate | `outputTokens` ÷ generation window (explicit duration, else `latency − firstTokenMs`). For Codex, `firstTokenMs` is the first content-bearing frame, which can be a reasoning delta. | Not visible-only decode speed; reasoning time and reasoning tokens are included. |
| Cockpit → *Observed output rate, P50* | Provider-reported total `output_tokens` × 1000 ÷ (`duration_ms − first_token_ms`), median per provider/model cohort. | Not visible-only speed, and it excludes rows flagged `usage_unavailable`. |
| Cockpit → *median visible tok/s* | `(visibleOutputTokens − 1) × 1000 ÷ visibleDurationMs`, from effort telemetry. | Only available when the provider reports visible/text tokens; requires ≥2 visible tokens and a positive visible window. |

A scoped direct probe on 2026-12-11 against the configured Sublyx `/v1/responses` endpoint illustrates why this matters: responses were HTTP 200 with **9–49 s before the first SSE event**, then streamed 56–61 output tokens in 0.6–2.6 s (~21–66 total tok/s during the stream). Full-request averages were therefore 1.2–5.4 tok/s. That is a startup/queueing delay, not slow decoding. Read **TTFT** and **decode rate** separately; Cockpit's `delayed_start` cause compares TTFT against its baseline rather than blaming the model.

For comparisons, use the offline benchmark workflow: keep provider, served model, protocol, service tier, and delegation fixed; record `latencyMs`, `firstVisibleTokenMs`, `lastVisibleTokenMs`, `visibleOutputTokens`, and `reasoningTokens`; then run `node scripts/compare-reasoning-efforts.mjs`. The script needs no provider connection and reports sample counts and percentiles so thin evidence is visible. ([guide](docs/guides/reasoning-effort-benchmark.md))

---

## 6. Screenshots

| Original CC Switch v4 Aggregation | CCSwitchMulti route rules |
| --- | --- |
| ![CC Switch v4 Aggregation view with a default provider and added providers][aggregation-screenshot] | ![CCSwitchMulti route rules for OpenAI, Qwen, and DeepSeek](assets/screenshots/ccswitchmulti/multirouter-routes.png) |

In the original Aggregation view you add providers and pick a default. In the MultiRouter workbench you inspect route rules for one Codex entry: matched model, target provider, and protocol. The screenshot below is shared with the direct upstream.

#### Provider list

![CCSwitchMulti Provider list](assets/screenshots/ccswitchmulti/provider-list.png)

`OpenAI Multi-Model Router` appears as a Codex Provider. It is a local routing entry: Codex talks only to CCSwitchMulti, which dispatches to OpenAI, Qwen, DeepSeek, or another upstream.

#### MultiRouter workbench

![Codex MultiRouter status page](assets/screenshots/ccswitchmulti/multirouter-status.png)

The workbench shows the listener, Codex takeover, active rules, and recent forwarding so you can tell whether requests actually enter MultiRouter.

#### Codex Desktop model picker

![Codex Desktop model picker](assets/screenshots/ccswitchmulti/codex-model-picker.png)

After takeover, the picker can show official GPT models alongside local and third-party candidates. The main agent can stay on an official model while child work moves to cheaper ones.

#### Usage statistics

![CCSwitchMulti usage statistics](assets/screenshots/ccswitchmulti/usage-statistics.png)

Statistics compare requests, tokens, and estimated cost per model so you can decide which tasks are worth migrating.

#### Sub-Agent workspace

![Earlier CCSwitchMulti Sub-Agent workspace showing V1 and V2 controls, role settings, and reasoning effort](artifacts/design-audit/subagent-theme-2026-08-11/05-light-after.jpg)

The earlier workspace shows shared V1/V2 controls, role settings, and a saved V2 reasoning setting.

---

## 7. Getting started

1. Download a release from [GitHub Releases](https://github.com/tngflx/ccswitchmultirouter/releases). Use this repository's build when you need the fork-specific features described here.
2. First-time Codex MultiRouter setup: follow the [Chinese step-by-step guide](docs/guides/codex-multirouter-guide-zh.md). It covers Codex Desktop login, CCSwitchMulti OAuth, adding DeepSeek/GLM/local model sources, enabling local route mapping, fetching models, configuring context windows, creating routes, setting the first five Sub-Agent candidates, starting routing, Debug checks, restarting Codex Desktop, and history repair.
3. Keep CCSwitchMulti running while Codex uses the MultiRouter entry: requests pass through the local takeover proxy.
4. After changing the router catalog, routes, or takeover state, fully quit and reopen Codex Desktop; the running app-server can retain an old model-manager cache.
5. Changing a target provider's endpoint, protocol, or model capabilities does **not** require recreating a route. Save the provider and check the next request's diagnostics or `codex-router.log`; the model menu may still need a Desktop restart.

Additional notes:

- Do not put router TOML, `model_catalog_json`, or `127.0.0.1:<port>` into shared Codex common config. These are takeover-private fields written by CCSwitchMulti.
- Do not route through Codex's built-in `openai` provider or `openai_base_url`; that can restore official WebSocket semantics and break fallback boundaries.
- A model appearing in the picker only proves catalog visibility, not that the upstream endpoint, key, or network will accept the request.
- Codex takeover and the external OpenAI-compatible sidecar are separate listeners.

### macOS unsigned build

The universal macOS package is unsigned and unnotarized. Download `CCSwitchMulti-v<version>-macOS.dmg` or `.zip`, move `CCSwitchMulti.app` into `/Applications`, and first try **System Settings → Privacy & Security → Open Anyway**. If that option is unavailable:

```bash
xattr -dr com.apple.quarantine /Applications/CCSwitchMulti.app
open /Applications/CCSwitchMulti.app
```

This removes the quarantine attribute from CCSwitchMulti only; it does not disable Gatekeeper globally. Only use installers from this repository's Releases page.

---

## 8. Development, verification, and guardrails

### Commands

Run these from the repository root. They are source checks and tests; they do not replace or relaunch a user-owned application artifact.

| Command | Purpose |
| --- | --- |
| `pnpm typecheck` | `tsc --noEmit`. |
| `pnpm catalog:verify` | Catalog reader guard plus the fixed catalog/picker/reconciliation Vitest set. |
| `pnpm catalog:check` / `catalog:test` | AST guard that catalog fields are read through the shared helper; tests for the guard. |
| `pnpm contract:check` / `contract:test` | Versioned OpenAI Responses snapshot drift check and its tests. `contract:drift` is live; `contract:refresh` requires reviewed acceptance. |
| `pnpm test:unit` | Fail-closed Vitest runner that validates completion counts and receipts. |
| `pnpm performance:verify` / `performance:test` | Frozen deterministic work-bound tests, and tests of the verifier itself. Fail-closed when an expected filter is missing or skipped. |
| `pnpm scripts:check` | Enforces the no-repository-PowerShell policy over tracked and untracked sources. |
| `pnpm git:remotes:check` / `git:remotes:install` | Checks or installs the fail-closed push-origin guard. |
| `pnpm upstream:check` | Read-only upstream inspection; ownership mismatches must fail, not be rewritten. |
| `pnpm format:check` / `git diff --check` | Formatting and whitespace checks. |
| `cargo test --manifest-path src-tauri/Cargo.toml --lib codex_multirouter::` | Focused Rust catalog/router tests. Broader proxy and watchdog scopes are run when those areas change. |
| `cargo fmt --check --manifest-path src-tauri/Cargo.toml` / `cargo clippy --manifest-path src-tauri/Cargo.toml -- -D warnings` | Rust formatting and lint gates when Rust files change. |
| `pnpm test:lifecycle` / `test:dev-recovery` / `test:runner` | Node lifecycle, development-recovery, and test-runner suites. |
| `pnpm canary:search` / `canary:replay` / `canary:test` | Hosted web-search canary and replay suite. |
| `pnpm verify:codex-continuation[::desktop]` | Installed Codex continuation verifiers using isolated configuration and a local fixture provider. |

### Repository guardrails

These are part of the fork's engineering contract:

- **Remote ownership.** This checkout belongs to `tngflx/ccswitchmultirouter`. `origin` is the only writable named remote; BigStrongSun and other upstream remotes are fetch-only. Before a push, run `pnpm git:remotes:check` and use an explicit `git push origin <branch>:<branch>`; never force-push or repoint `origin` to assimilate upstream work.
- **Source-first verification.** Agents do not compile, bundle, rebuild, or release a user-owned artifact without explicit approval in the current conversation. Tests, `cargo check`, Clippy, rustfmt, `tsc --noEmit`, and Vitest only build diagnostic artifacts and may run normally. A user-owned app rebuild is requested once a complete fix is ready for live verification.
- **Runtime ownership.** Rust owns the installed application's recovery lifecycle; Node owns development supervision and build/release tooling. Agents do not start or restart the running app, providers, deployments, or release builds on their own.
- **Resource regressions.** Changes to session collection, forwarding, or stream inspection must keep deterministic work-count tests: parsed/scanned bytes, serialization passes, digests, and retained records, with small and large inputs and repeated polls. `pnpm performance:verify` is the final source check; it is not a live CPU/memory audit.
- **Catalog authority.** Read catalogs through `readCodexCatalogSettings` (`src/lib/codexCatalogSchema.ts`) or `read_catalog`, `read_catalog_mut`, and `catalog_models` (`src-tauri/src/codex_multirouter/catalog.rs`). A valid canonical catalog is authoritative; schema-v2 routes derive models from their current target provider; disabled rows are never routable.
- **No second owner for approval.** The retired build-confirmation mechanism stays removed; do not reintroduce approval flags, modules, tests, or persisted approval markers.
- **Tooling language.** New repository tooling is Rust or JavaScript, not PowerShell script files.

---

## 9. Limitations and honest boundaries

- **Divergence, not superset.** At the status-snapshot refs this branch is 106 commits ahead and 65 commits behind `upstream/main`. Upstream-only work includes later release preparation, CI tuning, and proxy/OAuth/context fixes. This README does not claim those fixes are present here.
- **Source tests are not live acceptance.** The repository's own audits say it plainly: "Source fixes and tests are not live acceptance" (`docs/audits/2026-11-06-sublyx-html-model-sync.md`) and "Passing source tests and the renderer build do not imply that a desktop binary was rebuilt or installed" (`docs/audits/2026-11-13-reasoning-verification.md`). No app rebuild, install, or live provider verification was performed for this document.
- **Reasoning picker is not certified fixed.** `docs/audits/2026-11-17-reasoning-authority-reaudit.md` reports that reconciliation can refuse with `renderer_scope_snapshot_unverified` and that "the visible incident is **not certified fixed**." Declared catalog rows do not prove native renderer behavior.
- **Continuation has narrow evidence.** `docs/audits/2026-11-24-auto-resume-reaudit-final.json` records one literal `continue` through Desktop CDP with `exactlyOneContinuation: true`, but `automaticNativeSchedulingVerified: false`.
- **Owner Remote is local-only evidence.** Two real local HTTPS browser flows and a native Continue were verified; production and off-device deployment remain unverified. See the guide's status table.
- **Performance claims are bounded.** `docs/audits/2026-11-24-restart-42320-performance-reaudit-summary.json` states `configuredMonitorAvailable: false`, `allPerformanceIssuesEliminated: false`, and that short-window memory changes do not establish a leak or leak-free behavior. `pnpm performance:verify` is source regression coverage, not a live CPU/memory audit.
- **Benchmark data in the guide is synthetic.** `docs/guides/reasoning-effort-benchmark.md` provides a method and examples; it contains no measured Sublyx result. HTTP acceptance and effort echo do not prove a quality difference.
- **Changelog numbers are historical.** Entries such as the reimport speedup and corpus replay accuracy are release-time claims with their own evidence, not a live benchmark of this checkout.
- **Desktop integration limits.** CCSwitchMulti does not modify Codex Desktop's `app.asar`; model-menu unlocking is a session-scoped renderer injection. Compressed sessions are viewable but not exportable through Backup & Restore.
- **In-development features are not released.** The Cockpit dashboard and benchmark, agent activity/tripwire, sub-agent concurrency card, storage hygiene/compatibility cards, and dev-recovery tooling in this working tree are not part of `v3.20.4-18`.

---

## 10. 中文概览

### 这个项目是什么

CCSwitchMulti 是 Tauri 桌面工具，管理多种编程 Agent 的 Provider，并为 Codex 提供本地多模型路由。本项目是 `tngflx/ccswitchmultirouter` 分支，在 BigStrongSun 的 CCSwitchMulti 之上继续开发。

**状态（2026-12-12）**：已发布版本 `v3.20.4-18`；相对本地 `upstream/main`，本分支领先 106 个提交、落后 65 个提交， Merge base 为 2026-09-30。下表未标注“开发中”的功能均指已发布版本。标注“开发中”的功能只存在于当前工作区，尚未发布。

### 相对上游的主要改动

| 方向 | BigStrongSun CCSwitchMulti | 本分支 |
| --- | --- | --- |
| API Key 分组 | Route 选择 Provider，Key 由 Provider/策略决定 | 同一模型可在多个 Key 间轮询，或通过 `--ccg-<组名>` 别名固定使用某个分组 |
| 模型目录 | Provider 模型条目为事实源，投影到 Codex 菜单 | 规范 `modelCatalog` 唯一权威（空数组也有效），旧字段仅降级兜底；刷新失败保留上次可用目录；禁用模型可编辑但不可路由 |
| 推理强度 | 子 Agent 有角色设置 | 主 Agent 用 Max 时，子 Agent 可独立保持 High / Max / Profile settings；维持 Sublyx 的跨请求默认策略 |
| 编排 | 有子 Agent 角色，但没有受控编排方案 | 可选编排方案分别配置规划、执行、验证模型，并限制调用数、轮次、时长和输出 |
| 中断恢复 | 流式重连 | 额外支持对符合条件的 Codex 回合提交受控 `continue`，并区分重连预算与续跑预算 |
| 诊断 | MultiRouter 状态与用量 | Request Health、Stream Retry Activity；**开发中**：独立 Cockpit 面板、吞吐归因、推理强度评分试验 |
| 安全与发布 | 常规 CI 与发布流程 | `origin` 独占写入、上游只读、pre-push 守卫、禁用仓库 PowerShell 脚本、单一发布工作流 |
| 本地化 | 多语言 | en / zh / ja / zh-TW 四语言，英文优先，语言切换保留草稿 |

### 实际使用

- 官方 GPT 作为主 Agent 负责判断、拆解与审查；DeepSeek、Qwen、本地 vLLM 等负责批量执行。
- 同一个上游模型可以由多个 Key 共享轮询，也可以拆成多个别名隔离计费。
- 混合协议 Provider 可以按当前 endpoint 与模型声明 Responses / Chat 协议；刷新失败不会清空已有选择。
- 主 Agent 与子 Agent 的推理强度分开设置；旧配置中的低/超高/Ultra 值只读保留，不静默迁移。
- 详细中文步骤见 [Codex 多路由使用说明](docs/guides/codex-multirouter-guide-zh.md)，推理设置见 [子 Agent 推理强度说明](docs/guides/subagent-reasoning-effort.md)。

### 使用注意

- Codex 使用 `OpenAI Multi-Model Router` 时必须保持 CCSwitchMulti 运行。
- 修改路由、目录或接管状态后，需要完全退出并重新打开 Codex Desktop。
- 不要把 router TOML、`model_catalog_json` 或 `127.0.0.1:<port>` 写进共享的 Codex common config。
- 不要让 MultiRouter 使用内置 `openai` Provider 或 `openai_base_url`。
- 模型出现在菜单中不代表请求一定成功，仍取决于上游 endpoint、Key 和网络。
- 统计页的“最近 5 分钟输出速率”是墙钟流量均值，不是单流生成速度；判断生成速度请看 Cockpit 的 TTFT 与可见 token/s。

### 开发与验证

`pnpm typecheck`、`pnpm catalog:verify`、`pnpm contract:check`、`pnpm test:unit`、`pnpm performance:verify`、`pnpm scripts:check`、`pnpm git:remotes:check`、`pnpm upstream:check`、`pnpm format:check`、`git diff --check`，以及相应范围的 `cargo test` / `cargo fmt --check` / `cargo clippy`。完整约束见 [AGENTS.md](AGENTS.md)。

### 证据边界

源码测试不代表桌面程序已经重新构建、安装或完成真实验证；本 README 未执行构建、安装或上游请求验证。已知限制包括：推理强度 picker 尚未被认证为已修复；续跑只有窄范围 CDP 证据；Owner Remote 仅完成本地浏览器验证；性能审计明确写明 `configuredMonitorAvailable: false` 且 `allPerformanceIssuesEliminated: false`。详见 [§9](#9-limitations-and-honest-boundaries) 与 [docs/audits](docs/audits/)。

---

## 11. Reference index

- [Original CC Switch README][cc-switch] · [Aggregation manual][original-aggregation] · [Original release workflow][original-workflow]
- [BigStrongSun CCSwitchMulti README][upstream] · [Upstream release workflow][upstream-workflow]
- [This fork's release][fork-release] · [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [Repository guardrails](AGENTS.md)
- [Codex MultiRouter guide (zh)](docs/guides/codex-multirouter-guide-zh.md) · [Sub-Agent reasoning effort](docs/guides/subagent-reasoning-effort.md) · [Owner Remote access](docs/guides/codex-owner-remote-access.md) · [Orchestration profiles](docs/orchestration-routing-profiles.md) · [Reasoning effort benchmark](docs/guides/reasoning-effort-benchmark.md)
- [Audits index](docs/README.md) · [Decision/memory journal](docs/memory/journal.md) · [Responses contract](contracts/README.md)

[cc-switch]: https://github.com/farion1231/cc-switch/blob/519440492cfaafa1374a326f901f8f7887a191aa/README.md
[cc-switch-screenshots]: https://github.com/farion1231/cc-switch/blob/519440492cfaafa1374a326f901f8f7887a191aa/README.md#screenshots
[original-aggregation]: https://github.com/farion1231/cc-switch/blob/519440492cfaafa1374a326f901f8f7887a191aa/docs/user-manual/en/4-proxy/4.6-aggregation.md
[original-workflow]: https://github.com/farion1231/cc-switch/blob/519440492cfaafa1374a326f901f8f7887a191aa/.github/workflows/release.yml
[aggregation-screenshot]: https://raw.githubusercontent.com/farion1231/cc-switch/519440492cfaafa1374a326f901f8f7887a191aa/assets/release-notes/v4.0.0/agg-en.png
[upstream]: https://github.com/BigStrongSun/ccswitchmulti/blob/5e854046c31e06d9451267ca720c2603ab8cce6c/README.md
[upstream-workflow]: https://github.com/BigStrongSun/ccswitchmulti/blob/5e854046c31e06d9451267ca720c2603ab8cce6c/.github/workflows/release.yml
[fork-release]: https://github.com/tngflx/ccswitchmultirouter/releases/tag/v3.20.4-18
