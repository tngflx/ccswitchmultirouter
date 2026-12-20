# Contributing to CC Switch

> [中文版本](#贡献指南)

Thank you for your interest in contributing to CC Switch! Please read our [Code of Conduct](./CODE_OF_CONDUCT.md) before participating.

## How to Contribute

There are many ways to contribute:

- **Report bugs** — Found something broken? [Open a bug report](https://github.com/farion1231/cc-switch/issues/new?template=bug_report.yml).
- **Suggest features** — Have an idea? [Submit a feature request](https://github.com/farion1231/cc-switch/issues/new?template=feature_request.yml).
- **Improve docs** — Spot a typo or missing info? [Report a doc issue](https://github.com/farion1231/cc-switch/issues/new?template=doc_issue.yml).
- **Contribute code** — Fix bugs or implement features via pull requests.
- **Translate** — Help us improve translations for English, Chinese, and Japanese.

> **Security vulnerabilities**: Please do NOT use public issues. See our [Security Policy](./SECURITY.md) instead.

## Development Setup

### Prerequisites

- Node.js from `.node-version` and pnpm from `package.json`'s
  `packageManager` field
- Rust and Cargo from `rust-toolchain.toml`
- Current PowerShell 7 on Windows (7.5 or newer) for process identity and Task
  Scheduler probes; planned development handoffs preserve JSON timestamp strings
  with `ConvertFrom-Json -DateKind String`
- [Tauri 2.0 prerequisites](https://v2.tauri.app/start/prerequisites/)

> CI and release workflows install the pnpm version declared in `packageManager`
> through `pnpm/action-setup`. Install that version locally or use a Corepack
> installation that supports it. To upgrade pnpm, edit `packageManager` in
> `package.json`.

### Quick Start

```bash
# Install dependencies
pnpm install

# Start development server with hot reload
pnpm dev
```

`pnpm dev` starts Vite with immediate frontend HMR and always runs the Tauri
backend build on startup. Backend edits rebuild after a four-hour quiet period;
use `pnpm dev:immediate` for immediate backend rebuilds. `--no-rebuild` is an
explicit opt-in for sessions that intentionally suppress rebuilds after edits;
it is not used by the default entrypoint.

On Windows, running `pnpm dev` again replaces the previous development session
for this repository/configuration. It stops the verified old watcher and
supervisor, releases their worker processes and listeners, then starts with the
new command's arguments and a fresh crash-restart budget. Concurrent manual
launches are serialized. Automatic crash recovery preserves its existing budget
and cannot replace a healthy newer session.

When the watchdog setting is enabled, an unexpected app, worker, or launcher
exit restarts the full dev session and runs Cargo/Tauri again. Recovery cleans
the previous session's processes and listeners first, preserves dev arguments
and supported environment overrides, and is limited to five restarts per
30 minutes. A normal app quit or Ctrl+C stops recovery. `--no-rebuild` suppresses
rebuilds from later edits only; startup still runs the backend build. Crash
recovery remains enabled. Launcher recovery events
are recorded in `<config-dir>/logs/dev-watchdog.jsonl`.

Find the existing watchdog switch in **Settings → Connections & recovery →
Crash recovery** (also linked at the top of General). It still writes the same
device-local `watchdogEnabled` setting; it is independent of remote access. Worker
restarts reuse the inherited terminal streams. If the launcher itself exits,
whole-session recovery runs detached and appends output to `dev-recovery.log`
rather than reopening the original terminal. An explicit
`CC_SWITCH_DEV_WATCHDOG_ENABLED` environment override still takes precedence;
unset it to let the UI switch control development recovery.

The Node restart/rebuild supervisor runs only through the development commands.
Release builds ignore `CC_SWITCH_DEV_SUPERVISOR` and use the app's Rust watchdog
to relaunch the installed executable after a crash. Rust is the sole supported production
recovery owner. The JavaScript compatibility guardian refuses production
restart operation; `--no-restart` permits non-restarting monitoring (it still
writes its own lock/log), and development recovery requires its explicit
`--development-mode` flag. Windows identity
probes and legacy task inspection use inline PowerShell 7 commands; the repository does not ship PowerShell script files.

The obsolete `watchdog:run` and `watchdog:install` package commands are removed.
Use `node scripts/watch-ccswitchmulti.mjs --plan-only` for a side-effect-free
compatibility-option preview. Enable production crash recovery in Settings.
`pnpm watchdog:legacy:inspect` previews the exact owned legacy task/process
removal without changing it; `pnpm watchdog:uninstall` performs that explicit
removal. Both require Node 22.12 or newer and retain identity/ownership checks.

An old scheduled task may still invoke a copy staged outside this repository.
Updating source does not retire that copy, and a healthy Rust status does not
prove it is absent. Inspect/remove the owned legacy task explicitly before
claiming that a previously installed environment has no competing recovery owner.
No automatic task deletion or installed-app mutation is part of a source audit.
There are no repository PowerShell script entry points.

The recovery status panel reports the effective policy and the active owner's
restart ledger. In a development session with an explicit
`CC_SWITCH_DEV_WATCHDOG_ENABLED` override, it shows both the effective policy
and saved switch value. Changing the saved switch does not replace an explicit
environment override; unset it and relaunch `pnpm dev` to use the switch.

Stream retry is available in both development and production. Safe mode
reconnects before output is delivered. Aggressive mode also resumes a failed
Codex Desktop turn by submitting `continue` to that exact chat, within the
configured attempt limit. Known active turns are saved for recovery after an
app crash, and resumed after the proxy is restored. Normal completion, user
cancellation, and a clean app quit clear that recovery state.

### This fork's Git remotes

This checkout pushes to `tngflx/ccswitchmultirouter`, not the upstream projects.
After cloning, install the repository-local safeguards once:

```bash
pnpm git:remotes:install
pnpm git:remotes:check
```

The installer keeps the current branch checked out, binds existing branches to
same-name `origin` branches, and sets `origin` as the default push remote.
Other remotes keep their fetch URLs but receive disabled push URLs. New local
branches inherit the safe defaults and same-name tracking on first push.
No fetch, branch creation, push, build, or global Git configuration change is
performed by installation.

The local pre-push hook checks the actual destination, all effective `origin`
push URLs (including Git URL rewrites), and branch overrides. HTTPS and standard
GitHub SSH forms of this repository are accepted; credentials embedded in URLs,
other repositories, mirror mode, and custom default push refspecs are rejected.
Ref updates must publish a same-name `refs/heads/*` branch (or `HEAD` resolving to
the current branch); tags, deletions, cross-branch refspecs, detached `HEAD`, and
non-fast-forward updates are rejected. The guard cannot tell whether a
fast-forward update was requested with `--force`, so do not force-push.
It uses the installed Node executable directly, so VSCode does not need `node`
on its Git process's PATH. Existing hooks or a configured `core.hooksPath` are
preserved; the installer refuses to overwrite them. Compose this guard with
that setup explicitly rather than disabling existing hooks.

Run `pnpm test:git-remotes` for isolated Git regressions (no GitHub requests).
`pnpm upstream:check` rejects the protected name `origin` and refuses to rewrite
existing remote URLs. New upstream-analysis remotes are fetch-only.

Hooks are local and are **not transferred by cloning**; repeat installation in
new checkouts. This is accidental-push protection, not a server-side security
boundary: changing/removing hooks or using `--no-verify` can bypass local hooks.
Git may connect to a destination before the pre-push hook rejects it, but the
hook rejects the update before any refs are sent. Never bypass the guard just
to make a push succeed.

### Local Production Build (Windows)

```powershell
pnpm install --frozen-lockfile
pnpm build
```

The JavaScript pipeline builds the frontend, compiles the Rust app in release mode, and creates an
NSIS installer locally. No CI is needed. The executable is exported to
`output/production/cc-switch.exe`, with resources alongside it and installers
under `output/production/bundle/nsis/`, before the temporary Cargo target is
cleaned up. To choose another directory, use `pnpm build -OutputDir D:\builds\ccswitch`.
The JavaScript spelling `pnpm build --output-dir D:\builds\ccswitch` also works.
`pnpm test:lifecycle` verifies the guardian, installer, build transaction, and
legacy argument forwarding without building or installing the application.
Local builds do not require an updater signing key or install or publish the artifacts.

For a complete release export with frozen dependencies, type checking, build
validation, metadata, and checksums, use `pnpm release:local` from a clean tracked
worktree. `pnpm release:local:skip-build` re-exports compiled release artifacts
from `CARGO_TARGET_DIR/release` or `src-tauri/target/release`; it does not consume
the `pnpm build` export directory.
The release pipeline writes to the configured release root and reports its path.
All repository build/release/cache/diagnostic entry points are JavaScript; run
`pnpm scripts:check` to enforce the no-PowerShell-script policy (also enforced in
CI and the renderer build). Dependency-generated launch shims are not source.

Release output must be a safe external directory or a strict child of
`output/`. Nonempty output is replaced only when its complete canonical ownership
inventory validates, or when an old complete release's checksums and artifact
identity validate for migration. A legacy `LOCAL-BUILD.json` name alone does not
authorize replacement: keep that directory and choose a new empty output path.
Release-hook installation never overwrites another hook or a configured
`core.hooksPath`; integrate the command manually when an existing hook is present.

The unused historical scripted reinstall/rollback command and obsolete one-off
Windows helpers were retired, not replaced by an incomplete executable adapter.
Ordinary development, packaging, and NSIS installation do not call them.
See `docs/audits/2026-11-17-no-powershell-script-migration.md` for exact boundaries.

### Local preflight and manual GitHub CI

Run the affected checks locally for ordinary commits and pull requests. GitHub
CI runs only when the repository owner dispatches it. Review the batch at about
ten commits since the last full CI pass. The owner can dispatch sooner for a
release candidate or a change that needs cross-platform validation.

Commit the candidate and confirm `git status --short` is empty so the local
checks cover the committed files. Run the preflight from the repository root
using the installed development dependencies. Replace `BASE_SHA` with the
commit immediately before this batch.

```sh
git diff --check BASE_SHA HEAD
pnpm scripts:check
python -B -m unittest discover -s scripts/ci -p 'test_*.py'
pnpm typecheck
pnpm format:check
pnpm catalog:verify --with-unit-suite
pnpm contract:check
pnpm contract:test
cargo fmt --check --manifest-path src-tauri/Cargo.toml
cargo clippy --locked --manifest-path src-tauri/Cargo.toml -- -D warnings
cargo test --locked --manifest-path src-tauri/Cargo.toml
```

Include focused regressions for the parts of the batch that changed. After the
checks pass, record the full SHA from `git rev-parse HEAD`. Once remote `main`
points to that SHA, the owner can select `main` in the Actions `CI` workflow and
enter the tested SHA, or run this command with `FULL_SHA` replaced by that value.

```sh
gh workflow run ci.yml --repo tngflx/ccswitchmultirouter --ref main -f commit=FULL_SHA
```

If `main` advances before dispatch, test the new candidate locally before
starting another full CI run.

### Batch GitHub Releases

1. Group several commits into a release batch. Set one unused version in
   `package.json`, `src-tauri/tauri.conf.json`, `src-tauri/Cargo.toml`, and the
   `cc-switch` package entry in `src-tauri/Cargo.lock`. Run the local preflight,
   then push the tested batch to `main`.
2. Dispatch CI with the tested SHA and wait for the full run to pass for that
   commit.
3. While `main` still points to the passing commit, dispatch the release with
   `gh workflow run release.yml --repo tngflx/ccswitchmultirouter --ref main`.
   You can keep committing locally while it runs. Keeping remote `main` on the
   selected commit until publication avoids tag-creation permission errors if
   the workflow files change.

The workflow checks full CI and the updater signing key before packaging. It
creates the tag on the selected commit after the packages pass validation, then
uploads them to a draft. If the upload or publication fails, rerun the failed
jobs in the original workflow to reuse the same commit and draft. If GitHub
reports unexpected draft assets, review the draft and remove those assets before
retrying. The fork's updater reads from GitHub Releases.

### Useful Commands

| Command             | Description                   |
| ------------------- | ----------------------------- |
| `pnpm dev`          | Start dev server (hot reload) |
| `pnpm build`        | Production build              |
| `pnpm typecheck`    | TypeScript type checking      |
| `pnpm test:unit`    | Run unit tests                |
| `pnpm lint`         | ESLint check                  |
| `pnpm format`       | Format code (Prettier)        |
| `pnpm format:check` | Check code formatting         |

For Rust backend:

```bash
cd src-tauri
cargo fmt        # Format Rust code
cargo clippy     # Run linter
cargo test       # Run tests
```

## Code Style

- **Frontend**: Prettier for formatting, ESLint for linting, strict TypeScript (`pnpm typecheck`)
- **Backend**: `cargo fmt` for formatting, `cargo clippy` for linting
- **Tauri 2.0**: Command names must use camelCase

Run all checks before submitting:

```bash
pnpm typecheck && pnpm format:check && pnpm test:unit
cd src-tauri && cargo fmt --check && cargo clippy && cargo test
```

## Pull Request Guidelines

1. **Open an issue first** for new features — PRs for features that are not a good fit may be closed.
2. **Fork and branch** — Create a feature branch from `main` (e.g., `feat/my-feature` or `fix/issue-123`).
3. **Keep PRs focused** — One feature or fix per PR. Avoid unrelated changes.
4. **Follow the PR template** — Fill in the summary, related issue, and checklist.

### PR Checklist

- [ ] `pnpm typecheck` passes
- [ ] `pnpm format:check` passes
- [ ] `cargo clippy` passes (if Rust code changed)
- [ ] Updated i18n files if user-facing text changed

### Commit Convention

We use [Conventional Commits](https://www.conventionalcommits.org/):

```
feat(provider): add support for new provider
fix(tray): resolve menu not updating after switch
docs(readme): update installation instructions
ci: add format check workflow
chore(deps): update dependencies
```

## AI-Assisted Contributions

We welcome AI-assisted contributions, but **the responsibility stays with you**. AI tools lower the cost of writing code — they do not lower the cost of reviewing it. Maintainers are not obligated to clean up AI-generated output.

By submitting a PR, you agree to the following:

1. **You have read and understood your code.** You must be able to explain any line in your PR. If you cannot, it is not ready for review.
2. **You have tested it yourself.** Every change must be verified locally — not just "it looks right." Do not submit code for platforms or features you cannot test.
3. **PRs must be small and focused.** One issue, one PR. Large, sprawling, multi-topic PRs will be closed.
4. **Open an issue first.** Drive-by PRs with no prior discussion — especially AI-generated ones — may be closed without review.
5. **Maintainers may close without explanation.** PRs that appear to be unreviewed AI output — hallucinated fixes, unnecessary refactors, bulk changes with no context — may be closed at the maintainer's discretion.

**In short**: AI is a tool, not a substitute for understanding. Use it to help you contribute better, not to shift work onto maintainers.

## Internationalization (i18n)

CC Switch supports three languages. When modifying user-facing text:

1. Update **all three** locale files:
   - `src/locales/en/translation.json`
   - `src/locales/zh/translation.json`
   - `src/locales/ja/translation.json`
2. Use the `t()` function from i18next for all UI text.
3. Never hardcode user-facing strings.

## Questions?

- [Open a question](https://github.com/farion1231/cc-switch/issues/new?template=question.yml)
- [GitHub Discussions](https://github.com/farion1231/cc-switch/discussions)

---

# 贡献指南

> [English Version](#contributing-to-cc-switch)

感谢你对 CC Switch 的贡献兴趣！参与之前请阅读我们的[行为准则](./CODE_OF_CONDUCT.md)。

## 如何贡献

你可以通过多种方式参与贡献：

- **报告 Bug** — 发现问题？[提交 Bug 报告](https://github.com/farion1231/cc-switch/issues/new?template=bug_report.yml)。
- **建议功能** — 有想法？[提交功能请求](https://github.com/farion1231/cc-switch/issues/new?template=feature_request.yml)。
- **改进文档** — 发现错误或缺失？[报告文档问题](https://github.com/farion1231/cc-switch/issues/new?template=doc_issue.yml)。
- **贡献代码** — 通过 Pull Request 修复 Bug 或实现新功能。
- **翻译** — 帮助改进英文、中文和日文的翻译。

> **安全漏洞**：请不要使用公开 Issue 报告。请参阅我们的[安全策略](./SECURITY.md)。

## 开发环境搭建

### 前提条件

- `.node-version` 固定的 Node.js 和 `package.json` 的
  `packageManager` 固定的 pnpm
- `rust-toolchain.toml` 固定的 Rust 和 Cargo
- Windows 进程身份和计划任务查询需要 PowerShell 7
- [Tauri 2.0 开发环境](https://v2.tauri.app/start/prerequisites/)

> CI 和发布工作流通过 `pnpm/action-setup` 安装 `packageManager` 声明的 pnpm 版本。
> 请在本地安装该版本，或使用支持该版本的 Corepack。升级 pnpm 时，修改
> `package.json` 中的 `packageManager` 字段。

### 快速开始

```bash
# 安装依赖
pnpm install

# 启动开发服务器（热重载）
pnpm dev
```

`pnpm dev` 启动 Vite（前端立即 HMR），并在启动时构建 Tauri 后端。
后端文件连续四小时没有变更后才重新构建；需要立即构建时使用
`pnpm dev:immediate`。

在 Windows 再次运行 `pnpm dev` 会替换此仓库和配置的上一开发会话：先停止
已验证的旧看门狗和启动器，清理其工作进程和监听端口，再使用新命令的参数启动，
并重置崩溃重启次数。并发手动启动按顺序处理；自动崩溃恢复保留已有次数限制，
不会替换仍在运行的新会话。

启用看门狗时，应用、开发工作进程或启动器异常退出都会重新启动完整开发会话，
再次运行 Cargo/Tauri。恢复前会清理上一会话的进程和监听端口，并保留开发参数与
支持的环境变量覆盖；每 30 分钟最多重启五次。正常退出应用或按 Ctrl+C 会停止恢复。
`--no-rebuild` 只抑制启动后的文件编辑触发的构建；启动时仍会构建后端，崩溃恢复仍然有效。
启动器恢复事件保存在 `<配置目录>/logs/dev-watchdog.jsonl`。

现有看门狗开关位于 **设置 → 连接与恢复 → 崩溃恢复**，也可从“常规”顶部的快捷入口进入。
它仍写入同一设备本地 `watchdogEnabled` 设置，与远程访问互不影响。工作进程重启时沿用
原终端输出；启动器本身退出后，完整会话恢复在后台运行，并将输出追加到
`dev-recovery.log`，不会重新打开原终端。显式设置的
`CC_SWITCH_DEV_WATCHDOG_ENABLED` 环境变量仍具有更高优先级；取消该变量后才由 UI 开关控制开发恢复。

Node 重启与重新构建守护只由开发命令启动。发布版忽略
`CC_SWITCH_DEV_SUPERVISOR`，崩溃后仅由 Rust 看门狗重新启动安装态程序。
JavaScript 兼容守护拒绝执行生产环境重启；使用 `--no-restart` 可进行不重启应用的监控，
但仍会写入自身的锁与诊断日志。开发恢复必须显式使用 `--development-mode`，
且不会回退到启动安装态程序。
Windows 身份查询与旧计划任务检查使用内联 PowerShell 7 命令；仓库不再提供 PowerShell 脚本文件。

旧的 `watchdog:run` 与 `watchdog:install` 包命令已移除。
使用 `node scripts/watch-ccswitchmulti.mjs --plan-only` 只预览兼容参数，
生产环境恢复请使用设置中的开关。`pnpm watchdog:legacy:inspect` 只预览本用户
拥有的旧任务/进程移除计划；`pnpm watchdog:uninstall` 执行明确的移除操作。
两者需要 Node 22.12 或更新版本，保留精确身份与所有权校验。

仓库外曾暂存的旧守护副本仍可能由已安装的计划任务启动。更新源码不会自动移除
该副本，Rust 状态正常也不能证明它不存在。必须明确检查/移除本用户拥有的旧任务，
才能确认旧安装环境不存在竞争恢复责任方。源码审计不会自动删除计划任务或修改安装态应用。
仓库不再提供 PowerShell 脚本入口。

恢复状态面板显示实际生效的策略及当前恢复责任方的重启记录。开发会话显式设置
`CC_SWITCH_DEV_WATCHDOG_ENABLED` 时，面板同时显示生效策略和已保存的开关值。
修改开关不会替换显式环境变量；取消该变量并重新启动 `pnpm dev` 后才会使用开关。

开发版与生产版都支持流重试。Safe 模式只在尚未交付输出时重新连接；Aggressive
模式还会在配置的次数限制内向发生失败的 Codex Desktop 对话发送 `continue`。
已知的活动轮次会保存到本地，应用崩溃后在代理恢复就绪时继续运行。
正常完成、用户取消或正常退出应用都会清理恢复状态。

### 此分支的 Git 远程仓库

此仓库只能推送到 `tngflx/ccswitchmultirouter`，不能推送到上游项目。
克隆后安装一次本地保护：

```bash
pnpm git:remotes:install
pnpm git:remotes:check
```

安装不会切换或创建分支、拉取、推送、构建，也不会修改全局 Git 配置。
现有本地分支绑定到 `origin` 同名分支；新分支首次推送时沿用安全默认值。
其他远程保留拉取地址，但推送地址被禁用。

`pre-push` 钩子检查实际目标、Git URL 重写后的所有 `origin` 推送地址及
分支覆盖配置。允许此仓库的 HTTPS 和标准 GitHub SSH 地址；拒绝其他仓库、
URL 内嵌凭据、镜像推送和自定义默认推送 refspec。引用更新必须发布同名的
`refs/heads/*` 分支（或解析到当前分支的 `HEAD`）；标签、删除、跨分支
refspec、分离的 `HEAD` 和非快进更新都会被拒绝。钩子无法判断快进更新是否
带有 `--force`，因此不要强制推送。钩子直接使用安装时的 Node 可执行文件，
因此不依赖 VSCode Git 进程的 PATH。已有钩子或 `core.hooksPath` 不会被覆盖；
需要显式集成，不能为安装此保护而禁用原有钩子。

`pnpm test:git-remotes` 使用隔离的本地 Git 仓库测试，不访问 GitHub。
`pnpm upstream:check` 禁止使用 `origin` 名称，并拒绝悄悄修改已有远程地址；
新建的上游分析远程只允许拉取。

钩子不会随克隆自动安装，新工作区须重新运行安装命令。这是防误操作保护，
不是服务端权限边界；删除或修改钩子、使用 `--no-verify` 仍可绕过本地保护。
Git 可能在执行钩子前连接目标，但被拒绝的推送不会更新远程引用。
不要为让推送通过而绕过保护。

### Windows 本地生产构建

```powershell
pnpm install --frozen-lockfile
pnpm build
```

无需 CI：JavaScript 构建脚本构建前端、编译 release 模式的 Rust 程序，并生成 NSIS 安装包。
清理临时 Cargo target 前，可执行文件会导出到
`output/production/cc-switch.exe`，资源保存在旁边，安装包位于
`output/production/bundle/nsis/`。可通过
`pnpm build -OutputDir D:\builds\ccswitch` 指定输出目录。
也可使用 `pnpm build --output-dir D:\builds\ccswitch`。
`pnpm test:lifecycle` 验证守护、安装器、构建事务和旧入口参数转发，
不会实际构建或安装应用。
本地构建不签署更新包，也不会自动安装或发布。

需要包含依赖校验、类型检查、构建校验、元数据和校验和的完整发布导出时，
在已提交所有跟踪文件修改的工作区运行 `pnpm release:local`。
`pnpm release:local:skip-build` 从 `CARGO_TARGET_DIR/release` 或
`src-tauri/target/release` 重新导出现有编译产物，不读取 `pnpm build` 的导出目录。
脚本会报告配置的发布目录。构建、发布、缓存清理和诊断入口均使用 JavaScript；
`pnpm scripts:check` 检查仓库不含 PowerShell 脚本，并在 CI 与前端构建前强制执行。
依赖管理器自动生成的启动 shim 不属于仓库源码。

发布输出只能位于安全的外部目录或 `output/` 的严格子目录。非空输出必须通过完整的
规范所有权清单校验，或通过旧版完整发布的校验和及产物身份迁移校验。只有旧
`LOCAL-BUILD.json` 名称的目录不会自动覆盖；请保留原目录并选择新的空输出路径。
发布 hook 安装不会覆盖已有 hook 或 `core.hooksPath`；已有 hook 需要手动集成命令。

无人调用的旧脚本事务重装/回滚命令和一次性 Windows 辅助脚本已退役，未用不完整的
执行适配器冒充替代实现；日常开发、打包及 NSIS 安装并不调用这些旧工具。
详情见 `docs/audits/2026-11-17-no-powershell-script-migration.md`。

### 本地预检和手动触发 GitHub CI

普通提交和 Pull Request 在本地运行受影响的检查。GitHub CI 由仓库所有者手动启动。
距离上次完整 CI 通过约十个提交时，审查当前批次。对于候选发布版本或需要跨平台验证的
变更，所有者可以提前运行 CI。

先提交候选变更，确认 `git status --short` 输出为空，确保本地检查覆盖的是已提交的文件。
使用已安装的开发依赖，在仓库根目录运行以下预检。将 `BASE_SHA` 替换为这一批
变更之前的提交。

```sh
git diff --check BASE_SHA HEAD
pnpm scripts:check
python -B -m unittest discover -s scripts/ci -p 'test_*.py'
pnpm typecheck
pnpm format:check
pnpm catalog:verify --with-unit-suite
pnpm contract:check
pnpm contract:test
cargo fmt --check --manifest-path src-tauri/Cargo.toml
cargo clippy --locked --manifest-path src-tauri/Cargo.toml -- -D warnings
cargo test --locked --manifest-path src-tauri/Cargo.toml
```

另外运行受影响功能的定向回归测试。检查通过后，用 `git rev-parse HEAD` 记录完整 SHA。
远程 `main` 指向该提交后，仓库所有者可在 Actions 的 `CI` 工作流中选择 `main` 并输入
已验证的完整 SHA，也可将下面命令中的 `FULL_SHA` 替换为该值后运行。

```sh
gh workflow run ci.yml --repo tngflx/ccswitchmultirouter --ref main -f commit=FULL_SHA
```

如果启动前 `main` 已更新，先在本地验证新的候选提交，再启动完整 CI。

### 批量发布 GitHub 版本

1. 将多个提交作为一批发布。将 `package.json`、`src-tauri/tauri.conf.json`、
   `src-tauri/Cargo.toml` 以及 `src-tauri/Cargo.lock` 中 `cc-switch` 包条目的版本
   更新为同一个未使用的版本号。运行本地预检，再将已验证的批次推送到 `main`。
2. 输入已验证的完整 SHA 手动启动 CI，等待该提交通过完整检查。
3. 确认 `main` 仍指向已通过检查的提交，然后运行
   `gh workflow run release.yml --repo tngflx/ccswitchmultirouter --ref main` 手动启动发布。
   发布期间可以继续在本地提交。让远程 `main` 保持在所选提交直到发布完成，可避免
   工作流文件变更导致的标签创建权限错误。

工作流会在打包前检查所选提交的完整 CI 结果和 updater 签名密钥。发布包验证通过后，
工作流会为该提交创建标签，然后上传到发布草稿。如果上传或发布失败，请在原工作流中
重新运行失败的任务，以继续使用同一提交和已有草稿。若 GitHub 提示草稿有额外的文件，
请检查草稿并移除这些文件，再重试。
此分支从 GitHub Releases 获取自动更新。

### 常用命令

| 命令                | 说明                     |
| ------------------- | ------------------------ |
| `pnpm dev`          | 启动开发服务器（热重载） |
| `pnpm build`        | 构建生产版本             |
| `pnpm typecheck`    | TypeScript 类型检查      |
| `pnpm test:unit`    | 运行单元测试             |
| `pnpm lint`         | ESLint 检查              |
| `pnpm format`       | 格式化代码（Prettier）   |
| `pnpm format:check` | 检查代码格式             |

Rust 后端命令：

```bash
cd src-tauri
cargo fmt        # 格式化 Rust 代码
cargo clippy     # 运行 Clippy 检查
cargo test       # 运行测试
```

## 代码规范

- **前端**：使用 Prettier 格式化、ESLint 检查、严格 TypeScript（`pnpm typecheck`）
- **后端**：使用 `cargo fmt` 格式化、`cargo clippy` 检查
- **Tauri 2.0**：命令名必须使用 camelCase

提交前运行所有检查：

```bash
pnpm typecheck && pnpm format:check && pnpm test:unit
cd src-tauri && cargo fmt --check && cargo clippy && cargo test
```

## Pull Request 指南

1. **先开 Issue 讨论** — 新功能请先开 Issue，不适合项目方向的 PR 可能会被关闭。
2. **Fork 并创建分支** — 从 `main` 创建功能分支（如 `feat/my-feature` 或 `fix/issue-123`）。
3. **保持 PR 专注** — 每个 PR 只做一件事，避免无关改动。
4. **遵循 PR 模板** — 填写概述、关联 Issue 和检查清单。

### PR 检查清单

- [ ] `pnpm typecheck` 通过
- [ ] `pnpm format:check` 通过
- [ ] `cargo clippy` 通过（如修改了 Rust 代码）
- [ ] 如修改了用户可见文本，已更新国际化文件

### 提交信息规范

我们使用 [Conventional Commits](https://www.conventionalcommits.org/)：

```
feat(provider): add support for new provider
fix(tray): resolve menu not updating after switch
docs(readme): update installation instructions
ci: add format check workflow
chore(deps): update dependencies
```

## AI 辅助贡献

我们欢迎 AI 辅助的贡献，但**责任始终在你身上**。AI 工具降低了写代码的成本，但并没有降低 review 的成本。维护者没有义务替你清理 AI 的产出。

提交 PR 即表示你同意以下规则：

1. **你已阅读并理解了你的代码。** 你必须能解释 PR 中的每一行。如果做不到，说明还没准备好提交 review。
2. **你已亲自测试过。** 每个改动都必须在本地验证——而不是"看起来对"。不要提交你自己无法测试的平台或功能的代码。
3. **PR 必须小而聚焦。** 一个 Issue 对应一个 PR。大而散、跨多个主题的 PR 会被直接关闭。
4. **先开 Issue 讨论。** 没有事先讨论的"路过式 PR"——尤其是 AI 生成的——可能会被直接关闭。
5. **维护者可以直接关闭。** 看起来是未经审阅的 AI 产出的 PR——虚构的修复、不必要的重构、缺乏上下文的批量改动——维护者可自行决定关闭。

**一句话总结**：AI 是工具，不是理解力的替代品。用它来帮助你更好地贡献，而不是把工作转移给维护者。

## 国际化（i18n）

CC Switch 支持三种语言。修改用户可见文本时：

1. **同时更新三个**语言文件：
   - `src/locales/en/translation.json`
   - `src/locales/zh/translation.json`
   - `src/locales/ja/translation.json`
2. 所有 UI 文本使用 i18next 的 `t()` 函数。
3. 不要硬编码用户可见的字符串。

## 有疑问？

- [提问](https://github.com/farion1231/cc-switch/issues/new?template=question.yml)
- [GitHub 讨论区](https://github.com/farion1231/cc-switch/discussions)
