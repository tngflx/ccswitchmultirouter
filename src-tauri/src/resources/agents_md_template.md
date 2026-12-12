# AGENTS.md

## Project

- Purpose: <<one line: what this project does>>
- Stack: <<framework / language / runtime, exact versions if pinned>>
- Canonical entry point: <<file or command that starts the product>>

## Layout

- `<<dir>>`: <<what lives here>>
- `<<dir>>`: <<what lives here>>
- `<<dir>>`: <<what lives here>>
- Generated / excluded: node_modules, target, dist, .next, artifacts, tmp
- Tests: <<Tests: directory>>  Fixtures: <<Fixtures: directory>>  Docs: <<Docs: directory>>

## Commands

- Dev: <<exact command>>
- Test: <<exact command>>
- Lint / typecheck: <<exact command>>
- Build / release: <<exact command, and who may run it>>

## Project rules

- Preserve unrelated work and use the repository's existing checkout and services.
- Use scoped, noninteractive checks while iterating, and keep generated outputs in the repository's normal cache policy.
- Keep secrets out of source, fixtures, logs, diagnostics, and previews.
- Keep shared runtime and live-resource ownership explicit when the repository has them.

## Done means

- Run the relevant tests, formatting checks, type checks, and repository-specific validation commands.
- Report changed paths, verification commands, scratch cleanup, side effects, and any live behavior that remains unverified.

## Shared defaults

- Global working agreements load from `~/.codex/AGENTS.md`. Add repository-specific facts here and keep the shared defaults in that global file.
- Use one unique `%TEMP%` scratch directory per run, set output paths explicitly, remove that directory on success or failure, and report the cleanup result.
- Preserve unrelated work and avoid destructive reset, clean, prune, wildcard-delete, or cache-purge commands without explicit approval.
- Use scoped, noninteractive checks, keep user-owned application and release artifacts behind the repository's approval rules, and distinguish source checks from live behavior.
- Spawn subagents with fresh bounded context and keep shared runtime or live-resource ownership with the main agent.
- Keep credentials and personal data out of source, fixtures, logs, diagnostics, and previews.
