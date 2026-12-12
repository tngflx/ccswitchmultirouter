<div align="center">

# CCSwitchMulti Router

### Provider management and Codex multi-model routing for eight coding agents

[![Version](https://img.shields.io/github/v/release/tngflx/ccswitchmultirouter?color=blue&label=version)](https://github.com/tngflx/ccswitchmultirouter/releases)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](https://github.com/tngflx/ccswitchmultirouter/releases)
[![Built with Tauri](https://img.shields.io/badge/built%20with-Tauri%202-orange.svg)](https://tauri.app/)

[Main differences](#2-the-main-difference-at-a-glance) · [Workflows](#4-workflows-in-practice) · [Speed](#5-reading-speed-numbers) · [Screenshots](#6-screenshots) · [Getting started](#7-getting-started) · [Development](#8-development-and-guardrails) · [Limits](#9-limitations) · [中文](#10-中文概览) · [Changelog](CHANGELOG.md) · [Issues](https://github.com/tngflx/ccswitchmultirouter/issues)

</div>

> **Status — 2026-12-12.** Released: `v3.20.4-18`. `main` is `aa90197b4`; `origin/main` matches. Against the local `upstream/main` ref, this fork is a **divergence** (about 106 commits ahead, 65 behind, merge base 2026-09-30), not a strict superset — upstream has work this branch has not merged. Features described here may be newer than the published release. Source checks are not app rebuild or live provider verification.

## 1. What this project is

```
CC Switch (farion1231)
  → BigStrongSun CCSwitchMulti   (Codex MultiRouter workbench, schema-v2 routes)
    → tngflx/ccswitchmultirouter (key groups, scoped reasoning, orchestration,
                                  guarded recovery, Cockpit diagnostics)
```

CCSwitchMulti is a Tauri desktop app that manages providers for coding agents. For Codex, it runs a local takeover proxy so one Codex provider can serve official, third-party, and local models. This fork keeps that architecture and changes **how credentials, model identity, reasoning effort, recovery, and diagnostics are handled**.

It is aimed at users who keep a strong main model for planning and review while routing bulk execution to cheaper APIs or local models. Cost savings depend on your task mix and upstream pricing; the statistics page lets you compare models by requests, tokens, and estimated cost.

## 2. The main difference at a glance

![Fork-specific Sub-Agent V1/V2 workspace with independent reasoning effort](artifacts/design-audit/subagent-theme-2026-08-11/05-light-after.jpg)

*The router workspace's Sub-Agent V1/V2 controls and independent reasoning-effort setting — one of the layers added on top of direct upstream.*

| Capability | BigStrongSun CCSwitchMulti | This fork |
| --- | --- | --- |
| **Credentials as a route dimension** | Routes select a provider; keys follow the provider/auth policy. | A model can round-robin across a key pool or use `--ccg-<group>` aliases that pin one credential group. |
| **Catalog authority** | Provider model entries feed the picker and Sub-Agent candidates. | One canonical reader: a valid `modelCatalog` wins even when empty; legacy fields are fallback-only; failed refresh keeps the last usable catalog; disabled rows stay editable but never routable. |
| **Reasoning effort** | Role-level settings exist. | Provider-scoped contracts; saved Sub-Agent effort stays independent of a parent using Max; High / native Max / **Profile settings**; maintained Sublyx defaults applied across paths. |
| **Orchestration** | Third-party Sub-Agent roles. | Opt-in profiles with orchestrator, worker, optional verifier, and bounded calls/rounds/runtime/output. |
| **Interrupted turns** | Proxy stream reconnect before substantive output. | Adds guarded turn-level `continue`, separate reconnect/continuation budgets, and settled replay evidence before spending retries. |
| **Diagnostics** | MultiRouter status, takeover state, recent forwarding, usage. | Dedicated Cockpit with throughput triage, TTFT, effort telemetry, scored trials, request outcomes, agent activity, and an opt-in instruction tripwire. |
| **Tooling ownership** | Standard CI/release setup. | `origin` is the only writable remote; upstream remotes are fetch-only; fail-closed pre-push guard; no repository PowerShell scripts; single release workflow. |
| **Measurement honesty** | Basic rate displays. | Separates wall-clock usage rate from per-stream decode speed; marks missing usage as **Usage unavailable** instead of zero. |

<details>
<summary><strong>Full change inventory</strong> — commit-level anchors for the ~106 fork commits</summary>

| Theme | Representative commits |
| --- | --- |
| Key groups / provider save | `fdbb7263a`, `a253fd795`, `264eb3a3f`, `2f135ba05`, `083cb8653` |
| Catalog authority / reconciliation | `c41b0fe17`, `6eca103ff`, `7e725813b`, `48c04fef3`, `eb1e51435` |
| Reasoning / Sub-Agents | `92a862509`, `c7cdce51c`, `c0747ff0b`, `4229e8e86`, `49127c262`, `382e19c41` |
| Orchestration | `c7184b8b8`, `53930dd13` |
| Retry / recovery / continuation | `ac4e83f19`, `c810d643a`, `0532ee16d`, `29d9ae805` |
| Request Health / contracts | `337efbb27`, `f2be3f20b`, `b10cfdc48` |
| Tooling / CI / remote ownership | `6fe4be40e`, `55fba0ff6`, `593d0ffc6`, `4cdccfeb6`, `56c02a15e` |
| Localization | `276b7c851`, `135c7d201`, `68fef3561` |

</details>

## 3. What upstream contributed

The direct upstream supplies the foundation this fork builds on: the Codex MultiRouter provider and workbench, schema-v2 routes with `all`/`include` model selection, native Responses / Chat Completions / Anthropic protocol handling, managed Codex OAuth, third-party Sub-Agent roles, stream retry, history repair, and an OpenAI-compatible sidecar. The original CC Switch adds provider management, local proxy, aggregation, MCP/skills, and sessions across eight tools. See [reference links](#11-reference-index).

## 4. Workflows in practice

Activate one local MultiRouter Provider and map model names to upstreams:

```mermaid
flowchart LR
    Picker["Codex model picker"] --> Router["Local MultiRouter Provider"]
    Router -->|Official GPT| OAuth["Codex OAuth"]
    Router -->|DeepSeek| Remote["DeepSeek API"]
    Router -->|Local Qwen| Local["vLLM"]
```

- **Key groups:** shared round robin uses the plain model; isolated aliases (`team-model--ccg-team-a`) send the original upstream model with a chosen group's key. Exact assignments beat prefixes; longest prefix wins.
- **Mixed protocols:** API-declared protocol data is tied to the current endpoint/model; failed refresh preserves the saved selection and keeps excluded rows editable.
- **Reasoning:** choose High, native Max, or Profile settings per router plan; unknown/unsupported efforts preserve the child's saved policy.
- **Recovery:** eligible streams reconnect; eligible interrupted desktop turns can receive one guarded `continue`; hard limits, auth/billing errors, and user cancellation stop recovery.
- **Other clients:** the OpenAI-compatible sidecar provides Cline and Kilo templates at `http://127.0.0.1:15722/v1`; it is separate from the Codex takeover port.

## 5. Reading speed numbers

| Surface | What it is |
| --- | --- |
| Usage → *Last 5 min output rate* | Output tokens in a rolling 5-minute window ÷ 300 — wall-clock traffic, **not** decode speed. |
| Request log/detail rate | `outputTokens` ÷ generation window; for Codex this can include reasoning time. |
| Cockpit → *Observed output rate* | Provider-reported total output tokens ÷ (`duration_ms − first_token_ms`), p50 per cohort; excludes `usage_unavailable` rows. |
| Cockpit → *median visible tok/s* | `(visibleOutputTokens − 1) × 1000 ÷ visibleDurationMs` from effort telemetry; the real visible decode rate when the provider reports visible tokens. |

A scoped direct probe on 2026-12-11 showed HTTP 200 with 9–49 s before the first SSE event, then 21–66 total tok/s during the stream. The "slow" number was startup/queueing delay, not decoding. Watch **TTFT** separately from generation rate. For comparisons, use `node scripts/compare-reasoning-efforts.mjs` with matched trials ([guide](docs/guides/reasoning-effort-benchmark.md)).

## 6. Screenshots

| MultiRouter route rules | Codex model picker |
| --- | --- |
| ![Route rules](assets/screenshots/ccswitchmulti/multirouter-routes.png) | ![Codex Desktop model picker](assets/screenshots/ccswitchmulti/codex-model-picker.png) |

| MultiRouter status | Usage statistics |
| --- | --- |
| ![Router status](assets/screenshots/ccswitchmulti/multirouter-status.png) | ![Usage statistics](assets/screenshots/ccswitchmulti/usage-statistics.png) |

## 7. Getting started

1. Download from [Releases](https://github.com/tngflx/ccswitchmultirouter/releases).
2. Follow the [Chinese MultiRouter setup guide](docs/guides/codex-multirouter-guide-zh.md) for Codex Desktop login, OAuth, model sources, routes, Sub-Agent candidates, Debug, and history repair.
3. Keep CCSwitchMulti running while Codex uses the local entry; restart Codex Desktop after catalog/route/takeover changes.
4. Do not put router TOML, `model_catalog_json`, or `127.0.0.1:<port>` into shared Codex common config, and do not route through Codex's built-in `openai` provider or `openai_base_url`.
5. Model-menu visibility does not prove upstream success; endpoint, key, and network still matter.

**macOS unsigned build:** move `CCSwitchMulti.app` to `/Applications`, try *System Settings → Privacy & Security → Open Anyway*, or run `xattr -dr com.apple.quarantine /Applications/CCSwitchMulti.app && open /Applications/CCSwitchMulti.app`. This affects only that app, not Gatekeeper globally.

## 8. Development and guardrails

| Command | Purpose |
| --- | --- |
| `pnpm typecheck` / `pnpm format:check` / `git diff --check` | TypeScript, formatting, whitespace. |
| `pnpm catalog:verify` / `pnpm contract:check` | Catalog reader guard and versioned Responses contract snapshot. |
| `pnpm test:unit` / `pnpm performance:verify` / `pnpm scripts:check` | Fail-closed unit runner, deterministic work-bound regressions, tooling policy. |
| `pnpm git:remotes:check` / `pnpm upstream:check` | Remote ownership and read-only upstream inspection. |
| `cargo test --manifest-path src-tauri/Cargo.toml --lib codex_multirouter::` | Focused Rust catalog/router tests; add Clippy/fmt when Rust changes. |

Repository rules: `origin` is the only writable remote (`tngflx/ccswitchmultirouter`); upstream remotes are fetch-only; pushes use explicit `git push origin <branch>:<branch>`. Agents do not rebuild, install, or relaunch the user's app without explicit approval; tests and no-emit checks run normally. Rust owns installed recovery, Node owns dev/release tooling, new repository tooling is JS/Rust rather than PowerShell, and catalog reads go through the shared helpers.

## 9. Limitations

- Divergence, not superset: ~65 upstream commits are not merged here.
- Source fixes and passing tests are not live acceptance; no app rebuild, install, or provider request was verified here. ([audit wording](docs/audits/2026-11-06-sublyx-html-model-sync.md))
- The reasoning picker is not certified fixed; reconciliation can refuse with `renderer_scope_snapshot_unverified`. ([audit](docs/audits/2026-11-17-reasoning-authority-reaudit.md))
- Continuation evidence is narrow: one literal `continue` via Desktop CDP, `automaticNativeSchedulingVerified: false`. ([audit](docs/audits/2026-11-24-auto-resume-reaudit-final.json))
- Owner Remote is verified only for local browser flows; off-device deployment is unverified. ([guide](docs/guides/codex-owner-remote-access.md))
- Performance audits report `configuredMonitorAvailable: false` and `allPerformanceIssuesEliminated: false`; `performance:verify` is source coverage, not a live CPU/memory audit.
- Desktop model-menu unlocking is session-scoped renderer injection, not an `app.asar` patch; compressed sessions are viewable but not exportable.

## 10. 中文概览

本项目是 `tngflx/ccswitchmultirouter` 分支，在 BigStrongSun 上游的 Codex MultiRouter 之上增加：

- **API Key 分组路由**：同一模型可多 Key 轮询，或用 `--ccg-<组名>` 别名固定分组。
- **目录权威**：合法 `modelCatalog`（含空数组）唯一权威，旧字段只兜底；刷新失败保留上次目录，禁用模型可编辑但不可路由。
- **推理强度独立**：子 Agent 的 High / 原生 Max / Profile settings 不随父级 Max 改变；Sublyx 默认跨请求生效。
- **编排与恢复**：可选编排方案分离规划、执行、验证；受控 `continue` 与重连预算分开。
- **诊断**：独立 Cockpit、吞吐归因、推理强度评分试验；区分墙钟流量速率与单流生成速度。
- **工程约束**：`origin` 独占写入、上游只读、JS/Rust 工具所有权、单一发布流程。

入门请先读 [Codex 多路由使用说明](docs/guides/codex-multirouter-guide-zh.md)。源码测试不代表桌面程序已重建、安装或完成真实验证；已知边界见 [§9](#9-limitations)。

## 11. Reference index

[Original CC Switch][cc-switch] · [Aggregation manual][original-aggregation] · [BigStrongSun upstream][upstream] · [This fork's releases][fork-release] · [Chinese guide](docs/guides/codex-multirouter-guide-zh.md) · [Sub-Agent reasoning](docs/guides/subagent-reasoning-effort.md) · [Orchestration](docs/orchestration-routing-profiles.md) · [Benchmark guide](docs/guides/reasoning-effort-benchmark.md) · [Audits](docs/README.md) · [Guardrails](AGENTS.md)

[cc-switch]: https://github.com/farion1231/cc-switch/blob/519440492cfaafa1374a326f901f8f7887a191aa/README.md
[original-aggregation]: https://github.com/farion1231/cc-switch/blob/519440492cfaafa1374a326f901f8f7887a191aa/docs/user-manual/en/4-proxy/4.6-aggregation.md
[upstream]: https://github.com/BigStrongSun/ccswitchmulti/blob/5e854046c31e06d9451267ca720c2603ab8cce6c/README.md
[fork-release]: https://github.com/tngflx/ccswitchmultirouter/releases/tag/v3.20.4-18
