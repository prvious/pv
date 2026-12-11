---
name: pv
description: Work in a PHP or Laravel project managed locally by PV, the `pv` command-line tool that serves `.test` sites over HTTPS and runs PHP, MySQL, Postgres, Redis, Mailpit and S3-compatible storage. Use it to find a project's URL and databases, check a new Git worktree, change PHP or services through Project config, verify a change over HTTPS, or troubleshoot `php`, `composer`, a `.test` URL or a database connection.
---

# Working with PV

This skill is published by the PV project. It describes how PV runs the project you are working in, so you can use the environment the developer already has instead of building another.

PV calls each linked directory a **Project**. Use `pv list --json` to confirm it is linked. A Project can declare its own database, Redis and storage allocations and environment mappings in `pv.yml` or `pv.yaml`. PV gives served Projects an `https://<hostname>` URL. A Project with `serve: false` can use resources without a site.

## Ground rules

- **Use the `.test` URL for served Projects.** PV runs the server in PHP mode. In proxy mode, follow the Project's instructions to start your upstream server on the configured loopback port.
- **Use PV's PHP and Composer.** Check that `command -v php` resolves to `$HOME/.pv/bin/php`. If it resolves elsewhere, use `~/.pv/bin/php`, `~/.pv/bin/composer` and `~/.pv/bin/pv` by full path.
- **Leave hook approval to the developer.** Tell them which commands need approval. `pv link` in the Project's directory prompts for approval before running unapproved hooks. `pv hooks:trust` records approval only.
- **Don't delete data.** Never run `pv uninstall`, or any `:uninstall` with `--prune` or `--force`. Ask before running `git worktree remove`, which [queues allocation deletion](references/worktrees.md#cleanup).
- **Keep secrets out of logs and chats.** Both `pv project:env` and `pv project:env --json` print the rendered environment, including secrets such as passwords and keys. Pipe the output directly into a filter for the nonsecret key you need. Keep the full output out of terminal logs, tool output and chats.
- **Leave the PV block in the env file alone.** PV owns the lines between `# >>> PV MANAGED` and `# <<< PV MANAGED`, and marks values it overrides with `# pv: `. Change the Project config to update those values.

## Find the Project, its URL and its databases

```sh
pv list --json
```

The JSON object contains a `projects` array. Each entry has `id`, `path`, `config_path`, `slug`, `mode`, `hostname`, `env_file`, `php`, `resources`, `env` and `status`. It may also have `proxy_port`, `config_error` or `env_detail`.

1. Pick the entry whose `path` is your working directory or its nearest parent in the same Git checkout. If there is no matching Project in a worktree yet, see [worktrees](references/worktrees.md).
2. A served Project's URL is `https://<hostname>`. A `resource-only` Project has `hostname: null`. The `php` value is the recorded desired track, `default`, or `none` for a proxy Project. `env_file` is the configured relative path, usually `.env`, or `null` when the config cannot be read.
3. `resources` lists recorded `{resource, track}` pairs. `status` is `missing` for a missing directory, `config-invalid` for a config error detected by `pv list`, and `unknown` when those checks pass. `env` is `invalid` for a missing Project or invalid config, or `pending`, `rendered`, `warning` or `failed` based on recorded env state. With no mappings it is usually `none`, but an ignored PHP extension can still produce `warning`. Recorded state can predate your latest edit. Use the [checks below](#change-php-or-services) and [worktree checks](references/worktrees.md#wait-until-it-is-ready) to verify readiness.

`pv project:env` previews the current mappings against recorded allocation state, which can still show the previous connection after a track change. Filter only a key you have confirmed maps to `${database}`, such as `DB_DATABASE` in the example below.

```sh
pv project:env --json | jq -er '.DB_DATABASE'
```

Before any database write, verify the intended allocation, track and port against the application's actual connection and selected database. If the database name is unmapped, check the application's connection settings or ask the developer. See [databases and services](references/databases.md) to connect a client, read caught mail, or find a Redis prefix or bucket.

## Change PHP or services

Edit the existing `pv.yml` or `pv.yaml` at the linked Project's root. Use `pv.yml` when creating a config from scratch. PV rejects having both files. The daemon watches either name and reconciles PHP, services, allocations and the configured env file. `pv list --json` reports `config-invalid` for errors it detects. A generated allocation name that is too long can pass those checks and fail reconciliation. When PV rejects an invalid Project config, it keeps the last valid serving config.

```yaml
php: "8.4"
root: public
env:
  APP_URL: "${url}"
postgres:
  version: "18"
  allocations:
    app:
      env:
        DB_CONNECTION: pgsql
        DB_HOST: "${host}"
        DB_PORT: "${port}"
        DB_DATABASE: "${database}"
        DB_USERNAME: "${username}"
        DB_PASSWORD: "${password}"
```

In a linked Project, `pv php:use 8.4` installs the track if needed and writes the PHP version into the existing config, creating `pv.yml` when neither config file exists. PV rejects the Project command in active proxy mode. Check the resulting diff because PV rewrites the whole YAML file and can discard comments and anchors.

To check an edit, look in `pv jobs --json` for `kind: "reconcile"`, `scope: "project:<id>"` (using the `id` from `pv list --json`) and a `started_at` later than the edit. Read its `summary` on `succeeded` or `error` on `failed`. Timestamps have one-second precision, so a `started_at` in the same second as the edit is inconclusive. If the newest job predates the edit and the change is still unapplied, wait for it to finish, then resave or touch **the existing file you edited** in the Project. Job history is bounded and reconciliation requests can coalesce. Verify the requested effect directly and report it as unconfirmed if you cannot check it.

## Git worktrees

PV discovers Git worktrees of Projects linked in the main checkout and links the corresponding Project directory in each worktree. Each discovered Project has its own declared allocations and, if served, its own hostname. Read [worktrees](references/worktrees.md) to check readiness and understand cleanup.

## Verify a change

Requests to `https://<hostname>` from PHP or Node need PV's certificate authority. Agent sandboxes may block them entirely. Read [verifying](references/verifying.md) before you conclude that a page is broken, and never turn off TLS verification to make a check pass.

## When something fails

Start with `pv status --json` and `pv doctor --json`, then [troubleshooting](references/troubleshooting.md).
