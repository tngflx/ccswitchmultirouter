<div align="center">

# CCSwitchMulti Router

### Provider management, Codex multi-model routing, and Desktop session recovery

[![Version](https://img.shields.io/github/v/release/tngflx/ccswitchmultirouter?color=blue&label=version)](https://github.com/tngflx/ccswitchmultirouter/releases)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](https://github.com/tngflx/ccswitchmultirouter/releases)
[![Built with Tauri](https://img.shields.io/badge/built%20with-Tauri%202-orange.svg)](https://tauri.app/)

[Main differences](#2-the-main-difference-at-a-glance) · [Workflows](#4-workflows-in-practice) · [Speed](#5-reading-speed-numbers) · [Screenshots](#6-screenshots) · [Getting started](#7-getting-started) · [Development](#8-development-and-guardrails) · [Limits](#9-limitations) · [中文](#10-中文概览) · [Changelog](CHANGELOG.md) · [Issues](https://github.com/tngflx/ccswitchmultirouter/issues)

</div>

> **Source overview.** This README describes the current source, including changes that may postdate packaged releases. [Releases][fork-release]

## 1. What this project is

```
CC Switch (farion1231)
  → BigStrongSun CCSwitchMulti   (Codex MultiRouter workbench, schema-v2 routes)
    → tngflx/ccswitchmultirouter (key groups, scoped reasoning, orchestration,
                                  guarded recovery, Cockpit diagnostics)
```

CCSwitchMulti is a Tauri desktop app that manages providers for coding agents. Its local takeover proxy lets one Codex provider serve official, third-party, and local models. This fork adds credential-group routing, a canonical model catalog, independent Sub-Agent reasoning, guarded recovery, and Cockpit diagnostics.

Keep a strong main model for planning and review while routing bulk execution to cheaper APIs or local models. Usage statistics show requests, tokens, and estimated cost by model.

## 2. The main difference at a glance

![Fork-specific Sub-Agent V1/V2 workspace with independent reasoning effort](artifacts/design-audit/subagent-theme-2026-08-11/05-light-after.jpg)

_The router workspace’s Sub-Agent V1/V2 controls and independent reasoning-effort setting._

| Capability                           | BigStrongSun CCSwitchMulti                                        | This fork                                                                                                                                                                                                               |
| ------------------------------------ | ----------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Credentials as a route dimension** | Routes select a provider and use its authentication policy.       | Round-robin across a key pool or use `--ccg-<group>` aliases to pin one credential group.                                                                                                                               |
| **Catalog authority**                | Provider model entries feed the picker and Sub-Agent candidates.  | A valid `modelCatalog` is authoritative, including an empty list. Legacy fields are fallback data. Failed refreshes keep the last usable catalog. Disabled rows stay editable and are excluded from routes and pickers. |
| **Reasoning effort**                 | Role-level settings exist.                                        | Provider-scoped support for High, native Max, and **Profile settings**. Saved Sub-Agent effort stays independent of the parent. Sublyx defaults apply across request paths.                                             |
| **Orchestration**                    | Third-party Sub-Agent roles.                                      | Opt-in profiles assign planning, execution, and optional review to separate models within limits on calls, rounds, runtime, and output.                                                                                 |
| **Interrupted turns**                | Proxy stream reconnect before substantive output.                 | Separate reconnect and Desktop continuation budgets, with turn verification before sending `continue`. **Retry all eligible** can load eligible chats and explains skipped or deferred sends.                           |
| **Windows Desktop reattachment**     | Desktop integration uses a local debugging connection.            | The guardian verifies Codex’s loopback listeners, can find an existing port outside the default, and rescans when verified renderer coverage returns.                                                                   |
| **Diagnostics**                      | MultiRouter status, takeover state, recent forwarding, and usage. | Cockpit brings together TTFT, throughput, reasoning telemetry, request outcomes, agent activity, and the opt-in instruction tripwire. Recent failures distinguish HTTP responses from in-stream errors.                 |
| **Tooling ownership**                | Standard CI and release setup.                                    | Writable `origin`, fetch-only upstream remotes, a fail-closed pre-push guard, Rust and JavaScript tooling, and one release workflow.                                                                                    |
| **Rate measurement**                 | Basic rate displays.                                              | Separate measures for wall-clock traffic, per-stream output rate, and visible decode speed. Missing provider usage appears as **Usage unavailable**.                                                                    |

<details>
<summary><strong>Detailed three-way comparison with the original CC Switch</strong></summary>

### Providers, catalogs, and routing

| Capability         | Original CC Switch                                                       | BigStrongSun CCSwitchMulti                                                            | This fork                                                                                                                                                                               |
| ------------------ | ------------------------------------------------------------------------ | ------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Local routing      | Direct provider settings, local proxy routing, and provider aggregation. | Adds a Codex MultiRouter provider with selectable model sources and route rules.      | Model aliases can also select a credential group.                                                                                                                                       |
| API keys and OAuth | Credentials are configured on the provider.                              | Routes use provider auth policies, including managed Codex OAuth.                     | Third-party keys can be pooled or isolated behind group aliases.                                                                                                                        |
| Model selection    | Aggregation combines configured provider model lists.                    | Schema-v2 routes follow all included models (`all`) or a fixed selection (`include`). | Routes use the current enabled catalog. A fixed selection stays fixed when its models are removed.                                                                                      |
| Catalog refresh    | Provider model lists feed aggregation.                                   | Refresh updates provider model entries.                                               | A failed refresh keeps the last usable catalog. A complete refresh can disable missing models. Aliases, protocol overrides, and Sub-Agent candidates are reconciled when models change. |
| Mixed protocols    | Local routing adapts supported formats.                                  | Codex models can use Responses, Chat Completions, or Anthropic Messages.              | API-declared protocol evidence follows the endpoint and model. Native Responses requests to `api.deepseek.com` preserve the reasoning history required by that endpoint.                |
| Model identity     | Aliases and model IDs are provider-local.                                | A route can expose an alias for a different upstream model ID.                        | Credential and protocol selection use the resolved model identity.                                                                                                                      |

### Reasoning, Sub-Agents, and orchestration

| Capability                | Original CC Switch                          | BigStrongSun CCSwitchMulti                                          | This fork                                                                                                           |
| ------------------------- | ------------------------------------------- | ------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------- |
| Sub-Agent candidates      | Aggregation supplies a combined model list. | Third-party candidates and roles are configured in the router plan. | V2 candidates follow the provider catalog and respect model exclusions.                                             |
| Parent and child effort   | Provider and model controls.                | Role-level reasoning settings.                                      | High, native Max, and **Profile settings** preserve independent child effort.                                       |
| Provider capabilities     | Models are configured per provider.         | Reasoning capability data is available to the router.               | Reasoning contracts are scoped to each provider, with maintained Sublyx defaults applied across request paths.      |
| Multi-model orchestration | Client-managed execution.                   | Third-party Sub-Agent roles.                                        | Opt-in profiles assign planning, execution, and optional verification to different models with explicit run limits. |

### Recovery and reliability

| Capability        | Original CC Switch                   | BigStrongSun CCSwitchMulti                             | This fork                                                                                                                                                         |
| ----------------- | ------------------------------------ | ------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Stream retry      | Provider failover.                   | Reconnects eligible streams before substantive output. | Adds optional unlimited pre-output reconnects and keeps a separate budget for Desktop continuation.                                                               |
| Interrupted turns | Session history and reopen controls. | Stream reconnect and history repair.                   | Aggressive mode can continue an eligible turn after partial output. Bulk retry verifies each chat and reports skips, deferrals, and unconfirmed sends.            |
| Session history   | Browse, search, and reopen sessions. | Codex history repair for provider/index changes.       | Adds a session handover path. Compressed sessions can be viewed. Backup & Restore exports uncompressed sessions.                                                  |
| Owner Remote      | Session management in the app.       | Session management in the app.                         | Optional passkey-protected browser view for a selected conversation and a guarded Continue action. [Owner Remote guide](docs/guides/codex-owner-remote-access.md) |

### Cockpit and measurement

| Capability                 | Earlier CCSwitchMulti surfaces       | This fork                                                                                                                                                                                                                  |
| -------------------------- | ------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Request failures           | Router status and recent forwarding. | Cockpit shows the provider and model and distinguishes an HTTP rejection from an error inside a successful HTTP stream.                                                                                                    |
| Throughput                 | Basic rate displays.                 | Cohorts report startup delay and observed output rates with the median and peak. Missing provider usage is shown as **Usage unavailable**.                                                                                 |
| Reasoning comparisons      | Effort configuration.                | Cockpit groups requested and forwarded effort with token and timing data. Offline matched trials can include quality scores, costs, retries, and child calls. [Benchmark guide](docs/guides/reasoning-effort-benchmark.md) |
| Agent activity and storage | Session tools and settings.          | Cockpit includes opt-in Codex activity hooks, an opt-in instruction tripwire, and storage footprint and cleanup receipts.                                                                                                  |

### Tooling and releases

| Capability         | Original CC Switch                   | BigStrongSun CCSwitchMulti            | This fork                                                                                                           |
| ------------------ | ------------------------------------ | ------------------------------------- | ------------------------------------------------------------------------------------------------------------------- |
| Runtime ownership  | Proxy-side failover.                 | Proxy and desktop lifecycle handlers. | Installed recovery is Rust-owned. Node owns development supervision and release tooling.                            |
| Remotes and checks | Upstream-managed remotes and checks. | Upstream-managed remotes and checks.  | Only `origin` accepts pushes. Catalog, Responses contract, work-count, and tooling checks guard source changes.     |
| Release flow       | Upstream release pipeline.           | BigStrongSun’s release pipeline.      | A manual release from the selected commit on `main` checks CI, packages, and updater signatures before publication. |
| Localization       | Localized UI.                        | Localized upstream UI.                | English, Simplified Chinese, Traditional Chinese, and Japanese, with the selected language persisted.               |

</details>

<details>
<summary><strong>Change inventory and representative commits</strong></summary>

At the comparison point, this fork (`74f0d3968`) had 108 unique commits and the local upstream ref (`8c2fff8ce`) had 65. Their merge base is `b4741adea` from September 30, 2026.

| Theme                              | Representative commits                                                       |
| ---------------------------------- | ---------------------------------------------------------------------------- |
| Key groups / provider save         | `fdbb7263a`, `a253fd795`, `264eb3a3f`, `2f135ba05`, `083cb8653`              |
| Catalog authority / reconciliation | `c41b0fe17`, `6eca103ff`, `7e725813b`, `48c04fef3`, `eb1e51435`              |
| Reasoning / Sub-Agents             | `92a862509`, `c7cdce51c`, `c0747ff0b`, `4229e8e86`, `49127c262`, `382e19c41` |
| Orchestration                      | `c7184b8b8`, `53930dd13`                                                     |
| Retry / recovery / continuation    | `ac4e83f19`, `c810d643a`, `0532ee16d`, `29d9ae805`                           |
| Request Health / contracts         | `337efbb27`, `f2be3f20b`, `b10cfdc48`                                        |
| Tooling / CI / remote ownership    | `6fe4be40e`, `55fba0ff6`, `593d0ffc6`, `4cdccfeb6`, `56c02a15e`              |
| Localization                       | `276b7c851`, `135c7d201`, `68fef3561`                                        |

</details>

## 3. What upstream contributed

BigStrongSun’s CCSwitchMulti supplies the MultiRouter workbench, schema-v2 `all` and `include` routes, native Responses, Chat Completions and Anthropic protocol handling, managed Codex OAuth, third-party Sub-Agent roles, stream retry, history repair, and the OpenAI-compatible sidecar. The original CC Switch supplies provider management, the local proxy, aggregation, MCP and skills, and session management. [Upstream references](#11-reference-index)

## 4. Workflows in practice

Activate one local MultiRouter Provider and map model names to upstreams.

```mermaid
flowchart LR
    Picker["Codex model picker"] --> Router["Local MultiRouter Provider"]
    Router -->|Official GPT| OAuth["Codex OAuth"]
    Router -->|DeepSeek| Remote["DeepSeek API"]
    Router -->|Local Qwen| Local["vLLM"]
```

### Choose pooled or isolated credentials

| Mode                   | What you select in Codex | What the proxy does                                                    |
| ---------------------- | ------------------------ | ---------------------------------------------------------------------- |
| **Shared round robin** | `team-model`             | Rotates through eligible keys for that model.                          |
| **Isolated aliases**   | `team-model--ccg-team-a` | Sends the original upstream model ID with a key from the chosen group. |

Exact assignments take precedence over prefixes. Among overlapping prefixes, the longest match wins.

### Plan, execute, and review with different models

A profile can use one model for planning, another for execution, and an optional verifier. In the Sub-Agent workspace, **Profile settings** uses each role’s saved effort policy. Fixed High and Max choices depend on support from the selected model. [Sub-Agent reasoning](docs/guides/subagent-reasoning-effort.md) · [Orchestration profiles](docs/orchestration-routing-profiles.md)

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

### Recover an interrupted session

| Scenario                                                                   | What CCSwitchMulti does                                                                                                                                              |
| -------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Eligible stream disconnects before text, reasoning, or tool calls arrive   | **Safe** and **Aggressive** can reconnect within the configured retry rules.                                                                                         |
| An eligible Codex Desktop turn fails after partial output                  | **Aggressive** rechecks the exact turn and can send `continue` within the configured per-turn budget.                                                                |
| You select **Retry all eligible**                                          | Verifies the latest turn in each eligible main chat, loads chats in the background when needed, and reports reasons such as an earlier submission or a changed turn. |
| Codex is already listening, or its renderer returns                        | On Windows, the guardian can rediscover a local debugging port owned by Codex and refresh the session scan while Codex stays open.                                   |
| A hard quota, billing or authentication error, or user cancellation occurs | Automatic recovery stops for that request.                                                                                                                           |

On Windows, the optional **Codex Shutdown** page offers a dry run and a cancellable countdown. It requires exhausted recovery attempts and fresh evidence that the monitored sessions and proxy are idle.

**Already handled by an earlier recovery attempt** means recovery already submitted a send or settled the turn. **Turn or chat settings changed** means the retry candidate is stale. **Couldn’t verify Codex Desktop status** points to a Desktop verification problem. If the toolbar shows **Session observer reconnecting**, keep Codex open while CCSwitchMulti checks the bridge and refreshes the scan.

The OpenAI-compatible sidecar provides Cline and Kilo templates and defaults to `http://127.0.0.1:15722/v1`. Codex takeover uses its own local entry point. [Client templates](src/lib/openai/externalProfile.ts)

## 5. Reading speed numbers

| Surface                                  | What it is                                                                                                                                                                                                                        |
| ---------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Usage → _Last 5 min output traffic rate_ | Output tokens in the rolling five-minute window ÷ 300 seconds. This is wall-clock traffic across requests.                                                                                                                        |
| Cockpit → _Observed output rate_         | Reported output tokens ÷ time from the first recorded output event to stream end. Uses the stored stream duration when event timing is unavailable. Shows the median and peak from qualifying successful streams with usage data. |
| Cockpit → _Median visible tok/s_         | An estimate from effort telemetry. It divides visible output tokens after the first by the visible output duration.                                                                                                               |

Use **time to first token (TTFT)** to check startup latency and the per-stream rate to check generation. For matched reasoning trials, use `node scripts/compare-reasoning-efforts.mjs`. [Benchmark guide](docs/guides/reasoning-effort-benchmark.md)

## 6. Screenshots

| MultiRouter route rules                                                 | Codex model picker                                                                     |
| ----------------------------------------------------------------------- | -------------------------------------------------------------------------------------- |
| ![Route rules](assets/screenshots/ccswitchmulti/multirouter-routes.png) | ![Codex Desktop model picker](assets/screenshots/ccswitchmulti/codex-model-picker.png) |

| MultiRouter status                                                        | Usage statistics                                                           |
| ------------------------------------------------------------------------- | -------------------------------------------------------------------------- |
| ![Router status](assets/screenshots/ccswitchmulti/multirouter-status.png) | ![Usage statistics](assets/screenshots/ccswitchmulti/usage-statistics.png) |

<details>
<summary><strong>Provider list</strong></summary>

![CCSwitchMulti provider list](assets/screenshots/ccswitchmulti/provider-list.png)

</details>

### Cockpit and recovery

These three screenshots use the current UI components with sample data.

![Cockpit showing observed output rates, first-token latency, and HTTP and stream failures](assets/screenshots/ccswitchmulti/cockpit-request-health.png)

| Turn recovery                                                                                                                                                                  | Windows shutdown dry run                                                                                                                                      |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [![Retry activity and reasons from a bulk recovery](assets/screenshots/ccswitchmulti/codex-session-recovery.png)](assets/screenshots/ccswitchmulti/codex-session-recovery.png) | [![Cancellable shutdown countdown in dry-run mode](assets/screenshots/ccswitchmulti/codex-shutdown.png)](assets/screenshots/ccswitchmulti/codex-shutdown.png) |

## 7. Getting started

1. Download from [Releases](https://github.com/tngflx/ccswitchmultirouter/releases).
2. Follow the [Chinese MultiRouter setup guide](docs/guides/codex-multirouter-guide-zh.md) for Codex Desktop login, OAuth, model sources, routes, Sub-Agent candidates, Debug, and history repair.
3. Keep CCSwitchMulti running while Codex uses the local entry. Configure the local endpoint and catalog through the MultiRouter provider. Codex loads settings such as managed roles at startup. Route protocol changes apply on the next request, and a stale model menu may still require a restart.
4. For Desktop recovery, use **Codex multi-model routing → Status → Link → Unlock model picker**. With a local debugging listener already present, the action can repair the running renderer. If Codex opened without a listener, save your work and fully quit Codex before using the action to launch it with debugging enabled. [Desktop setup](docs/guides/codex-multirouter-desktop-model-picker-fix-20260614.md)
5. After configuring a route, verify an actual request through the intended endpoint and credential.

**Unsigned macOS build.** Move `CCSwitchMulti.app` to `/Applications` and use **System Settings → Privacy & Security → Open Anyway** for the downloaded app.

## 8. Development and guardrails

| Command                                                                     | Purpose                                                                                |
| --------------------------------------------------------------------------- | -------------------------------------------------------------------------------------- |
| `pnpm typecheck` / `pnpm format:check` / `git diff --check`                 | TypeScript, formatting, whitespace.                                                    |
| `pnpm catalog:verify` / `pnpm contract:check`                               | Catalog reader guard and versioned Responses contract snapshot.                        |
| `pnpm test:unit` / `pnpm performance:verify` / `pnpm scripts:check`         | Fail-closed unit runner, deterministic work-bound regressions, tooling policy.         |
| `pnpm git:remotes:check` / `pnpm upstream:check`                            | Remote ownership and read-only upstream inspection.                                    |
| `cargo test --manifest-path src-tauri/Cargo.toml --lib codex_multirouter::` | Focused Rust catalog and router tests. Run Clippy and rustfmt checks for Rust changes. |

Repository rules reserve writes for `origin` (`tngflx/ccswitchmultirouter`) and use explicit `git push origin <branch>:<branch>`. Upstream remotes are fetch-only. The user owns app rebuilds and relaunches. Rust owns installed recovery, Node owns development and release tooling, and catalog reads use the shared helpers. [Contributing](CONTRIBUTING.md) · [Guardrails](AGENTS.md)

<details>
<summary><strong>Release workflow</strong></summary>

```mermaid
flowchart LR
    Main["Run Release on main"] --> CI["Check CI for the selected commit"]
    CI --> Build["Build platform packages"]
    Build --> Validate["Validate packages and updater signatures"]
    Validate --> Publish["Tag and publish the GitHub release"]
```

[Release instructions](CONTRIBUTING.md#batch-github-releases)

</details>

## 9. Limitations

- Windows reattachment needs a verified local CDP listener owned by Codex Desktop. Picker changes also depend on a verified renderer session. [Desktop setup](docs/guides/codex-multirouter-desktop-model-picker-fix-20260614.md) · [Picker audit](docs/audits/2026-11-17-reasoning-authority-reaudit.md)
- The read-only continuation monitor checks the Desktop bridge. The November 24 audit verified one disposable continuation on the running binary and renderer observed that day. [Continuation monitor](scripts/verify-codex-desktop-continuation.mjs) · [November 24 audit](docs/audits/2026-11-24-auto-resume-reaudit-final.json)
- The Owner Remote guide records local browser verification and its deployment boundaries. [Owner Remote guide](docs/guides/codex-owner-remote-access.md)
- `pnpm performance:verify` checks deterministic work counts in tests. Live throughput and resource measurements depend on the installed build, provider, and workload. [Audit index](docs/README.md)

## 10. 中文概览

本项目是 `tngflx/ccswitchmultirouter` 分支，在 BigStrongSun 上游的 Codex MultiRouter 之上增加：

- **API Key 分组路由**：同一模型可多 Key 轮询，或用 `--ccg-<组名>` 别名固定分组。
- **目录权威**：合法 `modelCatalog`（含空数组）唯一权威，旧字段只兜底；刷新失败保留上次目录，禁用模型可编辑但不可路由。
- **推理强度独立**：子 Agent 的 High / 原生 Max / Profile settings 不随父级 Max 改变；Sublyx 默认跨请求生效。
- **编排与恢复**：可选编排方案分离规划、执行和验证。流式重连与 `continue` 使用独立预算。Windows 可重新连接已经开启本地调试端口的 Codex Desktop，批量重试时会显示跳过或暂缓的原因。
- **诊断与关机**：Cockpit 显示首 token 延迟、单流速率、请求失败和重试活动。Windows 支持在恢复次数耗尽且会话与代理空闲后进行关机预演或可取消的倒计时。
- **工程约束**：`origin` 独占写入、上游只读、JS/Rust 工具所有权、单一发布流程。

桌面调试连接与验证范围见 [使用限制](#9-limitations)。 [Codex 多路由使用说明](docs/guides/codex-multirouter-guide-zh.md)

## 11. Reference index

[Original CC Switch][cc-switch] · [Aggregation manual][original-aggregation] · [BigStrongSun upstream][upstream] · [This fork's releases][fork-release] · [Chinese guide](docs/guides/codex-multirouter-guide-zh.md) · [Sub-Agent reasoning](docs/guides/subagent-reasoning-effort.md) · [Orchestration](docs/orchestration-routing-profiles.md) · [Benchmark guide](docs/guides/reasoning-effort-benchmark.md) · [Audits](docs/README.md) · [Guardrails](AGENTS.md)

[cc-switch]: https://github.com/farion1231/cc-switch/blob/519440492cfaafa1374a326f901f8f7887a191aa/README.md
[original-aggregation]: https://github.com/farion1231/cc-switch/blob/519440492cfaafa1374a326f901f8f7887a191aa/docs/user-manual/en/4-proxy/4.6-aggregation.md
[upstream]: https://github.com/BigStrongSun/ccswitchmulti/blob/5e854046c31e06d9451267ca720c2603ab8cce6c/README.md
[fork-release]: https://github.com/tngflx/ccswitchmultirouter/releases
