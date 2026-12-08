# Git worktrees under PV

PV watches the Git worktrees of every Project linked in a repository's main checkout. That includes worktrees created by agent apps, wherever they live on disk. For each one, PV links the matching directory as its own Project. You don't run a PV command for this.

## What a worktree gets

- **Its own Project:** the slug is based on `<source-slug>-<worktree-directory>`. If served, the hostname is the slug plus `.test`, such as `acme-happy-otter.test`. Collisions can add a numeric suffix. Always look up the hostname.
- **Its own data:** each declared allocation gets its own database, Redis key prefix or bucket. Check the application's connection before using it, especially if the worktree already had an env file.
- **A copied env file:** if the configured env file is absent in the worktree and exists in the source Project, PV copies it before `prepare`, restores values marked `# pv: ` and clears the PV block. Restored values can still point at the source checkout's database. Keep database writes out of `prepare`. Reconciliation then renders the worktree's values.
- **Its own config:** PV reads the Project config on disk in the worktree, with defaults when the file is absent.
- **Monorepos:** each linked member gets its own Project. If `apps/web` and `apps/api` are linked in the main checkout, a worktree at `../feat` gets Projects at `../feat/apps/web` and `../feat/apps/api`.

## Wait until it is ready

A new worktree passes through these stages:

1. **Discovery.** Usually within a second of Git creating the worktree. PV runs `prepare` before linking when [both hook lists are approved](#hooks). If `prepare` fails, discovery stays blocked until the daemon restarts. Ask the developer to fix the cause in the hook error and follow its `pv daemon:restart` hint. If discovery stalls before any hook job appears, check `pv logs` for the discovery error.
2. **Linked.** `pv list --json` lists a Project whose `path` is inside the worktree.
3. **First reconciliation.** PV holds a discovered Project's route until its first successful allocation and env reconciliation. For a served Project, check its exact URL and distinguish Gateway errors from application responses. For a resource-only Project, check `pv status --json` for failures and probe the allocations you need with the application's connection or a client. `env` in `pv list --json` describes env state only. Report readiness as unconfirmed if the available evidence is inconclusive or the sandbox blocks your checks.
4. **Setup.** After the first successful reconciliation, PV runs declared `setup` hooks once, subject to the [hook approval rules](#hooks). The page can load before setup finishes.

To follow setup, look at `pv jobs --json` for entries with `kind: "hooks"`:

- `scope` is `project:<id>` (the `id` from `pv list --json`), or `worktree:<source-id>:<worktree-id>` before the worktree is linked.
- `status` is `running`, `succeeded` or `failed`. Read `summary` or `error` for the phase and outcome. Daemon hook runs include their log path when a log was written. Job history is bounded.
- A run skipped for lack of approval can show `succeeded` with a `summary` that says it was skipped and names `pv hooks:trust`. Tell the developer which phase was skipped. `pv hooks:trust` records approval only.

Wait for the worktree to be linked, its first reconciliation to succeed, and any active hooks to finish before asking the developer to rerun hooks with `pv link <path>`. Pass the exact Project `path` from `pv list --json`, or run bare `pv link` from that directory. Bare `pv link` uses the current directory, so the worktree root is correct only for a Project at that root. From the worktree root of a monorepo, run `pv link apps/web` for the `apps/web` Project. Linking the path before PV discovers it can register it as an ordinary Project.

Until the worktree has a matching Project, report it as unlinked. Current-directory Project lookup stops at the Git checkout boundary, and the PHP and Composer shims use global PHP when no Project matches.

Before handing over a worktree URL, say what you verified: the Project exists, its URL answers, and setup succeeded, was skipped, or isn't declared. Say which of these you couldn't check.

## Hooks

Project config may declare shell commands under `hooks.prepare` and `hooks.setup`. PV runs them only after the developer approves each command's exact text in a terminal via `pv hooks:trust` or `pv link`. Worktrees share the main checkout's approvals for the same folder. A changed or new command needs approval again. One unapproved command in either list makes PV skip both lists. PV still links and provisions the worktree.

## Cleanup

- **`git worktree remove`** (or `git worktree prune` after deleting the folder) makes PV unlink the Projects it discovered there and **queue deletion of their databases, Redis keys and buckets across tracks**. Failed cleanup stays pending in `pv status` and is retried on the next system reconciliation.
- **`pv unlink`** from the discovered Project's directory keeps its data and opts that Project out of discovery for the life of the Git worktree registration.
- **A deleted folder** that Git still registers stays linked and shows `status: "missing"`.

Ask the developer before removing a worktree whose data they may want.
