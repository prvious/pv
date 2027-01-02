# PV User Guide

PV manages local PHP Projects on macOS and Linux. It installs the PV app, configures `.test` routing, runs a per-user daemon, and manages PHP/FrankenPHP, Composer, MySQL, Postgres, Redis, Mailpit, and RustFS artifacts from PV manifests.

## Install

PV supports macOS 14 or later and glibc-based Linux on ARM64 and x86-64.
Linux needs glibc 2.35 or newer, systemd with a user session, systemd-resolved
with `127.0.0.53` first in `/etc/resolv.conf`, sudo and NSS `certutil`. The same
binary for your CPU works across the [tested distributions](../../DESIGN.md#platform-scope).
Alpine, WSL and running PV inside a container are unsupported.
The owner is testing these releases before wider distribution.

Run one of the following commands in Bash or Zsh. From fish, start `bash` first.
The installer runs only after the download succeeds.

**Stable** (once available)

```shell
installer=$(curl -fsSL https://blob.pv.prvious.dev/install) && bash -s -- <<< "$installer"
```

**Beta**

```shell
installer=$(curl -fsSL https://blob.pv.prvious.dev/install) && bash -s -- --channel beta <<< "$installer"
```

The installer downloads separate `pv` and `pv-helper` binaries, verifies both SHA-256 checksums, installs them under `~/.pv/bin/releases/<version>/`, updates the active `~/.pv/bin/pv` symlink, and runs `pv setup` unless `--no-setup` is used.

The first setup needs administrator authentication on macOS or sudo on Linux to register PV's small privileged helper. Later DNS and local-CA repairs use that on-demand helper without repeated `sudo` prompts, including after reboot. PV's daemon, Gateway, DNS resolver, and Managed Resources remain unprivileged. The helper supports one owning account per machine. The original owning account must uninstall/remove its helper before the replacement account runs setup; if that account is unavailable, manual administrator recovery is required.

Add installer flags after `bash -s --` and before `<<<`.

- `--channel beta` selects the beta release and saves that choice during setup. With `--no-setup`, follow up with `"$HOME/.pv/bin/pv" setup --channel beta`.
- `--yes` accepts PV prompts. The system may still ask for administrator credentials.
- `--non-interactive` disables prompts and fails if confirmation, shell profile editing, or administrator authentication is required.
- `--no-setup` installs both user-owned binaries without running setup or registering the root helper.
- `--no-path` skips automatic shell profile edits.

## Setup

The installer runs setup by default. To finish a stable install after `--no-setup` or repair system integration, run

```shell
"$HOME/.pv/bin/pv" setup
```

`pv setup` creates the PV state layout, optionally repairs the PV-managed shell profile block, configures `.test` DNS, trusts the PV local CA for browsers and managed PHP, and records the default Managed Resources. It registers and starts the daemon as a LaunchAgent on macOS or a systemd user service on Linux.

Fresh setup fetches the Managed Resource artifact manifest before planning default resources. If the fetch fails and a cached manifest exists, PV may use the cached manifest with a warning. If no cached manifest exists, setup fails before default-resource planning and remains safe to rerun.

Current default setup tracks are PHP/FrankenPHP `8.5`, Caddy `2`, Composer `2`, MySQL `8.4`, Postgres `18`, Redis `8.8`, Mailpit `1`, and RustFS `1`. Setup installs the desired default resources but does not start backing services until a linked Project needs them.

## Shell Integration

`pv env` prints shell code for PV-managed binaries and Composer paths:

```shell
eval "$("$HOME/.pv/bin/pv" env --shell zsh)"
```

Supported shells are `zsh`, `bash`, and `fish`. PV does not auto-install shell completions; generate them with:

```shell
pv completions zsh
```

## Initialize Project Config

Run `pv init` from an existing Project directory, or pass a Project path:

```shell
pv init
pv init path/to/project
```

In an interactive terminal, PV inspects existing Project config plus local Composer, package, env, Laravel, and document-root signals. It suggests PHP, document root, `APP_URL`, Vite TLS env mappings, and detected MySQL, Postgres, Redis, Mailpit, and RustFS/S3 resources. You can accept those defaults or edit the PHP track, document root, selected resources, resource tracks, and allocation names before previewing the YAML and confirming the write.

For non-interactive use, choose one of these modes:

```shell
pv init --print
pv init --yes
```

`--print` writes the generated YAML to standard output without changing files. `--yes` writes the detected defaults without prompting. Without either flag, non-interactive input fails rather than choosing for you.

New config is written to `pv.yml`. If only `pv.yaml` already exists, PV updates it instead. Existing config values are preserved unless changed in the interactive editor. Explicit allocation edits replace that resource's allocation names, while detected resources are added without removing existing resources or env mappings.

If the Project declares a `proxy` port, `pv init` skips PHP and document-root defaults and prompts, even with `serve: false`.

For Projects without a declared `proxy` port, Vite detection generates env mappings named exactly `VITE_DEV_SERVER_CERT` and `VITE_DEV_SERVER_KEY`. The Project's `vite.config.js` must read those values; `pv init` does not edit it.

`pv init` directly writes only Project config. It does not link the Project, request reconciliation, call the daemon, install or start resources, write `.env`, or run framework or package commands. An already-linked Project may still reconcile automatically when the daemon observes the config change. `pv init` does not migrate Herd config and does not generate `serve: false`. Run `pv link` afterward when initializing an unlinked Project.

## Link, Open, And List

Link a Project from the current directory:

```shell
pv link
```

Link another directory or choose a hostname:

```shell
pv link ~/Code/acme --hostname acme.test
```

`pv link` records desired Project state and requests daemon reconciliation. It can run before setup, but the Project is not reachable until setup completes.

If you change a Project's hostname and its configuration cannot be applied, PV releases its old route the next time the Gateway applies an update. Fix the error shown by `pv status` to serve the Project at its new hostname.

When you add or edit `hooks.prepare` or `hooks.setup` commands in `pv.yml`, review them without re-linking:

```shell
pv hooks:trust
```

Run it from the Project directory. It shows unapproved commands and asks once, defaulting to No, just like `pv link`. Yes remembers approval for each exact command; it does not run hooks, link the Project, or request reconciliation. Worktrees share the main checkout's approvals for the same Project folder. It needs no running daemon or existing link. Without an interactive terminal it warns and saves no new approvals; there is no `--yes` flag. Empty or already-approved hook lists need no prompt. Run `pv link` when you want to execute the hooks; trusting them alone does not retry previously skipped runs. Normal background worktree discovery can use the approvals for future hook runs.

PHP-served Projects also answer one-label subdomains over HTTPS, such as `https://tenant.acme.test` for `acme.test`. To send a subdomain to a different Project, link that Project with the exact hostname, such as `pv link ~/Code/api --hostname api.acme.test`. Its exact hostname wins while it is served. While it is resource-only (`serve: false`), the parent answers that hostname.

Open a linked Project:

```shell
pv open
pv open acme.test
```

List linked Projects:

```shell
pv list
pv list --json
```

Unlink a Project. PV never deletes the Project directory, and it takes its own
values out of the env file:

```shell
pv unlink
pv unlink acme.test
```

PV deletes the Project's databases, Redis keys, and buckets 30 minutes later.
Until then, `pv link` in the same folder brings them back, and says so. That also
works after you moved the folder, but not after you renamed it. `pv unlink` and
`pv status` show what is waiting. To keep it longer, run `pv cleanup:delay never`; to
delete it now, run `pv cleanup:run`.

If you delete a Project's folder without unlinking it, PV unlinks the Project
after 2 hours, and its data waits another 30 minutes. `pv status` shows when. PV
leaves the Project alone while its drive is unplugged, if the parent folder is
gone too, or if the folder was inside a Git checkout, where another branch may
still have it.

If you moved or renamed a folder above the Project, run `pv link` in the new place
within that time. PV recognizes the Project by its folder name and keeps its data.
If you rename the Project's own folder, PV can't recognize it. Rename it back within
the 2 hours and nothing changes. During the 30 minutes after that, rename it back and
run `pv link` there, or PV deletes its data.

## HTTPS certificate trust

`pv setup` installs a local certificate authority (CA) for HTTPS on `.test` domains. PV keeps the public root at `~/.pv/certificates/ca.pem`. The signing key stored on your machine belongs to an intermediate certificate restricted to `.test`.

- Run `pv ca:status` to inspect your certificates and trust settings.
- Run `pv ca:trust` to repair trust. It keeps a healthy CA, so you can safely rerun it after an interrupted upgrade or rotation.
- Run `pv ca:trust --rotate` to replace the CA and signing key immediately, for example if you think the key was exposed.
- Run `pv ca:untrust` to remove trust and keep the local files.

PV replaces older unrestricted CAs during setup or an update. It also renews the CA when you run `pv setup`, `pv update` or `pv ca:trust` within 30 days of expiry. If an update stops partway through, run `pv update` again to finish with the same replacement CA. An update leaves PV untrusted if you previously removed trust.

After a rotation, PV refreshes the Gateway and Project certificates when the daemon reconciles. Their paths stay the same. If you manually imported the old root into a separate trust store, remove it and import the new `ca.pem`. Restart any app that loads certificates only at startup.

On macOS, PV-managed PHP and Composer trust `.test` certificates after `pv ca:trust`. PHP uses Apple's `/etc/ssl/cert.pem` for public roots and does not use authorities added only to the keychain.

For another authority, such as a corporate proxy or internal CA, set both `openssl.cafile` and `curl.cainfo` in `~/.pv/resources/php/<track>/etc/php.ini` to a PEM bundle that includes that authority and the roots you still need.

Running PHP workers may keep trusting a removed CA until they restart. Run `pv php:restart <track>` for each affected PHP track.

For Node.js, start the process with `NODE_EXTRA_CA_CERTS="$HOME/.pv/certificates/ca.pem"`.

## Use your own development server

Add the server's loopback port to its `pv.yml` and run your usual development command. The upstream should speak HTTP on `127.0.0.1`.

```yaml
proxy: 3000
```

```shell
pv link ~/Code/api --hostname api.acme.test
pv open api.acme.test
```

PV serves `https://api.acme.test` with its local CA and forwards to `http://127.0.0.1:3000`. The proxy Project gets the exact hostname and can still use PV-managed databases, other resources, and environment settings. Keep the dev server in its usual terminal or IDE. If PV cannot reach it, the Gateway returns a 502 with the expected address. Choose distinct ports for Projects you run side by side.

Some development servers told to use `localhost` listen only on IPv6 `::1`, which PV doesn't reach; Vite and frameworks built on it can do this. If PV returns a 502 while your server is running, start the server on `127.0.0.1`, such as `vite --host 127.0.0.1`. Vite also answers 403 to hostnames it doesn't know, so add the Project's hostname to its `server.allowedHosts`, such as `allowedHosts: ['api.acme.test']`.

`proxy` accepts integer ports from 1 through 65535. PV reserves its own port assignments and Gateway ports 80 and 443. Remove `php` and `root` from a served proxy Project. Set `serve: false` to use resources and environment settings without a Gateway route.

## Project Config: `pv.yml`

PV reads Project config from `pv.yml` or `pv.yaml` in the Project root. If both files exist, PV reports a config conflict.

Example:

```yaml
php: "8.5"
root: public
env:
  APP_URL: "${url}"
mysql:
  version: "8.4"
  allocations:
    app:
      env:
        DB_CONNECTION: mysql
        DB_HOST: "${host}"
        DB_PORT: "${port}"
        DB_DATABASE: "${database}"
        DB_USERNAME: "${username}"
        DB_PASSWORD: "${password}"
redis:
  version: "8.8"
  allocations:
    cache:
      env:
        REDIS_HOST: "${host}"
        REDIS_PORT: "${port}"
        REDIS_PREFIX: "${prefix}"
```

Project config accepts YAML anchors, aliases, and merge keys as YAML syntax. PV resolves them before validating keys and values. Unknown keys that remain after YAML resolution fail validation.

In root `env:`, `${url}` is the primary Project URL. In resource or allocation `env:`, `${url}` is that resource or allocation's URL where its placeholder contract supports it.

### PHP Extensions

The `php` key may be a scalar version or an object:

```yaml
php:
  version: 8.4
  extensions:
    - redis
    - xdebug
```

If `version` is omitted, PV uses the configured default PHP track:

```yaml
php:
  extensions:
    - xdebug
```

For a Project served by a PHP worker, PV loads an optional extension only if both installed builds for the selected track provide it. With `serve: false`, PV checks the standalone PHP build alone. PV ignores unavailable extensions and reports them in `pv list` and `pv status`. When an artifact update makes an extension available in the required builds, PV loads it on the next reconciliation.

Preview rendered environment values without editing `.env`:

```shell
pv project:env
pv project:env acme.test --json
```

`pv project:env` prints generated secrets because it is the explicit Project environment command.

#### SQL Server on macOS

For SQL Server connections, install the `msodbcsql18` formula using Homebrew's standard prefix for your Mac's architecture. PV's PHP looks for the driver's unixODBC registration in Homebrew's default configuration directory, `/opt/homebrew/etc` on Apple Silicon. You manage the driver installation separately from PV. [Microsoft's ODBC Driver 18 installation instructions](https://learn.microsoft.com/en-us/sql/connect/odbc/linux-mac/install-microsoft-odbc-driver-sql-server-macos)

Request the bundled PHP extensions in `pv.yml`:

```yaml
php:
  extensions:
    - sqlsrv
    - pdo_sqlsrv
```

Run `pv php:update` to update PHP and FrankenPHP together.

In Laravel's `config/database.php`, use the `sqlsrv` driver and set `host` and `port` separately, for example `127.0.0.1` and `1433`. The connector uses SQL Server's `host,port` format in the PDO connection string. Set `encrypt` to `'yes'`. For a local server with a self-signed certificate, set `trust_server_certificate` to `'yes'`. Use `'no'` or omit it for a server with a trusted certificate. [Laravel's SQL Server connector](https://github.com/laravel/framework/blob/13.x/src/Illuminate/Database/Connectors/SqlServerConnector.php)

On Linux, PV warns that these extensions are unavailable when a Project requests them.

## Managed Resources

PV manages runtime artifacts as desired state. Install, update, list, and uninstall commands are available per resource:

```shell
pv php:install 8.5
pv mysql:install 8.4
pv postgres:list --json
pv redis:update
pv mailpit:open
pv rustfs:open
```

Aliases are available for common resource names:

- `pg:*` aliases `postgres:*`.
- `mail:*` aliases `mailpit:*`.
- `s3:*` aliases `rustfs:*`.

Resource uninstall preserves data by default. Use `--prune` to delete resource data and `--force` to bypass active-use guards and the prune confirmation. If linked Projects still use the track, `--prune` always asks first and names them:

```shell
pv mysql:uninstall 8.4 --prune --force
```

If a Project still declares a forced-uninstalled track, reconciliation fails until you remove that declaration or explicitly reinstall the track.

### Restart a running track

Use the command for the service and track you want to restart.

```shell
pv postgres:restart 18
pv mysql:restart 8.4
pv redis:restart 8.8
pv mailpit:restart 1
pv rustfs:restart 1
pv php:restart 8.4
```

A backing service restart briefly disconnects every Project and worktree using its track. If PV stops or removes that track while the job is queued, it skips the restart.

PHP restarts each running FrankenPHP worker on the selected track. Requests to Projects on that track may briefly receive a 502 Bad Gateway while their workers restart. PHP restart requires an installed PHP and FrankenPHP pair and running workers. If the pair is removed or marked for removal while the job is queued, PV skips the restart. If a worker has an unapplied configuration change, PV refuses the restart and directs you to `pv status`.

Edit `~/.pv/resources/php/<track>/etc/php.ini` or add an `.ini` file in the track's `etc/conf.d/` directory. Run `pv php:restart <track>` to apply those edits to running workers. Standalone PHP and Composer pick them up on their next invocation.

### Mail by Project

Projects on the same Mailpit track share one inbox. To tell their mail apart, map the SMTP username and password in `pv.yml`:

```yaml
mailpit:
  env:
    MAIL_MAILER: smtp
    MAIL_HOST: "${smtp_host}"
    MAIL_PORT: "${smtp_port}"
    MAIL_USERNAME: "${smtp_username}"
    MAIL_PASSWORD: "${smtp_password}"
```

`${smtp_username}` is the Project's slug, and Mailpit tags each message with it. Every worktree has its own slug, so it gets its own tag. The password is a dummy value because Mailpit accepts any. `pv init` writes these mappings when it configures Mailpit.

Run `pv mail:open` inside the Project or worktree to see the mail with its tag. Anywhere else, it opens the shared inbox. Don't add text around `${smtp_username}`, such as a prefix. The tag would no longer match the slug, and the filtered inbox would look empty until you clear the search.

Tags help you find mail; they don't keep Projects apart. Clear Mailpit's search to see everything, including mail sent before you added the mappings. Mailpit also tags mail by plus-address, so `reader+acme@example.test` gets the `acme` tag. It keeps mail after you unlink a Project, so a later Project with the same slug sees that mail too.

Projects that don't send a username keep working without changes. Their mail arrives untagged, and `pv mail:open` shows them the shared inbox. If an app already sends its own SMTP username, Mailpit accepts it and uses it as the tag.

### PostgreSQL settings

PV starts each PostgreSQL track with `max_connections = 300`, `max_locks_per_transaction = 2048`, `wal_buffers = 16MB`, `synchronous_commit = off`, UTC as `timezone` and `log_timezone`, and `default_text_search_config = 'pg_catalog.english'`. With `synchronous_commit = off`, a crash can lose the last fraction of a second of commits; add `synchronous_commit = on` if you need every commit on disk. These defaults also apply to existing tracks on their next restart. If a Project stores search vectors built without naming a configuration, add `default_text_search_config = 'pg_catalog.simple'` before restarting so its queries keep matching them. Settings you add override these defaults.

New clusters use UTF-8. A cluster created by an older PV can be `SQL_ASCII`; to switch it, back up what you need, stop using the track in linked Projects, run `pv postgres:uninstall 18 --prune`, wait for the deletion to finish, then run `pv postgres:install 18`.

Edit `~/.pv/resources/postgres/18/etc/postgresql.conf` to change settings shared by every Project using PostgreSQL 18. For example, increase the lock table capacity for parallel test runs by adding:

```conf
max_locks_per_transaction = 8192
```

Save the file, then run `pv postgres:restart 18`. PV checks the settings while the server is still serving and reports PostgreSQL's diagnostic if the check fails. A successful check is followed by a restart that disconnects every Project and worktree using that version. The check reads the settings without starting PostgreSQL, so a setting that fails only at startup, such as a `shared_preload_libraries` entry for a library that isn't installed, stops the new server from starting. The error then names the file and the track log, and PV keeps retrying until you fix or remove the setting. If the track is stopped, PostgreSQL reads the saved settings the next time PV starts it.

If PV cannot check for `ALTER SYSTEM` overrides, the restart continues and you can see the warning in `pv jobs` after a successful restart.

After PostgreSQL is ready, PV warns about any settings it did not apply from your configuration or its included files, and saves those warnings in `pv jobs`.

PV pins `data_directory`, `hba_file`, `ident_file`, `listen_addresses`, `port`, `unix_socket_directories`, and `dynamic_library_path` for each track. PV also pins `logging_collector = off` and `log_destination = stderr` so PostgreSQL diagnostics reach the track log.

### PostgreSQL Extensions

Both PostgreSQL tracks, 17 and 18, bundle pgvector. Run `CREATE EXTENSION vector;` in each database that uses it. After updating to an artifact with a newer pgvector version, run `ALTER EXTENSION vector UPDATE;` in each database where it is enabled.

## Update

Preview app, privileged-helper, and installed Managed Resource updates:

```shell
pv update --check
pv update --check --json
```

`pv update --check` requires the PV daemon. If the daemon is unavailable, run `pv daemon:restart` or rerun `pv setup`.

Apply updates:

```shell
pv update
```

The app, helper and installed resources follow one channel for the machine.
Choose `pv update --channel beta` to try a candidate or `pv update --channel stable`
to switch back. A newer installed build stays in place until the selected
channel catches up. `pv update --check` reports availability without changing
channels.

An app update replaces the registered helper only when it needs to change.
After the app starts successfully, PV updates installed resource tracks. Changing
a default in a release does not install an additional track on an existing machine.

After an app rollback, the new helper stays installed. If your channel still
offers the upgrade, run `pv update` again to finish it. To restore the helper
bundled with the active app, run `pv setup`.

## Diagnostics

Use these commands to inspect PV state:

```shell
pv status
pv status --json
pv doctor
pv logs --all
pv jobs --json
```

The **Worktree discovery** diagnostics identify skipped Git registrations and
sources whose registration directory cannot be read. Skipped registrations
warn and pause cleanup for their source. An unreadable registration directory
makes both `pv status` and `pv doctor` exit 1.

If a worktree's checkout still exists, even at its original path, repair its
registration first. Run this from the source repository's main checkout with
the worktree checkout's current path.

```shell
git worktree repair '/path/to/checkout'
```

For deliberately deleted checkouts, preview the registrations Git would prune.

```shell
git -C '/path/to/source' worktree prune --dry-run --verbose
```

Git can list a surviving checkout if its registration's `gitdir` is missing or
incomplete. Prune only after confirming that every listed checkout was
deliberately deleted. Once PV confirms a discovered Project's registration is
gone, it keeps that Project's data for 5 minutes. Then it deletes the PV-owned
databases and their numbered parallel-test copies, Redis keys, and RustFS
buckets and their contents. `pv status` shows what is waiting and when it goes.

If you delete a worktree's folder without telling Git, PV treats the worktree as
removed after 15 minutes, but not while its drive is unplugged. `pv status` shows
when. To keep it anyway, run `git worktree lock '/path/to/checkout'`. If the
folder comes back later, PV links it again and gives back the data it hasn't
deleted yet.

```shell
pv cleanup:delay        # show the period
pv cleanup:delay 7d     # set it: 30m, 12h, 7d, 0 to delete at once, or never
pv cleanup:run          # delete everything that is waiting now
```

Targeted commands are also available for specific system integrations:

```shell
pv daemon:restart
pv dns:status
pv ca:status
```

## Coding Agent Sandboxes

Some coding agents run commands in a sandbox that allows writes only inside the workspace: Codex by default, and Claude Code and Cursor when their sandbox is on. Once PV is set up, PV's `php` and `composer` shims, `pv list`, `pv project:env`, `pv status`, `pv doctor` and `pv jobs` work there without extra settings, because they only read PV state. If PV must first create or update that state, as right after an update installs a new version, they say so; run `pv list` once outside the sandbox.

After changing a Project's PHP extensions, `php` and `composer` work in the sandbox once PV has applied the change. `pv jobs` shows when that Project's reconciliation has finished; `pv status` reports it only if it failed. Running `php` once outside the sandbox also prepares the extension configuration for both shims.

Commands that change PV state, such as `pv link` or `pv php:use`, write under `~/.pv` and reach the daemon through `~/.pv/run/pv.sock`. Run them outside the sandbox, or allow both in the agent's settings:

| Agent | Allow writes to `~/.pv` | Allow the daemon socket |
| --- | --- | --- |
| [Codex](https://learn.chatgpt.com/docs/agent-approvals-security) | `sandbox_workspace_write.writable_roots` | Its Unix socket allowlist |
| [Claude Code](https://code.claude.com/docs/en/sandboxing) | `sandbox.filesystem.allowWrite` | `sandbox.network.allowUnixSockets` |
| [Cursor](https://cursor.com/docs/reference/sandbox) | `additionalReadwritePaths` in `sandbox.json` | Not documented |

When a sandbox refuses the daemon socket, `pv status` reports the socket as `denied` and the daemon as `unknown` instead of down.

Sandboxes also block requests to `https://<project>.test`, because the hostname resolves to your own machine. Claude Code's sandbox answers them with a `403` unless `sandbox.network.allowedDomains` lists both the hostname and `127.0.0.1` with the port, such as `"acme.test:443"` and `"127.0.0.1:443"`.

## Uninstall

Safe uninstall preserves user data:

```shell
pv uninstall
```

By default, PV removes the daemon registration, DNS resolver config, local CA trust, registered root helper, PV app binaries, installed Managed Resource binaries, shims, runtime metadata, sockets, generated config, and download cache. macOS may request administrator authentication to remove the helper. PV preserves logs, `pv.db`, certificates, Composer home/cache, Managed Resource data and settings, and Project `.env` blocks. If you install PV again, `pv setup` downloads the same services and they use the data that was kept.

Remove all PV-owned state:

```shell
pv uninstall --prune --force
```

`--prune` requires confirmation unless `--force` is provided.

Before removing anything, PV stops the Gateway, PHP workers, and databases and other services. If PV cannot confirm that one of them stopped, uninstall stops before removing anything. Services it already stopped stay stopped, and PV starts again at your next login. `--force` only skips the confirmation prompt; it does not skip this check. Do what the error says, then run `pv uninstall` again.
