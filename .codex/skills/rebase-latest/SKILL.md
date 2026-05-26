---
name: rebase-latest
description: Rebase the current Codex branch on the latest upstream origin/main, preserve local/user changes, resolve conflicts safely, validate the build/tests, and push the rebased branch to the fork when requested. Use when the user asks to rebase, rebase origin, update from upstream, sync with latest origin/main, or prepare a branch after rebase.
---

# Rebase Latest

## Goal

Rebase the current branch on the latest upstream `origin/main` without losing work, validate the result, and push to the fork only when requested.

This repo normally uses:

- `origin`: upstream `https://github.com/openai/codex.git`
- `my`: user fork `git@github.com:yuguorui/codex-plus.git`
- working branch: usually `main`

Confirm these from local git state instead of assuming.

## Safety Rules

- Start with `git status --short --branch`.
- If there are uncommitted changes, inspect them. Do not overwrite or discard user changes.
- Do not use `git reset --hard`, `git checkout --`, or other destructive commands unless the user explicitly asks.
- Prefer non-interactive commands.
- If rebasing published fork history, push with `--force-with-lease`, not plain force.
- If conflicts involve files changed by the user in the working tree before the task, preserve user intent and ask only if the conflict is ambiguous.
- If the user asked to push/build after rebase, complete those steps in the same turn when feasible.

## Standard Workflow

1. Inspect state:

   ```bash
   git status --short --branch
   git remote -v
   git log --oneline --decorate -8
   ```

2. Fetch upstream:

   ```bash
   git fetch origin
   ```

3. Rebase onto upstream main:

   ```bash
   git rebase origin/main
   ```

   If an interactive autosquash rebase is explicitly needed, use:

   ```bash
   GIT_SEQUENCE_EDITOR=: git rebase -i --autosquash origin/main
   ```

4. Resolve conflicts conservatively:

   - Use `git status --short` to list conflicted files.
   - Read both sides before editing.
   - Keep unrelated user edits.
   - Never hand-merge generated schema/fixture files:
     - When `codex-rs/core/config.schema.json` conflicts, resolve all Rust source conflicts for that commit first, then regenerate it cleanly with the `dev-small` profile so every individual commit stays valid and passes `config_schema_matches_fixture` without creating a separate `target/debug` build tree:

       ```bash
       git checkout --ours codex-rs/core/config.schema.json
       cargo run --manifest-path codex-rs/Cargo.toml --profile dev-small -p codex-config-schema --bin codex-write-config-schema
       git add codex-rs/core/config.schema.json
       ```

     - Similarly, when generated app-server schema fixtures (`codex-rs/app-server-protocol/schema/*` or generated SDK files) conflict, resolve Rust source conflicts first and regenerate via `just write-app-server-schema` before staging.
   - After editing a conflicted file, run `git add <file>`.
   - Continue with `git rebase --continue`.
   - Repeat until complete.

5. Run validation appropriate to the touched area.

   For Rust changes under `codex-rs`, use the `dev-small` Cargo profile (`debug = "none"`, `strip = "symbols"`) to speed up compilation/linking and minimize disk usage during daily rebases (`--profile dev-small` for `cargo check` / `cargo run` / `just fix`, and `--cargo-profile dev-small` for `just test`):

   ```bash
   just fmt
   just test --cargo-profile dev-small -p <changed-crate>
   just fix --profile dev-small -p <changed-crate>
   ```

   Use `codex-core` for core changes. Do not run `cargo test` directly. `.github/scripts/fork-key-tests.sh` also defaults to `dev-small` (overridable via `CODEX_FORK_CARGO_PROFILE`).

   For workflow-only or docs-only changes, use the narrowest relevant validation. If no local build applies, state that explicitly.

6. Check final state:

   ```bash
   git status --short --branch
   git log --oneline --decorate -5
   ```

7. If the user asked to push to the fork:

   ```bash
   git push --force-with-lease my <branch>
   ```

8. If the user asked to trigger the fork release build:

   ```bash
   gh workflow run fork-release.yml -R yuguorui/codex-plus --ref <branch>
   gh run view -R yuguorui/codex-plus <run-id> --json name,status,conclusion,event,headBranch,headSha,url,createdAt
   ```

## Remote Scheduled Workflow

For remote periodic rebase, use the GitHub Actions workflow at
`.github/workflows/fork-auto-rebase.yml` (scheduled daily at 18:00 UTC / 02:00 Asia/Shanghai and runnable via `workflow_dispatch`, with a 180-minute job timeout):

1. Check out `main` with `fetch-depth: 0` and `persist-credentials: false` so no GitHub token is written to `.git/config`, then fetch `upstream main` and skip the rebase when `upstream/main` is already an ancestor of `HEAD`.

2. Pre-configure `./.github/actions/setup-rusty-v8` before the rebase agent runs whenever `HEAD` and `upstream/main` share the same `v8` crate version (and clear stale `v8-*` fingerprints after `rust-cache` restore), then download the latest published `codex++` release package (`codex++` and `codex-code-mode-host`) and run `codex++ exec` (DeepSeek Responses, 120-minute step timeout / `timeout 6900`, with a prompt that explicitly forbids pushing) to rebase onto `upstream/main`, resolve conflicts, regenerate schema fixtures with `dev-small`, run `.github/scripts/fork-key-tests.sh`, and autosquash cleanly.

3. Run deterministic post-rebase verification steps:

   - Audit fork invariants with `git merge-base --is-ancestor` and `.github/scripts/validate-fork-rebase.sh`.
   - Verify no rebase is still in progress and the working tree is clean:

     ```bash
     test ! -d .git/rebase-merge
     test ! -d .git/rebase-apply
     git status --porcelain=v1 -uall
     ```

   - If `upstream/main` bumped the `v8` crate version, run `./.github/actions/setup-rusty-v8` after the rebase (so it resolves the post-rebase `upstream/main` V8 version), then validate with `.github/scripts/fork-key-tests.sh`.

4. Push only from a deterministic shell step (`Push rebased fork branch`), passing `secrets.CODEX_PAT` strictly via an ephemeral `http.https://github.com/.extraheader` on `git push --force-with-lease origin HEAD:main`, and then trigger `fork-release.yml`.

Do not let Codex push directly from the agent prompt, and do not persist push credentials into `.git/config` before the agent runs. Keeping push in a separate deterministic workflow step preserves credential isolation and predictable retry behavior.

If Codex cannot resolve the rebase safely, the workflow fails and requires manual intervention.

## Reporting

In the final response, include:

- final branch and head SHA
- whether rebase completed cleanly or conflicts were resolved
- validation commands run and results
- whether push happened, including remote/branch
- workflow URL if a fork build was triggered
