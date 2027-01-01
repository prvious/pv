# PV

PV has laravel style commands where commmands under the same category/famility are prefixed with the namespace. eg: 'pv php:update'

`pv` is a Laravel-first local desired-state control plane (More framework support to come later when laravel is stable).

`pv` gets you a complete local PHP environment in one shot:

- Caddy — the standalone Gateway for `.test` routing and TLS
- FrankenPHP — the Project-serving PHP worker runtime, managed per PHP track
- PHP — managed per-version, no homebrew/apt needed
- Mysql, Postgresql, Redis, Composer, Mailpit, Rustfs all Ready to go

Per-project versions are supported too — add a pv.yml file with php: "8.4" in your project root. Multiple PHP versions run simultaneously, with Projects routed through workers grouped by PHP runtime identity.

## High-Level Features

- Control-plane foundation.
- Machine-owned store(Sqlite), filesystem layout, and migration guardrails.
- Daemon and resource-agnostic supervisor.
- Managed resources: Caddy, Mailpit, Postgres, MySQL, Redis, RustFS, and more to come...
- Standalone Caddy Gateway .test HTTPS routing and `pv open`.
- Status UX across desired and observed state.

## Platform Scope

PV v1 targets macOS 14 and newer and Linux only. Windows builds are out of scope. Stabilizing the macOS application remains the immediate product priority.

The published beta test covers Apple Silicon and Intel macOS, plus these Linux distribution/CPU pairs.

| Linux distribution | CPUs |
| --- | --- |
| Ubuntu 22.04 | amd64, arm64 |
| Ubuntu 24.04 | amd64, arm64 |
| Ubuntu 26.04 | amd64, arm64 |
| Debian 12 | amd64, arm64 |
| Debian 13 | amd64, arm64 |
| Fedora 43 | amd64, arm64 |
| Fedora 44 | amd64, arm64 |

PV does not check which distribution it runs on. Any host that meets the
requirements below can install it, so users on other distributions can try it.

Linux requires glibc 2.35 or newer, systemd with a reachable per-user manager,
systemd-resolved, sudo and NSS certutil. Setup reports missing prerequisites
with repair guidance; PV does not install system packages. musl, non-systemd
hosts, WSL and containers as installed PV hosts are unsupported.

macOS 13 may continue to run PV when the application and Managed Resource binaries remain compatible, but it is untested and unsupported. Dropping support does not by itself require raising binary deployment targets or republishing otherwise compatible Managed Resource artifacts. Before PV deliberately ships an application binary that cannot run on macOS 13, the application update manifest and updater must prevent an incompatible update from being activated there.

The full macOS CI quality and behavior suite covers the available hosted macOS major versions and both supported architectures across a representative matrix rather than every version/architecture combination. The matrix is macOS 15 on Apple Silicon and Intel, macOS 26 on Apple Silicon, and macOS 27 on Apple Silicon. Every push to `main` runs the full matrix; pull requests run only the oldest and newest hosted lanes, macOS 15 on Apple Silicon and macOS 27, so a failure in another lane shows up after merge. macOS 14 remains supported, but is no longer exercised by hosted CI after GitHub retires its macOS 14 images on November 2, 2026. This coverage gap does not raise PV or Managed Resource binary deployment targets. Every use of an undocumented or private macOS interface fails closed: a result that cannot prove it saw other processes is an error, never an empty success. Acceptance tests for OS behavior PV relies on, such as bind conflict rules and process identity, observe a separate process and run in every matrix lane. Behavior that depends on root is tested as root. New supported macOS major versions must be added to the matrix before PV relies on behavior there.

Tolerant PV releases log and skip entries with unfamiliar Managed Resources, platforms, or values so other entries remain usable. Before publishing any of these additions, update every machine to a tolerant PV release because earlier readers can reject the entire manifest.

The design may use macOS-specific primitives where they materially improve the v1 experience, including launch agents for daemon startup and the macOS System keychain for local CA trust.

PV uses a host platform boundary in the Rust workspace. Application crates such as `cli`, `daemon`, `state`, `config`, and `resources` should not depend directly on macOS implementation APIs. The concrete host implementations are macOS and Linux. App-facing code calls the `platform` crate for host integration concerns. Composite setup and uninstall commands check every required host integration before accessing PV paths or changing installation state.

## Implementation Language

PV's CLI and daemon are implemented in Rust. Rust owns the local control plane, desired/observed state access, daemon socket protocol, internal DNS resolver, reconciliation, process supervision, config generation, and command UX.

PV ships as one Rust binary. The same `pv` executable handles user-facing CLI commands and daemon mode for the LaunchAgent.

The LaunchAgent runs the same binary through a hidden internal entrypoint, `pv daemon:run`. Public daemon lifecycle commands remain `pv daemon:enable`, `pv daemon:disable`, and `pv daemon:restart`. `pv daemon:run` is hidden from normal help output.

Hidden internal commands may still appear in generated shell completions when `clap` exposes hidden subcommands there. PV should prefer keeping command routing simple and centralized over adding custom completion filtering solely to hide internal commands from completions.

PV uses Tokio as its Rust async runtime for the daemon, Unix socket server, internal DNS resolver, child-process supervision, concurrent downloads, timers, and file watching.

PV uses `clap` for Rust CLI parsing, including nested command namespaces, aliases, validation, help output, and shell completions.

PV supports generated shell completions in v1 through `pv completions <shell>`. Supported completion shells match `pv env`: `zsh`, `bash`, and `fish`. PV does not auto-install completions in v1.

`pv completions <shell>` rejects unsupported shell names with a clear error.

PV's public CLI uses literal colon command names, such as `pv php:install`, matching Laravel-style command namespaces. Internal `clap` modeling can use whatever structure is simplest as long as the public command shape remains colon-based.

PV v1 does not support space-separated command aliases such as `pv php install`.

Current command help is generated by `clap`. Public commands accept `--help`, include the global `--no-color` flag in help, and show supported command-specific flags. Hidden internal commands such as `daemon:run` stay out of normal top-level help.

PV respects the `NO_COLOR` environment variable and supports a global `--no-color` flag for deterministic plain output across commands.

PV uses `rusqlite` for SQLite access to `pv.db`. Database work is local and transactional, so synchronous queries are acceptable; daemon paths can use `spawn_blocking` when needed to avoid blocking Tokio runtime tasks.

PV embeds SQLite migrations into the Rust binary and runs them automatically before writing `pv.db`. Commands that only read state may open it read-only instead (see Filesystem Layout). Migrations run transactionally and are tracked in a machine-owned migrations table.

PV database migrations must remain backward-compatible with the immediately previous PV application version so self-update rollback can safely restore the previous binary without restoring `pv.db`. Destructive or incompatible schema cleanup should be delayed until a later release after the previous binary no longer needs to read the old shape.

Before applying migrations, PV creates a timestamped `pv.db` backup such as `~/.pv/pv.db.20260522-143012.bak`. PV keeps migration backup retention simple, such as the last 5 backups.

If a `pv.db` migration fails, PV refuses to run commands that depend on `pv.db`, reports a clear migration error, and points to logs. PV does not continue against partially migrated state.

PV does not automatically roll back from migration backups. Transactional migrations should leave the database unchanged on failure; backups exist for manual recovery and diagnostics.

Managed Resources remain external binaries/artifacts managed by PV rather than Rust code embedded into the PV binary.

Initial PV distribution is a standalone install script/direct binary download. Homebrew support can be added after the release flow stabilizes. A signed `.pkg` is deferred unless macOS trust/onboarding requires it.

The install script downloads the PV application and its separate privileged helper artifact, verifies each against its published SHA-256 checksum, and installs both plus the required adjacent `pv-helper.json` release metadata into the user-owned release directory. Setup and update require that metadata rather than relying on a checksum compiled into the application. If either verification fails, installation deletes the bad download and stops before editing shell profiles or running setup. Dogfood helper artifacts use ad-hoc code signing; Developer ID signing, notarization, and a signed package are deferred until public release. No correctness path may depend on the signing identity of PV or of any ancestor process.

Linux app and helper binaries are built on native runners inside the same digest-pinned Ubuntu 22.04 builder used for resource recipes and are not signed. Helper reuse is scoped to the selected platform and helper version, so a first Linux release builds its own helper even when macOS already publishes that version. Every PV app release builds the same version for all targets in `release/targets.json`. A full resource build uses the same native runners, builds each recipe track on its supported targets, and packages portable Composer once.

The installer at `https://blob.pv.prvious.dev/install` defaults to stable. Use `--channel beta` to install the beta and pass that choice to setup. With `--no-setup`, the installer only stages the selected binaries and activates the app. Save the choice later with `pv setup --channel beta`. An unpublished channel fails before any download. Installing an older app over a newer active release is refused.

Pushing a plain `v<workspace-version>` tag builds one release for every configured target. Removing a previously published target requires explicit approval in the checked-in release settings. All app and helper changes go through a new app version. An unchanged helper retains its original bytes on the same platform. The publisher saves each beta manifest under the SHA-256 of its exact bytes and embeds both available channels’ verified download information in the installer. It never advances stable.

PV defaults to `stable`. `pv setup --channel beta` and `pv update --channel beta` opt the machine into beta. `pv update --channel stable` switches it back. The CLI and daemon read the same saved setting, even when changing channels leaves the running app in place. `pv update --check` never changes channels.

PV app workspace packages share the root `[workspace.package].version`; the privileged helper keeps its independent identity. App release preparation changes that shared version and the corresponding lockfile entries. On every target, the release job runs the built app and checks its helper before publishing to beta. The publisher verifies the public manifest and installer byte for byte. One acceptance run tests those downloads on all supported platforms before stable promotion.

The owner approves stable promotion of a specific saved beta candidate. Promotion verifies the SHA-256 of the saved manifest against the digest from the beta test. App and resource candidates advance independently. Promotion changes only the channel in the tested metadata. It never rebuilds or copies binaries. To recover from a bad release, promote an earlier valid candidate. Installed copies keep newer versions.

A stable app must cover every supported target and work with the published stable catalog. Promote resources first on the initial release. The catalog must offer a working default for every resource on every supported target, including a matching PHP and FrankenPHP pair, for the app that will be on stable. The same requirement applies to rollbacks. A candidate that still offers a build withdrawn on `main` must be refreshed and tested again.

By default, the install script installs `pv` and `pv-helper` under `~/.pv/bin/releases/<version>/`, creates or updates the active `~/.pv/bin/pv` symlink, asks once through the controlling terminal for consent to run setup, and then invokes `pv setup --yes`. That accepted installer confirmation covers PV's shell-profile, privileged-helper, and Managed Resource setup changes but does not bypass macOS authentication. `--yes` skips the installer confirmation for automation. `--non-interactive` implies PV confirmations are accepted, disables all prompts, and fails if input, helper lifecycle authentication, or shell profile confirmation is required. A `--no-setup` flag installs both user-owned release binaries without registering the root helper. A `--no-path` flag is forwarded to setup and skips automatic shell profile edits.

`pv setup`, including when invoked by the installer, may create or repair PV shell integration in the user's shell profile with a clearly delimited PV-managed shell block. Shell profile edits must be idempotent and backed up first. If shell detection fails, setup prints manual shell integration instructions instead of editing profile files.

When automatic setup is enabled, the installer invokes setup through the absolute `~/.pv/bin/pv` path in the current process. The installer does not implement a second shell-profile editing path.

Setup reports shell-profile failures directly and provides manual integration guidance when shell detection cannot choose a supported profile.

If shell detection finds an unsupported shell, setup skips shell profile edits, prints manual shell integration instructions, and continues. Unsupported shell integration does not block DNS, ports, CA trust, daemon registration, or Managed Resource installation.

Setup detects the user's shell from `$SHELL`. If `$SHELL` is missing or unsupported, setup skips profile edits and prints manual shell integration instructions.

Shell profile backups created by setup append a timestamp and `.pv.bak`, such as `~/.zprofile.20260522-143012.pv.bak`.

Setup edits only the detected shell's profile file for PATH setup. macOS uses `~/.zprofile` for zsh and `~/.bash_profile` for bash; Linux uses the interactive `~/.zshrc` and `~/.bashrc` files. Both use `~/.config/fish/config.fish` for fish. Setup and uninstall select the file from the platform reported through the CLI environment. They do not edit multiple shell profile files at once.

If the detected shell profile file does not exist, setup may create it with only the `PV ENV` block after confirmation. No backup is needed when creating a new file, but the action is reported.

Unless you pass `--no-path`, setup writes the global exports printed by `pv env` to private files under `~/.pv/bin` for Bash and zsh, and for fish. Once setup installs or repairs the managed block, new shells read the matching file directly. Older blocks keep calling `pv env` until repaired. If the file is missing, unreadable or a symlink, the managed block calls `~/.pv/bin/pv env` with the profile's explicit shell instead. This works before PV is on PATH.

The `PV ENV` delimiters identify the managed block in the profile. App updates refresh the exports without editing the profile. An interrupted update or a rollback must leave new shells using the active release's settings.

`pv setup` may repair a stale PV-managed `PV ENV` shell profile block, but only after confirmation because shell profiles are user-owned. `pv setup --yes` consents to this repair without prompting. `pv setup --non-interactive` fails instead of prompting for confirmation, shell profile repair, or privileged-helper lifecycle authentication. `pv setup --no-path` disables shell profile edits, including stale `PV ENV` block repair, but still prints manual shell integration instructions. When repairing the `PV ENV` block, PV replaces the block wholesale and does not preserve user edits inside it.

Setup does not try to source the updated shell profile into the current parent shell. After editing, it tells the user to open a new terminal or run the shown `pv env` command for the current session.

If binary installation succeeds but automatic setup fails, the install script keeps the binary installed, reports the setup failure clearly, and tells the user to rerun `pv setup` after fixing the issue.

## Hostname Resolution

PV v1 uses an internal lightweight DNS resolver for `.test` hostname resolution instead of managing `dnsmasq`, CoreDNS, or per-Project `/etc/hosts` entries.

The DNS resolver runs inside the PV daemon process as a dedicated internal task/thread, not as a separate child process or Managed Resource.

macOS is configured once to send `.test` lookups to PV's resolver. The resolver is managed by the PV daemon/supervisor and is part of whole-system PV status.

PV configures macOS with `/etc/resolver/test`, pointing `.test` lookups at PV's internal resolver. Creating or removing this file requires admin privileges, but the resolver itself listens on high loopback ports so the PV daemon does not need to run as root. PV prefers DNS port `15353`. If that port is occupied by another process, PV chooses an available high port, stores it in `pv.db`, and writes that port into `/etc/resolver/test`.

If `/etc/resolver/test` already exists and is not PV-owned, `pv setup` fails safely, report the resolver conflict, and print manual repair instructions instead of overwriting it.

PV marks `/etc/resolver/test` with a clear ownership comment such as `# Managed by PV`. PV only repairs or removes the resolver file when the ownership marker is present.

On Linux, PV owns `pv-dns.service` and the dummy link `pv0`, marked `Managed by PV`, and routes `~test` through systemd-resolved to PV's high DNS port. PV checks the unit marker, loaded fragment and link ownership before mutations, as macOS checks its resolver file's marker, and refuses another link that claims the `test` domain itself, as macOS refuses a foreign `/etc/resolver/test`. Subdomains such as `corp.test` on other links don't conflict. Removal preserves foreign configuration and keeps the DNS port reserved until full uninstall. Linux listens on `127.0.0.2` because systemd-resolved gives an address-less `pv0` no DNS scope and `127.0.0.1` belongs to `lo`.

The internal DNS resolver supports both UDP and TCP DNS on the chosen DNS port.

The resolver answers all `.test` hostnames with the IPv4 loopback record `127.0.0.1`. AAAA queries return NODATA. The Gateway decides whether a hostname maps to a linked Project.

PV v1 serves `.test` over IPv4 loopback only; the Gateway and Project-serving workers use `127.0.0.1`. IPv6 is tracked in #457.

For `.test` queries, the resolver answers A records as the only address type. Other record types return NODATA/NOERROR with the `test.` zone SOA in the authority section, so clients can cache the negative answer for 5 seconds. An SOA query for the zone apex `test.` returns that same SOA as an answer. The resolver does not proxy DNS queries upstream.

DNS responses use a low TTL of 5 seconds.

## Low Ports

The Gateway serves loopback ports `80` and `443` itself, from two listening sockets the daemon gets from the system and hands to Caddy (ADR 0015).

On macOS, the daemon's LaunchAgent declares two launchd sockets, `GatewayHttp` on `127.0.0.1:80` and `GatewayHttps` on `127.0.0.1:443`. launchd opens them as root, and the daemon takes them over with `launch_activate_socket` when it starts. A daemon that launchd didn't start, such as `pv daemon:run` typed in a terminal, has no listeners; it never binds the ports itself.

On Linux, the helper writes `/etc/sysctl.d/99-pv-ports.conf`, marked `# Managed by PV`, with `net.ipv4.ip_unprivileged_port_start=80`, and applies it by writing `/proc/sys/net/ipv4/ip_unprivileged_port_start`. When the live value is already lower, as a rootless container setup may have set it, PV leaves it and writes that lower value into its file instead, because PV's file sorts last at boot. The daemon then binds `127.0.0.1:80` and `127.0.0.1:443` as the user the first time it starts the Gateway and keeps the sockets for the rest of its life. A daemon that adopted a running Gateway binds only when it next has to start one, after the old Gateway has stopped. `pv uninstall` deletes PV's file and, only when that file was there, no other sysctl file sets the key and the live value is still 80, sets it back to 1024. PV never touches another tool's sysctl file. The setting lets any local program open ports 80–1023, which is acceptable on a single-user development machine.

The daemon accepts a listener only when its local address is exactly `127.0.0.1:80` or `127.0.0.1:443`. launchd hands over an unbound socket when it can't bind the address, and listening on one would bind it to a random port on every interface. On macOS the daemon puts each activated socket back into non-blocking mode: activation leaves it blocking, every copy shares that mode, and a Gateway that kept running through a daemon restart would otherwise sit in an `accept` that a reload can't interrupt, so its old config would answer one more connection. The daemon passes the two listeners to the Gateway's monitor, and only to it, as descriptors 3 (HTTP) and 4 (HTTPS); every descriptor the daemon holds is close-on-exec, so no other runtime inherits them. The Gateway's Caddyfile binds every site to `fd/3` or `fd/4` and serves HTTP/1.1 and HTTP/2 only, because HTTP/3 can't use an inherited listener. Caddy adds no HTTP-to-HTTPS redirect for inherited listeners, so a catch-all `http://` site redirects with a 308. The health route answers `pv-gateway-health-v2` on both listeners. The Gateway's environment carries `PV_GATEWAY_LISTENERS=fd:3,4`, so a Gateway started without inherited listeners fails the metadata match and is replaced instead of reloaded.

When the daemon has no valid listeners, it doesn't start the Gateway. It records the Gateway as failed with one message that names the port that failed and the repair:

- `Port 80 is in use by another program; free it, then run `pv daemon:restart`.` (or port 443, or both ports)
- `PV's daemon was not started by launchd; run `pv daemon:enable`.`
- `PV's LaunchAgent predates port sockets; run `pv daemon:restart`.`
- `Ports 80 and 443 are not available to PV; run `pv setup`.` (Linux, when the kernel setting isn't applied)

Projects, workers and Managed Resources keep working. On Linux the health tick retries the bind. On macOS, launchd opens the sockets again only when the LaunchAgent is registered again, which `pv daemon:restart` and every app update do. Before registering it again, PV stops the Gateway, because a running Gateway keeps launchd's old sockets and launchd couldn't open new ones. The new daemon starts the Gateway again, so `.test` is down for a few seconds while workers and Managed Resources keep running.

Before setup registers the daemon for the first time, or replaces a LaunchAgent without sockets, it asks the helper whether ports 80 and 443 are free and fails, naming the programs that hold them. Once the registration is current, or a stale LaunchAgent already declares the sockets, PV's own Gateway may hold the ports, so setup skips the check; a real conflict shows up as the Gateway failure, and `pv doctor` then names the programs holding the ports. On Linux, setup then applies the kernel setting unless it is current, and fails, naming the other files, when another sysctl file still overrides it.

PV v1 does not expose Projects on the LAN or through tunnels. LAN access or tunnel integrations such as Cloudflare Tunnels may be considered later.

The privileged helper reports whether loopback ports `80` and `443` are free with a root bind probe on `127.0.0.1` and `0.0.0.0` that ignores closing connections. On macOS, `lsof` supplies listener names and pids as diagnostic information only: its wildcard address does not distinguish an IPv6-only listener from a dual-stack listener, so it cannot prove which process caused an IPv4 bind failure. On Linux, PV matches listening TCP socket inodes from `/proc/net/tcp` and `/proc/net/tcp6` to process file descriptors and names through `procfs`. Exited or inaccessible processes may leave diagnostic owners unknown; other inspection errors are reported. Listener diagnostics never change the bind probe's availability decision, and PV reports at most eight owners per port.

A friendly browser page for unknown Project hostnames is useful, but is post-v1 polish rather than required v1 scope.

## Setup

Linux setup checks sudo, certutil, the user's systemd session and an active systemd-resolved before it changes anything. `pv doctor` warns when `/etc/resolv.conf` doesn't list `nameserver 127.0.0.53` first, because lookups would then bypass systemd-resolved.

`pv setup` performs PV's required macOS bootstrap steps:

- Create `/etc/resolver/test` so macOS sends `.test` lookups to PV's internal DNS resolver.
- Trust PV's local CA for browsers and managed PHP.
- Register the PV daemon as a per-user `launchd` LaunchAgent with `KeepAlive` so macOS starts it after login and can restart it after crashes.
- Start the PV daemon immediately after registration.
- Record desired state for the default Managed Resource versions, then request daemon reconciliation.

The default setup install set includes Caddy track `2` independently, the manifest default PHP/FrankenPHP pair, MySQL, PostgreSQL, Redis, Mailpit, and RustFS, plus Composer track `2`. Downloads should run in parallel where possible. `pv setup` does not install every track listed in the manifest.

Setup records a default Managed Resource only if PV has never recorded any track for that resource, so reinstalling respects earlier uninstalls and existing track choices.

For PHP tracks, setup/install installs both standalone PHP artifacts for CLI/PATH shims and FrankenPHP artifacts for Project-serving workers. Caddy is a separate core resource and is not part of a PHP track pair.

`pv php:install <track>` installs both standalone PHP and FrankenPHP artifacts for that PHP track.

Default Managed Resources installed by `pv setup` are not started until a linked Project needs them. The standalone Caddy Gateway and DNS resolver are core PV infrastructure and run even when no Project needs a backing Managed Resource.

Default tool/resource installation is owned by the daemon. `pv setup` records desired install state, starts the daemon, requests reconciliation, and waits for that reconciliation job to finish.

One-off CLI commands communicate with the daemon through a Unix domain socket at `~/.pv/run/pv.sock` using newline-delimited JSON messages. Each request is one JSON line and includes a daemon protocol version field. The immediate response is one JSON line. For long-running work, the daemon then emits best-effort NDJSON progress snapshots over the same connection. Event types include `job_started`, `progress`, `download_progress`, `log`, `job_completed`, and `job_failed`. `pv setup` listens to the progress stream, renders live progress on stderr only when stderr is a terminal (sparse phase lines on stderr otherwise), clears that progress before final command output, and exits when the reconciliation job completes or fails. Live phase progress is published before the corresponding work begins; completion still records timing and outcome, and explicitly skipped phases remain visible.

If the CLI and daemon protocol versions are incompatible, commands print a clear repair command such as `pv daemon:restart` rather than automatically restarting the daemon. `pv update` may handle daemon restart explicitly as part of the update flow. The daemon answers Health probes across protocol versions so an older PV can hand over to a newer one.

The daemon rejects unrecognized or malformed requests with an immediate error response and leaves no job record.

After completing system setup, `pv setup` reconciles already-linked Projects so Projects linked before setup can become reachable.

Default tool/resource installation allows partial success. The daemon installs what it can, records and reports failures, causes `pv setup` to exit non-zero if any default install failed, and keeps setup safe to rerun to repair missing pieces.

Setup may require an admin prompt for system-owned configuration, but the PV daemon runs as the logged-in user and should not need to run as root.

`pv setup` is idempotent and repair-oriented. It verifies resolver configuration, CA trust, and LaunchAgent registration, fixes anything missing or stale, and prints what changed.

`pv setup` creates the required base directory structure under `~/.pv`, including `bin/`, `run/`, `logs/`, `downloads/`, `config/`, `certificates/`, `composer/`, and `resources/`, with correct permissions before starting the daemon or installing Managed Resources.

`pv setup` may edit the user's shell profile only for the PV-managed `PV ENV` shell integration block. `--yes` accepts the PV-owned edit, `--non-interactive` fails if an edit would be required, and `--no-path` skips shell profile integration. Setup does not silently modify shell profiles.

After successful setup, PV prints concise shell integration next steps for `pv env`, using the detected shell where possible, plus optional shell completion generation instructions such as `pv completions zsh`. PV does not auto-install shell completions.

`pv setup` fails fast when required system integration steps fail, such as resolver configuration, CA trust, or LaunchAgent registration. Completed prior steps remain in place, and rerunning setup repairs drift or missing pieces.

## Daemon Lifecycle

PV registers its daemon as a per-user macOS LaunchAgent with `KeepAlive`.

PV uses a predictable LaunchAgent label, such as `com.prvious.pv.daemon`, and generated LaunchAgent metadata so `pv daemon:*`, `pv setup`, and `pv uninstall` only manage PV-owned daemon registration.

PV installs the LaunchAgent plist at `~/Library/LaunchAgents/com.prvious.pv.daemon.plist`.

The LaunchAgent plist sets `StandardOutPath` and `StandardErrorPath` to PV-owned files under `~/.pv/logs/`, such as `launchd.out.log` and `launchd.err.log`, so daemon startup failures are diagnosable before structured daemon logging starts.

The LaunchAgent plist sets `ProcessType` to `Interactive`, because launchd otherwise limits the daemon's CPU and disk use and every runtime the daemon starts inherits those limits. PV replaces a LaunchAgent without it as stale, and runtimes that are already running pick the change up at their next start, because PV does not restart them for it.

On Linux, `pv-daemon.service` lives at `~/.config/systemd/user/pv-daemon.service`. PV ignores a shell profile's `XDG_CONFIG_HOME`, because systemd's user manager never sees it. The unit starts with `default.target`, restarts after crashes, and uses `KillMode=process` so monitors survive daemon restarts; PV does not enable linger. PV manages it through the user's session bus, checks the selected fragment's PV marker, and waits for the exact systemd job result within 10 seconds for stop or 15 seconds for restart.

If a LaunchAgent with PV's expected label already exists but is not PV-owned, `pv daemon:enable` and `pv setup` fail safely and report the conflict instead of overwriting it.

The daemon runs as the logged-in user, owns reconciliation, and manages PV child processes. macOS starts it after login and restarts it after crashes.

The daemon restarts crashed desired child processes through reconciliation. Commands and file watchers request reconciliation, and the daemon also runs a lightweight periodic health tick every 30 seconds to detect drift. The first tick waits the full interval so startup reconciliation remains the only startup pass. A crash doesn't wait for the tick: the runtime's monitor tells the daemon, which runs the tick's scan at once. The restart delays below still apply. If the report is lost, the next tick finds the crash. The scanner opens `pv.db` read-only, derives desired runtime probes only from persisted Project, runtime, and port state, and never invokes runtime planning, assigns ports, refreshes manifests, or writes observed state. It probes at most 4 runtimes concurrently and enqueues targeted reconciliation when it finds something wrong rather than running full system reconciliation every time.

Only a crash is reported. A runtime that exits with code 0 or by SIGTERM without PV asking was stopped by something else, such as a logout or shutdown, and starting it again at once could leave a new runtime running while the computer goes down. The next scan starts it again if it is still wanted. That is the next tick, unless another runtime crashes or is due for a retry before it.

Readiness probe failures and bounded probe timeouts retain their error details in the existing structured runtime-health diagnostics. The scanner does not write those diagnostics to `pv.db`.

If a PV-managed child process crashes repeatedly, the daemon applies restart backoff instead of restarting it forever in a tight loop. If the process keeps crashing, PV marks the affected runtime as failed or degraded in observed state. The periodic health tick may retry later, and `pv restart` gives users an explicit manual recovery path.

Crash restart backoff retries a desired child process up to 3 times with increasing delays, such as 1 second, 5 seconds, and 15 seconds. After that, PV marks the process failed or degraded until a later health tick or explicit `pv restart` retries it.
A health-scan error preserves future recovery deadlines and delays overdue deadlines by 1 second when scheduling the next scan, without consuming a runtime-recovery attempt.
A runtime-recovery attempt is counted only after the existing reconciliation queue accepts a new job. Coalesced or rejected requests do not advance the backoff.

PV resets a child process crash counter after the process stays healthy for 60 seconds.

Crash-loop failures are scoped to the affected runtime. A failed Managed Resource track degrades only Projects that need that resource track. A failed PHP runtime worker affects only Projects on that PHP runtime identity. Gateway failure is system-wide because all Project routing depends on it.

A Project that failed is reconciled again once every Managed Resource it needs works, at the latest at the next periodic health tick, so it recovers without an edit or a command. PV does this once per failure: a Project that fails again while its resources work waits for a change.

Backing Managed Resource failures do not remove Project routes. PV keeps serving the web app in a degraded state when the Gateway and PHP runtime worker are healthy.

PV starts the Gateway, each Project-serving worker, and each Managed Resource track through its own monitor: a hidden `pv` process that starts the runtime, observes its exit without reaping it, and holds the exact exit status until the daemon releases the monitor. Monitors survive daemon restarts and never restart their runtimes; the daemon keeps readiness, reconciliation, and restart policy. Each monitor keeps its control socket and record under `~/.pv/run/m/<subject-hash>/`, beside a reservation lock. The record names the monitor and its runtime by process birth identity and kernel boot session. PV never kills a process based on PID alone.

Linux inspects processes through `procfs`, with birth tokens scoped to the kernel boot UUID. It preserves the kernel's executable path and argument boundaries and reports unreadable process state. A process group is gone only when no live members remain. Linux exit watches use pidfd and non-reaping `waitid`; callers retain the leader until cleanup is proven.

macOS and Linux share the Unix monitor, process-group stop policy, and daemon socket. macOS confirms a runtime's exec through kqueue; Linux confirms it when the runtime's command name replaces the gate's, so a runtime with the gate's name fails to start.

PV writes a small JSON runtime record under `~/.pv/run/` for each runtime with its binary path, arguments, config path, resource name, track, start time, monitor instance, and config proofs. The record supports ownership checks, config proofs, and diagnostics, while `pv.db` remains the source of truth. A runtime is PV's only while its monitor and runtime both still run with their recorded identities and the record names that monitor's instance. Config proofs outlive the runtime, so after a runtime dies PV can still tell whether it had applied its config or was marked for replacement.

PV writes runtime records atomically by writing temporary files and renaming them into place after the monitor confirms the runtime started. If PV cannot write the record, it stops the runtime.

PV uses resource-specific readiness checks after starting child processes instead of treating a running PID as ready. The Gateway is ready once it answers its health route over HTTP and HTTPS, with a certificate from PV's CA. PV asks a newly started Gateway to retry only when Caddy reports that obtaining its health certificate failed and the next scheduled attempt would leave too little time to finish issuance and verify HTTPS. A slow start or a TLS error alone never triggers a reload. Each PHP worker's root config includes a PV-owned site, `http://pv-worker.localhost:<port>`, whose `/__pv/health` route Caddy answers with `pv-worker-health-v1:<port>`. Worker readiness, the no-op fast path, and the health tick all request that route, so readiness proves the worker serves its current config on its port. Caddy answers it without running PHP, so it doesn't detect PHP that stopped behind a running worker. Other examples include the internal DNS resolver answering a `.test` query, MySQL/Postgres accepting connections, Redis responding to ping, and Mailpit/RustFS responding on their HTTP ports.

PV gives newly started Managed Resource tracks extra time for crash recovery. Checks of already running tracks use a shorter timeout. The Gateway and PHP workers get 60 seconds to become ready after they start, because a first launch of a newly installed binary can be slow while macOS scans it, and 5 seconds after a config reload, since `POST /load` returns only once Caddy runs the new config. `POST /load` keeps the admin client's own timeouts and is never shortened to fit a readiness budget; readiness polling, including `GET /config/`, stays within its budget. If readiness fails, PV marks that runtime failed or degraded and includes the readiness failure in observed state and logs.

Before reconciliation starts a runtime, PV stops and releases any monitor already running for it, including one left without a record by a cancelled start or daemon death, and only then checks whether something else holds the runtime's ports. PV logs a held exit status to the daemon log before it releases the monitor. When a monitor itself died, PV stops its runtime only if the recorded runtime identity and boot session still match.

`pv daemon:disable` and `pv uninstall` stop and release every monitor, then remove a runtime record only when PV can confirm the old runtime is gone. If a monitor is still starting, PV refuses to finish shutdown or prune state and asks the owner to retry. Postgres backends run in sessions of their own, so a backend that is busy with a query can outlive a crashed or killed server. Every process of a PV-started Postgres holds an OS lock on a file for that track until it exits, however it ends. Once Postgres has ended, PV waits briefly for that lock, stops any process that still holds it, and continues only when the lock is free. This is how PV recovers from a Postgres crash or failed start without a computer restart. If the lock stays held, PV keeps its records; `--force` does not bypass this check. A monitor record from an earlier boot is removed without signalling anything it names. A monitor record PV cannot read, such as one from another monitor protocol version, makes the command fail and keeps the records.

After daemon restart, PV adopts running runtimes through their monitors when their spec and config match desired state, so their PIDs stay the same. When PV cannot adopt a runtime, it starts a replacement and prepares its data only after proving the old runtime stopped, with the same process lock check for Postgres as disable and uninstall. PV checks Postgres cluster locks even when PV's runtime records are missing. A current-boot lock that names a live process or process group blocks replacement, shutdown completion, and data pruning. PV leaves a stale current-boot lock for Postgres to handle and keeps a copy of the last lock it identified as being from an earlier boot when starting a replacement. If PV cannot prove the stop, it reports the runtime as failed and keeps the recovery command visible in `pv status`.

PV starts each supervised runtime in its own process group so it can stop the PV-owned group safely. The monitor runs each stop and verifies that the process group has exited. PV keeps checking for a late exit within the shutdown budget. If it still cannot confirm cleanup, it keeps the monitor and records. Repeating the command rechecks the evidence without sending more signals from that monitor.

The Gateway and PHP workers get up to 1 second for graceful shutdown. The Gateway monitor first asks Caddy to stop over its private Unix socket. It sends `POST /stop` only on a connection whose peer matches the recorded Gateway process and user on this boot. The monitor reserves time for the process group to respond to SIGTERM within that same second. It falls back to signals if the request fails or it cannot confirm that the group exited in time. An API response alone never proves shutdown. PHP workers receive SIGTERM directly. An explicit stop can interrupt active web requests. Managed Resources other than PostgreSQL get up to 10 seconds after SIGTERM to complete shutdown work, including database writes. PV then sends SIGKILL to any remaining PV-owned process group.

PostgreSQL gets up to 60 seconds after SIGINT for a fast shutdown, which disconnects clients and writes a shutdown checkpoint. If the postmaster is still running, PV sends it SIGQUIT and allows a further 10 seconds for it to stop its own backends, including those outside the process group. This immediate shutdown requires WAL replay on the next start. PV sends SIGKILL to the remaining PV-owned process group as a last resort.

Every health tick, and once right after startup reconciliation, the daemon reads the system's `.test` resolver configuration against the DNS port in `pv.db`. When PV's configuration is missing or points at another port, it asks the helper to apply it once and logs the outcome; another tool's configuration, or one it can't read, is only logged. There is no retry loop, backoff, lock or stored state: the next tick tries again, and `pv status`, `pv doctor` and `pv dns:status` keep inspecting the resolver directly. The health tick never prompts, and it does not refresh the remote artifact manifest or make routine background network calls.

The daemon watches linked Project config files and automatically reconciles when they change. It follows each linked Project directory through OS file events, FSEvents on macOS, and reacts only to `pv.yml` and `pv.yaml` being created, changed, renamed, or removed. When either is a symlink, the daemon also watches the file it links to, including while that file is missing. Moving the Project directory away or putting it in the Trash also reconciles the Project. Reading a config doesn't count. An idle daemon does no watcher work: no timer, no `pv.db` read, and no file check.

The daemon builds the watch list at startup, before it serves. It reads the linked Projects from `pv.db` again whenever the job queue admits a job and whenever a job ends. Commands commit their change before they ask for a job, so `pv link` returns with its Project already watched. System reconciliation links, moves, and unlinks discovered worktrees, and the end of that job picks them up. A Project directory that's missing is skipped and watched on the first re-read after it's back. A directory that can't be watched for another reason is skipped and logged, and the next re-read tries again. Watcher problems never stop the daemon. The daemon keeps each config's modified time. When the watch list changes, which restarts FSEvents' stream, or when the OS reports dropped events, the daemon compares every config with what it kept and reconciles the Projects whose config changed.

On startup, when another program holds the DNS port stored in `pv.db`, the daemon binds the next free candidate from PV's DNS port range, has the helper point `.test` lookups at it, and only then stores it. If the helper fails, the daemon drops the new sockets and fails to start with both errors. It never prompts for admin privileges.

If a linked Project config becomes invalid, the daemon keeps the last valid served or resource-only desired state, records the config error in observed status, stops updating the configured env file from the invalid config, and surfaces the error in `pv list` and `pv status`. PV keeps the Project's resources and applies the Gateway and worker reload contract below to its saved route. Project reconciliation still attempts Gateway and worker recovery after a Project config or resource failure, preserving the Project error and any runtime recovery error.

Project config changes update only affected runtime processes. Linking, unlinking, renaming or changing a Project loads only the Caddy Gateway through its admin API. PHP keeps running for every other Project, with its open requests and OPcache. When a Project leaves a running PHP worker, PV marks that Project's cached files there as outdated, so that a full OPcache can clear itself instead of leaving later Projects uncached; this is best effort and never fails or repeats a job. PV doesn't do this on a PHP version that can crash while it clears a full OPcache: any 8.3, and 8.4 and 8.5 before 8.4.29 and 8.5.14. A PHP version or extension change may start or stop a worker for the affected Project. Env-only changes update the configured env file without restarting the Gateway.

When a Project's PHP track or optional extension set changes, PV reconfigures only affected Project-serving workers. It may stop an old PHP worker if no Projects remain on that runtime identity and start a new worker for the changed identity. Unrelated PHP workers are not touched.

`pv setup` is the friendly first-time bootstrap path and includes daemon registration. `pv daemon:*` commands remain available as lower-level lifecycle and troubleshooting commands.

`pv daemon:enable` registers the daemon for the current user, starts it immediately, waits up to 15 seconds for the Unix socket and daemon health, enqueues reconciliation, and exits non-zero if the daemon does not become healthy. It does not wait for the triggered reconciliation to finish.

`pv daemon:disable` stops the registered daemon and waits up to 10 seconds for the verified daemon process to exit. It then stops recorded PV-managed child processes using their runtime stop policies. PV reports what happened and removes the registration file after successful cleanup so the daemon does not start on next login. Uninstall uses the same stop policies before removing installed state.

`pv daemon:disable` does not remove DNS resolver config or CA trust. Those integrations are managed by `pv setup`, `pv ca:*`, and `pv uninstall`.

`pv ca:*` commands remain available as lower-level trust inspection and repair commands even though `pv setup` handles first-time CA trust.

PV trusts one local root for HTTPS. Its public certificate is `~/.pv/certificates/ca.pem`. PV creates the root key in memory, uses it to sign one intermediate and never saves it. The only CA signing key on disk belongs to that intermediate. Both certificates carry critical X.509 name constraints permitting DNS names below `.test` and excluding all IPv4 and IPv6 addresses. The intermediate is restricted to TLS server authentication and cannot delegate to another CA. PV repeats the constraints on the intermediate because clients may ignore extensions on a trusted root.

`pv ca:trust` and `pv setup` reuse a healthy chain and repair trust. They replace the whole chain if it is missing, incomplete, invalid, outside the current policy or within 30 days of expiry. `pv ca:trust --rotate` requests a fresh root and intermediate immediately. PV checks for denied or custom macOS trust before replacing the local root. Clearing those settings requires an explicit `pv ca:untrust`. A retry with plain `pv ca:trust` completes an interrupted change and reuses a valid replacement.

Applying `pv update` migrates an older installation and renews a chain that needs replacement. It preserves the user's decision to leave PV untrusted. Migration removes the former root key. Rerunning an interrupted update reuses a healthy replacement and finishes any pending trust installation and reconciliation. Explicit untrust cancels any pending trust installation. `pv update --check`, status checks and the daemon never rotate the CA or grant new system trust. A valid chain remains usable during the renewal window, and `pv doctor` recommends `pv ca:trust`.

On macOS, the helper trusts the CA in the System keychain for browsers and installs the public certificate in OpenSSL's default directory, `/etc/ssl/certs`, for PV's PHP and Composer. When installing or repairing the OpenSSL certificate, the helper removes older PV roots even if a previous attempt already removed them from the keychain. The helper uses `/usr/bin/openssl x509 -subject_hash` to determine the name and takes the first free numeric suffix when another entry occupies an earlier slot. It atomically installs a root-owned, mode `0644` file. PHP uses Apple's `/etc/ssl/cert.pem` for public roots and does not read authorities added to the keychain.

`pv ca:untrust` and `pv uninstall` remove System keychain trust by fingerprint. The macOS helper also removes every regular file in the OpenSSL directory whose certificate has PV’s local CA subject and signing properties, including older CAs and copies left after the local files were removed. Both commands keep the local CA files unless the user runs `pv uninstall --prune`. New PHP handshakes can read a newly installed certificate without a worker restart. A running worker may cache a removed certificate until it restarts.

PV manages CA trust exclusively through its commands and disables Caddy's automatic trust installation in the Gateway.

On Linux, the helper installs PV's public CA as a fingerprint-named anchor in the distribution's system trust store and runs `update-ca-certificates` or `update-ca-trust`. Inspection verifies that the generated CA bundle contains the certificate. The CLI runs `certutil` as the user to add, inspect, repair trust flags, and remove PV's nickname in each browser NSS database: `~/.pki/nssdb`, existing Chromium databases under `~/.local/share/pki/nssdb` and Snap, and existing Firefox profiles under `$XDG_CONFIG_HOME/mozilla/firefox` (default `~/.config/mozilla/firefox`), `~/.mozilla/firefox` and Snap. Trust creates the primary NSS database when absent; inspection does not create files. Every external trust command uses the existing bounded platform command runner. `pv ca:*`, `pv doctor`, and `pv status` report browser trust per database. Rerunning trust repairs browser entries even when system trust is already current. Untrust removes PV entries from both stores while retaining local CA files and unrelated certificates.

DNS is always on while PV is installed. `pv setup` assigns the DNS port when `pv.db` has none and applies the system resolver configuration through the helper; `pv uninstall` removes it after stopping the daemon and then releases the port. The DNS port in `pv.db` is the only expected value; PV keeps no prepared copy of the resolver configuration. `pv dns:status` reports that port and the system resolver configuration.

The daemon keeps `.test` DNS configured through the helper. On the same health tick on macOS, it checks the OpenSSL certificate directory as the user and asks the helper to restore PV's certificate if it is missing and the CA remains trusted in the System keychain. Before installing or restoring the file, the helper requires the exact certificate's admin-domain trust settings to match the unconstrained SSL server root trust that PV sets. The health tick caches each certificate's subject hash by fingerprint and reports changes in repair failures. Keychain and Linux port changes are foreground operations. `pv status` and `pv doctor` suggest `pv ca:trust` for missing OpenSSL trust when the System keychain trust matches. They suggest `pv ca:untrust` for custom System keychain trust settings or when the OpenSSL directory holds a PV CA other than the current CA with unrestricted System keychain trust. Port reservations and their failure handling follow the DNS rules above.

PV uses a separate minimal `pv-helper` executable registered as the system launchd job `com.prvious.pv.helper`. Launchd creates the restricted `/var/run/com.prvious.pv.helper.sock` and activates the helper on demand. Once activated, the helper serves sequential connections until launchd stops it, avoiding launchd restart throttling between related operations. Its LaunchDaemon writes startup and uncaptured child-process diagnostics to `/var/log/com.prvious.pv.helper.err.log`. The daemon, Gateway, DNS resolver, and all Managed Resources remain unprivileged. The helper supports one installing macOS account per machine. Helper removal is restricted to the original installing UID, so that account must remove it before setup by a replacement account; an unavailable owner requires manual administrator recovery.

On Linux, the same protocol 5 helper is socket-activated by `pv-helper.socket` and `pv-helper.service` under `/etc/systemd/system/`. The executable is `/usr/local/libexec/pv/pv-helper` (root:root 0755); `/run/pv-helper.sock` belongs to the installing UID with mode 0600. The helper receives the listening socket through `listenfd`, authenticates every connection with `SO_PEERCRED` before decoding, and serves sequential connections until stopped. Its root-owned metadata is `/var/lib/pv/helper.json` (0600), with a root-only work directory and diagnostics at `/var/log/pv-helper.err.log`.

Linux install stages a root-owned candidate with sudo, checks its owner, mode and checksum, as macOS checks its staged helper, and runs that candidate's hidden root lifecycle command. The helper holds `/usr/local/libexec/.pv-helper-lifecycle.lock`, installs over system-bus systemd calls, and restores the previous installation on failure, like macOS. The lock stays outside the removable executable directory. After a failed fresh installation restores the prior absence, cleanup removes only empty helper directories; unexpected contents remain for recovery. Once installation has verified the new helper is ready, transaction-file cleanup failures are reported through the successful installation outcome as warnings. Removal works like macOS removal: it checks the socket unit belongs to the account, stops and disables the units with sudo `systemctl`, and deletes every helper file, leftover candidate and rollback files included. Read-only helper operations never invoke sudo.

The helper accepts only versioned typed requests for status, DNS apply/removal, loopback port 80/443 inspection, CA trust apply/removal, restoring the OpenSSL CA on macOS, and, on Linux, applying and removing PV's unprivileged-port setting. Requests cannot provide commands, executable paths, destination paths, raw configuration, environment behavior, or network operations. DNS content is generated internally for fixed system destinations. `CaApply` reads only the installing account's fixed PV CA path, checks the PV identity, self-signature, validity, CA policy and requested fingerprint, stages that exact certificate in the fixed root work path, revalidates it, and trusts it. The helper revalidates ownership, conflicts, arguments, and expected state before each mutation. `pv.db` remains the only desired-state source of truth; root-owned helper metadata contains only the installing UID, helper version, and protocol version.

The socket is restricted to the installing account, and the helper verifies the Unix peer UID before decoding and dispatching a bounded request. Protocol version is validated independently from app and helper versions. Install and replacement readiness uses a small protocol-neutral lifecycle probe, separate from the versioned operational request schema, so an app may verify a newly installed helper before activating a matching protocol update. Missing or incompatible helpers produce repair guidance to run `pv setup`; `pv doctor` reports cross-account authentication failures with guidance to use the original installing account or perform manual administrator recovery. Normal DNS and CA commands never fall back to `sudo`.

`sudo` is used only by foreground helper lifecycle operations: initial install, replacement, repair, and removal. Initial setup therefore requires one administrator authentication, while later typed DNS and CA repairs continue without new prompts after sudo timestamp expiry or reboot. The helper installation path verifies the candidate checksum and ad-hoc code signature before replacing the root-owned executable and launchd registration.

Helper install, replacement, and removal hold a persistent-file advisory lock under `/Library/PrivilegedHelperTools` for the full root-owned lifecycle transaction. This machine-wide lock serializes the fixed candidate, rollback, executable, metadata, plist, and launchd paths across macOS accounts. After registering or restoring the launchd job, the lifecycle operation waits up to five seconds for its control socket to become available before failing. Authentication and invalid-response errors fail immediately. Setup, update, and uninstall also hold a persistent per-account lock at `~/.pv-helper-lifecycle.lock` across helper-dependent integration and state changes; keeping it outside `~/.pv` lets `pv uninstall --prune` remain serialized while removing that tree.

`pv doctor` remains unprivileged and read-only. It reports helper availability, helper version, and helper protocol, reads the resolver configuration and the trust store directly as the user, reports a read that fails, and continues reporting all other checks when the helper is unavailable.

# More Info

## How pv exposes it's managed binaries to the user's environment:

For `pv env`, the user would add this line `eval "$(pv env)"` in their bashrc or zshrc file and that env command prints something like this:

```bash
export PATH="/Users/<user>/.pv/bin":"/Users/<user>/.pv/composer/vendor/bin":"$PATH";
export COMPOSER_HOME="/Users/<user></user>/.pv/composer";
export COMPOSER_CACHE_DIR="/Users/<user>/.pv/composer/cache";
```

`pv env` supports zsh, bash, and fish for macOS v1. zsh and bash use POSIX-style shell output. It detects the current shell when possible and also accepts an explicit `--shell <shell>` override.

`pv env --shell <shell>` rejects unsupported shell names with a clear error instead of falling back silently.

`pv env` prints only global shell integration values such as PATH and Composer environment variables. It does not print Project-specific ports, credentials, or Resource allocation values.

`pv env` is safe to run in shell startup files. It is fast, local, does not require the daemon, and works even when setup is incomplete.

`pv env` output is idempotent: it adds `~/.pv/bin` and Composer global bin paths only when they are not already present in PATH, so repeated shell startup does not duplicate entries.

`pv env` prepends PV paths to PATH so PV-managed shims win when the user has opted into PV shell integration.

`pv env` includes `~/.pv/composer/vendor/bin` even if Composer is not installed yet. Missing PATH directories are harmless and keep shell integration stable before and after setup.

`pv env` only prints shell code. It does not create directories or otherwise mutate filesystem state during shell startup.

`pv project:env` prints the generated Project environment values PV would render into the PV-managed block, without editing the configured env file. With no argument, it resolves the current directory's Project. With a selector argument, it resolves an exact Project slug or primary Project hostname. Bare slug/normalized-hostname ambiguity fails and suggests the full `.test` hostname. It prints actual rendered values, including secrets. Broad status commands should avoid printing secrets.

## Multi-version PHP

The Gateway is a core Managed Resource role implemented by a PV-managed standalone Caddy track `2`, not an HTTP server implemented inside the PV daemon. The Gateway serves loopback ports `80` and `443` from listeners the daemon hands it (see Low Ports).
Projects using a different PHP runtime are proxied to secondary FrankenPHP worker processes running on high ports.

The Gateway is always-on core PV infrastructure after setup. It only routes/proxies and does not serve Projects directly. Runtime-specific Project-serving FrankenPHP processes run only when at least one linked Project needs that PHP runtime identity.

Each Project-serving FrankenPHP worker serves all Projects assigned to one PHP runtime identity. The runtime identity is the resolved PHP track plus the sorted available optional extension set. PV does not run one worker per Project. A worker keeps answering pages while about a hundred other requests to its Projects are open but mostly waiting, such as live streams or pages that call another of its Projects.

Resource-only Projects do not contribute Gateway routes or Project-serving worker demand. The core Gateway remains running and healthy when every linked Project is resource-only. A successful served-to-resource-only transition removes the stale generated route for that Project.

Project-serving FrankenPHP workers bind only to loopback high ports. They are internal to PV behind the Gateway. Apart from its health route, a worker returns 404 unless the request has a `.test` host and names a document root that PV has marked for that worker, so another program can only choose among the Projects that worker already serves, and a website can't reach it through a domain that points at this computer. PV keeps the markers in `~/.pv/served/`, adds one before the Gateway routes to it, removes it once the Gateway no longer does, and puts a lost one back at the next reconciliation. When all markers of a worker are gone, the runtime health check starts that reconciliation. A marker's path contains the document root, so one that is too long for the operating system counts as an invalid Project config: only that Project fails.

The Gateway terminates TLS for Project hostnames. Project-serving FrankenPHP workers receive proxied plain HTTP traffic over loopback high ports.

The Gateway supports HTTP and HTTPS for Project hostnames. HTTP requests redirect to HTTPS by default.

When proxying to Project-serving workers, the Gateway preserves the original `Host` header and sets forwarding headers such as `X-Forwarded-Host`, `X-Forwarded-Proto`, and `X-Forwarded-For`. PHP itself also reports https on port 443, because every visitor comes over https, so an app builds https links without having to trust those headers.

PV generates a Gateway root config that imports per-Project generated config files. Splitting Project config keeps debugging easier and reduces config-generation blast radius.

For each PHP runtime identity, PV generates a worker root config that serves the worker's health route and one site for all Projects. It names no Project. The Gateway sends the Project's document root with each request, in place of any value the visitor sent.

### Gateway and worker reload contract

PV gives the standalone Caddy Gateway and every FrankenPHP worker a deterministic Unix-domain admin socket under `~/.pv/run/`. The Gateway uses `gateway-admin.sock`; workers use `worker-admin-<runtime-hash>.sock`, where the hash is derived from the full PHP runtime identity so socket paths remain short. Admin endpoints are not allocated TCP ports and are not persisted in `pv.db`. The state migration removes obsolete Gateway and worker admin-port rows.

Every generated Gateway and worker root Caddyfile includes the following global options, using its own absolute socket path:

```caddyfile
admin "unix/<absolute-socket-path>|0600"
persist_config off
```

The `~/.pv/run/` directory is owner-only (`0700`), and Caddy creates each admin socket as owner-only (`0600`). PV deletes a runtime's socket before starting it, so only that runtime can create it. PV verifies runtime ownership through the runtime's monitor at the transaction's boundaries and while waiting for readiness: when a config change starts, right after a `POST /load` returns, before each readiness probe, and before recording the change as applied. The daemon relies on these checks for readiness and config loads. The Gateway monitor also verifies the socket peer before a shutdown request. There is no TCP admin fallback. A recorded runtime whose active config does not use its desired Unix socket, including a pre-migration TCP or `admin off` runtime, is stopped and replaced before any configuration or readiness request.

PV-generated config files and `pv.db` remain authoritative. Caddy must not create a competing autosave config. The daemon reloads a runtime only by sending the promoted active root Caddyfile, byte-for-byte including its trailing newlines, as a whole-config `POST /load` request with `Content-Type: text/caddyfile` to that process's admin socket. Unix reload signals and `caddy reload` commands are not part of PV.

Before creating candidate files, PV deterministically renders each desired active-form root and its fragments in memory. PV fingerprints a scheme version, the exact root bytes, and each exact fragment filename and content in filename order with explicit length framing. A successfully applied fingerprint is stored separately from process-spec identity. For an ordinary reconciliation whose owned process identity, admin endpoint, replacement marker, and applied fingerprint all match, PV re-verifies ownership, performs one cheap readiness probe, and skips candidate creation, validation, promotion, backups, and `POST /load`. A failed fast-path readiness probe falls through once to the full transaction. Caddy `GET /config/` output is never a config-equality input. Generated files on disk are checked for drift and hardening after the in-memory proof matches, but do not establish that proof. On the byte-identical fast path, PV validates ownership and restores the generated root and desired fragments to `0600` and their directories to `0700` without changing bytes, validating or promoting config, reloading Caddy, or restarting the process; unexpected ownership fails reconciliation visibly. Changing PV's application version alone does not change the fingerprint. A future forced-restart operation must bypass this no-op path.

An invalid Project keeps its last-valid route, including its document root, while its saved Gateway site group matches what PV renders for the current primary hostname and an assigned worker port. If the site group is missing, or not laid out the way PV renders one (other addresses, a different block structure, or an inline comment), PV omits the saved route and continues reconciling other routes. The original Project error remains visible. An exact child hostname can coexist with its parent's one-label wildcard. Proxy Projects follow the same rule.

Generated Gateway and worker files are disposable output. A valid Project's next full application overwrites edits to its generated root and fragments. PV checks the addresses of a saved site group and copies the eligible fragment's body, including any edited document root. Desired fragments always use PV's current bind policy, `fd/4`, including preserved sites, before fingerprinting and normal transactional application. Rollback restores the exact previous bytes. Editing generated files is unsupported. Out-of-band config loads and `SIGUSR1` reloads can invalidate the recorded application proof.

When no matching PV-owned process exists, PV validates the candidate with the correct managed binary, promotes the active config, starts the process, and immediately records the promoted fingerprint as desired while marking the runtime replacement-required. The marker means the runtime's config is unproven: it proves neither application nor readiness. After admin readiness through `GET /config/`, PV verifies the existing Gateway or worker readiness check and atomically records the desired fingerprint as applied while clearing the marker. A process replacement is allowed when the process is absent or its recorded runtime identity/spec is obsolete; it is not a reload fallback.

A certificate retry during first startup is part of that startup. If Caddy definitively rejects the retry, the request cannot be sent, or HTTPS still fails its readiness deadline, PV stops the newly started Gateway before rolling back the promoted files. If the load outcome, ownership or shutdown is uncertain, PV keeps the pending configuration for recovery.

After verified readiness, deleting the previous root and fragment backups is post-commit housekeeping. PV attempts both deletions independently. A cleanup failure leaves the promoted config and committed runtime in place, emits one structured warning containing every failed backup path, and does not trigger rollback, a compensating load, or a process stop.

When a matching PV-owned process exists, PV verifies ownership immediately before the admin request. Before sending `POST /load`, PV atomically records the desired fingerprint, marks that exact runtime metadata as replacement-required, and clears its applied fingerprint. The marker remains set through post-load readiness. Accepted application with verified readiness atomically records the desired fingerprint as applied and clears the marker. A rejected or unavailable `POST /load` relies on Caddy's atomic load contract to keep the previous in-memory config active. PV restores the previous generated root and fragments on disk and restores the previous applied fingerprint while clearing the marker, keeps the owned process and PID running, records the typed failure, and never signals or restarts that process as a fallback. Runtime metadata retains the newer desired fingerprint after rollback so the health tick can retry unapplied config without rebuilding a runtime plan. If no previous applied fingerprint exists, PV clears the marker without claiming application. Rollback or final metadata-write failure leaves the marker set and the applied fingerprint absent.

When the client cannot determine whether a `POST /load` is still executing or was accepted, PV does not issue a competing compensating load because the final request ordering cannot be established. PV keeps the promoted desired root and fragments on disk, preserves the owned process, leaves its replacement-required marker set, and records the typed unknown-outcome failure without claiming which config is active. A later reconciliation never sends another load to that process: it stops the verified marked process, waits for its process group and pending handlers to exit, then starts a replacement from the latest desired config. The replacement establishes a new process epoch before reconciliation can report success, so an older unresolved load cannot overtake newer desired state.

After a successful load on an existing runtime, PV runs the existing runtime readiness checks. Complete adapter warnings are accepted as a bare array or a single `warnings` array field; an API error following warnings remains a failure. Caddy has already started the accepted config by then, so PV never sends the previous config back. If readiness fails, PV keeps the promoted desired files, leaves the replacement marker set and the applied fingerprint absent, and records the readiness failure. The next reconciliation stops that runtime and starts a replacement from the desired files, as it does after an unknown load outcome. If an ownership check immediately after a successful load or after readiness succeeds fails, PV keeps the promoted desired files without a compensating load. Every unproven outcome keeps the replacement marker set and the applied fingerprint absent.

When PHP runtime worker config changes, PV uses this admin API contract for the matching worker; it does not fall back to a signal or restart. A worker for a new PHP runtime identity is started as a new process, and an obsolete worker is replaced through normal lifecycle reconciliation.

Reconciliation updates workers, then the Gateway, then stops workers that no Project uses. A Project that moves to another worker, such as after a PHP version change, stays on its previous worker until the new one is ready and the Gateway routes to it. If the new worker fails to start, the Gateway is not changed and the site keeps working on the previous worker. The old hostname of a renamed or unlinked Project stops working when the Gateway switches.

Project-serving worker logs are captured per PHP runtime identity, with Project hostname included in access logs where feasible. PV v1 does not create per-Project log files. FrankenPHP worker Caddyfile logging directives should be used where practical.

Project-serving worker logs are split by PHP runtime identity, such as `~/.pv/logs/workers/php-8.4.log` or `~/.pv/logs/workers/php-8.4+redis.log`, because one worker serves all Projects assigned to that runtime.

Gateway access logs are enabled by default, stored locally under `~/.pv/logs/`, and rotated. Gateway logs are split into access and error logs, such as `~/.pv/logs/gateway/access.log` and `~/.pv/logs/gateway/error.log`, using standalone Caddy logging. Caddy's inherited stdout and stderr are appended to `~/.pv/logs/gateway/supervisor.log` so supervisor diagnostics do not mix with Caddy's error stream. Structured/JSON logs should be used when the respective Caddy or FrankenPHP runtime supports them cleanly.

When routing or Gateway config changes, PV loads the Gateway config through the Caddy admin API contract above. A matching owned Gateway is kept running on load rejection or API unavailability; only an absent or obsolete process may be replaced.

The Gateway receives the public root, intermediate certificate and intermediate key. Caddy issues certificates for the reserved health hostname `pv.test` and each served Project's primary hostname, plus a one-label wildcard for PHP-served Projects such as `*.acme.test`. The Gateway selects certificates by SNI. Sites keep a valid certificate when PV is off for weeks or the machine sleeps, so they open without a certificate error afterwards.

When the root changes, reconciliation replaces the Gateway and uses fresh certificate storage so it cannot keep serving cached certificates from the previous CA. After the new Gateway passes its HTTPS check, PV removes retired Gateway certificate caches, including any signing key generated by an older Caddy configuration. If cleanup fails, PV reports the failure, keeps the ready Gateway running and retries cleanup on the next Gateway reconciliation. Unchanged PHP workers keep running. A foreground CA repair requests reconciliation if the daemon is running. Otherwise the next startup reconciles the new chain.

While a Project is resource-only, PV retains any existing stable Project TLS files but does not refresh them or include the Project in Gateway TLS demand. Re-enabling serving resumes normal TLS reconciliation after hostname and document-root validation succeeds.

The Gateway routes each PHP-served Project's primary hostname and every one-label subdomain of it to that Project. For example, `acme.test` also answers `tenant.acme.test`. PHP workers accept any Host from the Gateway, so the Gateway alone decides which Project answers. An exact hostname such as `api.acme.test` wins over the parent's wildcard regardless of generated config order. Proxy Projects receive only their exact primary hostname. Caddy orders exact site blocks before wildcard site blocks, and `*` matches exactly one label.

A resource-only Project has no Gateway route, so while a sub-Project such as `api.acme.test` is resource-only, the parent's wildcard answers its hostname.

For unknown `.test` hostnames, the Gateway should return a simple self-contained HTML response explaining that no PV Project is linked for the hostname and suggesting `pv link` when technically feasible.

PV supports Project-level PHP extension opt-ins without named profiles, local compilation, or arbitrary user-provided shared modules. PHP and FrankenPHP Managed Resource artifacts are distributed as prebuilt macOS binaries with a common default extension set plus a curated catalog of bundled optional shared modules. Optional modules are disabled by default and loaded only through PV-generated runtime ini overlays when a Project asks for them.

PV builds standalone PHP and FrankenPHP as single-binary/static-style artifacts with fixed default compiled-in extensions and bundled optional shared modules. These artifacts must not depend on Homebrew or local package-manager libraries. PV does not support arbitrary dynamic PHP extension loading, `phpize`, or PECL-installed extensions.

On macOS, the optional `sqlsrv` and `pdo_sqlsrv` modules are an exception for database connections. They require Microsoft's ODBC Driver 18 for SQL Server at runtime. Users install and maintain the driver through Homebrew's `msodbcsql18` formula, and the modules load it from its unixODBC registration when a Project connects. PV does not ship, download, or install it. On Linux, both modules are omitted while PV's PHP builds use static OpenSSL, which causes the driver to hang.

Standalone PHP artifacts include the `php` executable and runtime files needed by that build. They do not include `phpize` or `php-config` in v1 because user-built extensions are not supported.

The default loaded PHP extension set is Laravel-first and shared across supported PHP tracks: `bcmath`, `ctype`, `curl`, `dom`, `exif`, `fileinfo`, `filter`, `ftp`, `gd`, `hash`, `iconv`, `intl`, `json`, `libxml`, `mbstring`, `mysqli`, `opcache`, `openssl`, `pcntl`, `pcre`, `pdo`, `pdo_mysql`, `pdo_pgsql`, `pdo_sqlite`, `phar`, `posix`, `session`, `simplexml`, `sockets`, `sodium`, `sqlite3`, `tokenizer`, `xml`, `xmlreader`, `xmlwriter`, `zip`, and `zlib`. GD includes FreeType, JPEG, AVIF, and WebP support.

The initial bundled optional extension catalog is `redis`, `xdebug`, `apcu`, `pcov`, `imagick`, `mongodb`, `yaml`, and `rar`, plus `sqlsrv` and `pdo_sqlsrv` on macOS. Future optional extensions should be added only when users ask for them and PV can build, smoke-test, license, and support them across the intended PHP track and platform matrix.

For a given PHP runtime identity, standalone PHP and FrankenPHP must expose the same loaded PHP extension set so CLI and browser execution do not drift.

For a given PHP track, standalone PHP and FrankenPHP must use the exact same PHP patch version. Installs, updates, and update checks select the newest patch available for both. For example, if the `8.4` track resolves to PHP `8.4.8`, both the standalone PHP artifact and the FrankenPHP artifact for that track use PHP `8.4.8`.

PV ships one PHP artifact pair per PHP track. Optional extension combinations do not create separate downloaded artifact flavors in the first implementation; they create runtime-specific ini overlays and FrankenPHP workers from the same installed track artifact.

PV builds its own FrankenPHP artifacts for the PHP tracks it supports because upstream FrankenPHP releases do not provide the exact PV-required build matrix. The initial PV-managed FrankenPHP/PHP tracks are `8.3`, `8.4`, and `8.5`, with `8.5` as the manifest default track.

PV does not support custom PHP ini settings in Project config.

For each installed PHP track, PV seeds track-level PHP defaults under `~/.pv/resources/php/<track>/etc/php.ini` and `~/.pv/resources/php/<track>/etc/conf.d/`. The defaults are mutable track data, not artifact release payload data, so artifact updates and old-release pruning do not remove user edits. PV runs standalone PHP, Composer-through-PHP, and Project-serving FrankenPHP workers with process-level `PHPRC` and `PHP_INI_SCAN_DIR` pointing at the track defaults. PV does not pass these ini discovery paths through Caddyfile `env` and does not expand the default profile into Caddyfile `php_ini` directives. Standalone PHP and Composer read these files on each invocation. Running FrankenPHP workers read them at process start, so run `pv php:restart <track>` to apply edits to `php.ini` or `conf.d`.

New track defaults give each FrankenPHP worker a 512 MiB OPcache with a 32 MiB interned strings buffer and 65,407 keys shared across its Projects and worktrees. OPcache checks script timestamps on every request (`opcache.revalidate_freq=0`). Existing tracks keep their `php.ini`. To adopt the new defaults, edit that file or delete it and run `php -v` through PV's shim in a Project on the track to recreate it. Then run `pv php:restart <track>` to apply the changes to running workers.

`pv php:restart <track>` replaces each running worker for that track, including workers with different optional extension sets. It uses the existing runtime keys, ports, and worker configuration, and leaves the Gateway routes in place. PV warns before the restart that requests to the affected Projects may receive a 502 Bad Gateway. It waits for each replacement to become ready and fails the job with the worker log path if a replacement fails. At admission, PV refuses a track whose PHP and FrankenPHP pair is missing or pending removal, a track without running workers, or a track with an unapplied worker configuration change. PV checks eligibility again before replacing workers. An unapplied configuration change directs the user to `pv status`. If the pair becomes unavailable while the job waits, PV records a skipped restart with no diagnostic coverage. A successful System or Gateway reconciliation records coverage for each PHP track whose workers it verified.

For Project-level extension opt-ins, PV writes a single PV-owned ini file at `~/.pv/config/php-runtimes/<runtime-key>/<digest>/conf.d/50-pv-extensions.ini`. The digest covers the exact rendered directives in artifact metadata order, including the load kind and absolute path of each module. During reconciliation, the daemon prepares the standalone PHP overlay for both served and resource-only Projects, and prepares the FrankenPHP overlay for each worker using its own artifact. Standalone PHP and Composer-through-PHP share the standalone overlay. The shims can also prepare it on demand in a writable PV home. PV publishes the file atomically and leaves matching content untouched so shims can reuse it in a read-only PV home. PV appends the corresponding `conf.d` to `PHP_INI_SCAN_DIR` for each affected process. PV deletes an overlay only after finding for one day that no PHP worker or linked Project uses it, so programs a shim already started can keep using it. A Project served by a PHP worker can use an optional extension only when both installed artifacts in its PHP and FrankenPHP pair provide it. Projects using only standalone PHP resolve extensions against that artifact alone. PV ignores unavailable extensions at runtime and reports a non-blocking warning. A default extension listed in Project config is already loaded, so PV accepts it without a diagnostic and without an overlay.

- If there are 5 Projects and all of them use the same PHP version, PV provisions 1 Project-serving FrankenPHP process.
- If 2 Projects use PHP 8.3, 2 use PHP 8.4, and 1 uses PHP 8.5, PV provisions 3 Project-serving FrankenPHP processes. The Gateway proxies each Project hostname to the worker for that Project's PHP runtime.
- If 2 Projects use PHP 8.4 with no optional extensions and 1 Project uses PHP 8.4 with `redis`, PV provisions 2 Project-serving FrankenPHP processes for PHP 8.4.

User commands describe what should exist. The daemon reconciles the machine toward that desired state and records observed status when reality does not match.

PHP runtime resolution: Project config `php` field → global default. Project config may use either scalar form, such as `php: 8.4`, or object form, such as `php: { version: 8.4, extensions: [redis] }`. If the object form omits `version`, PV resolves the PHP track through the global/default flow and applies the requested extension list to that resolved track.

PV does not infer PHP versions from `composer.json`. Composer constraints can be complex and are not always present, so Projects that need a specific PHP version should declare it in Project config.

If Project config asks for a PHP version that is not installed, daemon reconciliation installs it automatically for Project serving.

`pv php:use <track>` sets the current linked Project's PHP track. It resolves and validates the current Project config, installs the standalone PHP and matching FrankenPHP artifacts for the resolved track, updates the preferred Project config file (`pv.yml` when present, otherwise `pv.yaml`, otherwise a new `pv.yml`), and records the resolved concrete track in `pv.db`. It requests system reconciliation when either installed artifact path changes, so all Projects using the track get their updated PHP overlays and workers. If both artifact paths stay the same, it requests Project reconciliation.

`pv php:use <track> --global` sets the global default PHP track. It resolves the requested track, installs the standalone PHP and matching FrankenPHP artifacts, then records the resolved concrete track in `pv.db`. The global default is used outside linked Projects and by linked Projects without `php` in Project config. A linked Project that already resolved the manifest default keeps its previously resolved PHP track when the manifest no longer provides a usable default.

Setup records the machine's global PHP track once a matching PHP and FrankenPHP pair is installed, using the manifest default on a fresh machine, and only `pv php:use <track> --global` changes it afterward.

Both Project and global `php:use` install the missing standalone PHP and FrankenPHP artifacts before recording the selection. If installation fails, the selection is not changed. `pv php:install [track]` installs the standalone PHP and FrankenPHP pair without changing any Project or global selection.

The `php` shim does not auto-download missing tracks. If the resolved Project or global track is not installed, it exits non-zero with a repair command such as `pv php:install <track>`.

## Desired State and Daemon Availability

Commands that change desired state write that state even when the daemon is not running.

After writing desired state, the command requests reconciliation. If the daemon is not running, the command warns that reconciliation is pending and exits successfully. The command exits non-zero when recording desired state fails or input is invalid. `pv link` also exits non-zero when hooks fail or its required reconciliation fails, as described in Project Hooks.

Desired-state commands wait for reconciliation only when their contract implies readiness, such as `pv setup` and explicit install/update commands. `pv unlink` and `pv link` without active setup hooks write desired state, request reconciliation, and return after the daemon accepts the job. With setup hooks, `pv link` waits for the accepted reconciliation job to succeed before running setup in the terminal.

Non-waiting commands such as `pv link --skip-hooks` exit zero once desired state is recorded and the daemon has accepted reconciliation, even if that reconciliation later fails. Waiting commands such as setup, install, update, and restart exit non-zero when their daemon job fails.

Install and update commands submit daemon jobs, stream progress over the socket, and exit when the job completes or fails. `pv php:update` requires a running daemon before it changes any installed PHP track.

`pv mysql:restart <track>`, `pv redis:restart <track>`, `pv mailpit:restart <track>`, and `pv rustfs:restart <track>` each submit a serialized daemon job for one installed, running track. PV warns that every Project and worktree using that track will be disconnected, stops it using its usual stop policy, and waits for the replacement to become ready. A stopped or uninstalled track or a duplicate request for a queued or running restart is refused before another job is recorded. If PV intentionally stops or removes the track while the job waits, the restart completes as skipped with no diagnostic coverage. The backing resource and PHP worker restart commands require a running daemon and suggest `pv daemon:restart` or `pv setup` when it is unavailable.

`pv update` updates the PV application, its independently versioned privileged helper, and all installed Managed Resource tracks. Resource-specific update commands, such as `pv mysql:update`, update only installed tracks of that Managed Resource.

`pv update` updates the application and helper before Managed Resources so the latest daemon owns resource update logic and manifest interpretation. It downloads only changed app/helper components, verifies each SHA-256 checksum and byte count, updates the registered helper before activating an app that requires it, installs changed release files under `~/.pv/bin/releases/<version>/`, atomically updates `~/.pv/bin/pv` when the app changed, coordinates daemon restart only for an app update, releases its update and daemon-job locks, and then runs a daemon-owned Managed Resource update job. If verification, helper lifecycle, binary replacement, daemon restart, daemon health, or startup migration health fails, `pv update` stops and reports the failure instead of continuing to Managed Resource updates.

If the PV application is already current, `pv update` still continues to the daemon-owned Managed Resource update phase in the same foreground process after releasing the update and daemon-job locks. If a newer PV application release is activated successfully, `pv update` re-execs the active `~/.pv/bin/pv` through an internal hidden continuation path before submitting the Managed Resource update job. The continuation path skips the app-update phase, does not reprint the `PV update` header or app-phase lines, validates that it is running from the installed active release layout, and submits only the daemon-owned Managed Resource update phase.

`pv update` does not prompt for confirmation before applying available PV application or Managed Resource updates. Running the command is the explicit user intent to update. Safety comes from checksum verification, atomic release installation, rollback, and non-destructive data handling.

`pv update --check` refreshes the PV app update manifest and Managed Resource artifact manifest, reports PV application and privileged-helper availability, reports updates for installed Managed Resource tracks, and exits without applying changes. It checks the app and helper even when no Managed Resources are installed.

`pv update --check` exits zero when the update check succeeds, even if updates are available. It exits non-zero only when the check itself fails.

`pv update --check` requires the PV daemon to be running. If the daemon is not available, it fails with a clear message suggesting `pv daemon:restart` or `pv setup`.

`pv update --check` is read-only and does not retain either lock for the duration of the check. At its CLI and daemon preflight boundaries, it fails clearly if a foreground self-update owns `update.lock` instead of waiting during the daemon transition.

`pv update --check --json` is supported in v1 and reports machine-readable PV application update availability plus installed Managed Resource track update availability. Non-check update progress does not need JSON output in v1.

`pv update --check` reports both PV application update availability and Managed Resource update availability when possible. If Managed Resource update metadata requires a newer PV application version, the check reports the available PV application update and clearly marks Managed Resource update availability as blocked until PV is updated.

The plain `pv update` output is quiet and phase-based. Successful examples are:

```text
PV update
Privileged helper: current 1.0.0 (protocol 1)
PV application: updated 0.1.0 -> 0.2.0
Daemon restarted and healthy
Managed Resources: updated 3 artifact(s)
Managed Resources reconciled: <daemon summary>
```

```text
PV update
PV application: current 0.2.0
Privileged helper: current 1.0.0 (protocol 1)
Managed Resources: current
```

```text
PV update
PV application: current 0.2.0
Privileged helper: current 1.0.0 (protocol 1)
Managed Resources: none installed
```

Pre-activation failures print `PV update` to stdout when the command has started, one specific `error: ...` line to stderr, and no rollback message. `--json` remains valid only with `--check`; bare `pv update --json` remains invalid.

The plain `pv update --check` output is:

```text
PV application: current 0.1.0
Privileged helper: current 1.0.0 (protocol 1)
Managed Resources:
  none installed
```

When an application update is available, the first line is `PV application: update available <current-version> -> <latest-version> (<platform>)`. When the app update check cannot select an asset for the current platform, the first line is `PV application: unavailable <current-version> (<reason>)`. App manifest parse, compatibility, fetch, and cache errors are check failures, not availability statuses, so the command exits non-zero and reports the error on stderr.

The helper line follows the app line as `Privileged helper: current <version> (protocol <protocol>)`, `Privileged helper: update required <current-version> -> <latest-version> (protocol <protocol>)`, or `Privileged helper: unavailable (<reason>)`. An older app manifest cannot repair a missing or protocol-mismatched helper and reports that no applicable helper repair exists.

Installed Managed Resource tracks are listed one per line as `  <resource> <track>: <status> <details>`. Status values are `current`, `update available`, `blocked`, `failed`, `revoked`, and `unavailable`. `current` includes the installed artifact version. `update available` includes `<current-artifact-version> -> <latest-artifact-version>`. `blocked` includes the same reason as the update when a resource or track is missing, no artifact is installable on the current platform, or the manifest requires a newer PV. `failed` includes the installed artifact version and validation error when the recorded release or its current pointer is missing or invalid. `revoked` is used when the currently installed artifact is explicitly revoked in the refreshed artifact manifest; it includes the installed artifact version, revocation reason, and the replacement artifact version when one is available. When a blocker prevents selecting a replacement, the check keeps the revoked status and explains the blocker. `unavailable` is used for per-track metadata problems such as ambiguous artifact selection; it includes the installed artifact version and the reason. If the newest candidate in the refreshed artifact manifest is revoked but a non-revoked fallback exists, output keeps the normal `current`, `update available`, or `revoked` status and appends `; newest <revoked-artifact-version> revoked: <reason>`.

`pv update --check --json` writes this command-specific object to stdout on successful checks:

```json
{
  "app": {
    "status": "current",
    "current_version": "0.1.0",
    "latest_version": "0.1.0",
    "platform": "darwin-arm64",
    "asset": {
      "url": "https://downloads.prvious.test/pv/0.1.0/pv-darwin-arm64",
      "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "size": 12345678
    },
    "helper": {
      "status": "current",
      "current_version": "1.0.0",
      "latest_version": "1.0.0",
      "current_protocol_version": 1,
      "latest_protocol_version": 1,
      "url": "https://downloads.prvious.test/pv/0.1.0/pv-helper-1.0.0-darwin-arm64",
      "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      "size": 2345678,
      "reason": null
    },
    "reason": null
  },
  "managed_resources": [
    {
      "status": "update_available",
      "resource": "mysql",
      "track": "8.4",
      "current_artifact_version": "8.4.0-pv1",
      "current_artifact_path": "/Users/me/.pv/resources/mysql/8.4/releases/8.4.0-pv1",
      "latest_artifact_version": "8.4.1-pv1",
      "current_revocation": null,
      "latest_revocation": null,
      "blocked_by": null,
      "reason": null
    }
  ]
}
```

The JSON `app.status` values are `current`, `update_available`, and `unavailable`. `latest_version` and `asset` are `null` only for `unavailable`. `app.helper` is present when a platform asset was selected and contains its own `status`, current/latest version, current/latest protocol, URL, checksum, size, and nullable reason. Helper status values are `current`, `update_available`, and `unavailable`; current identity fields are null when the helper cannot report them, and `reason` explains `unavailable`. The JSON Managed Resource `status` values are `current`, `update_available`, `blocked`, `failed`, `revoked`, and `unavailable`. `current_artifact_version`, `current_artifact_path`, `resource`, and `track` always identify the installed track. `latest_artifact_version` is `null` when PV cannot select an installable latest artifact, the manifest requires a newer PV, or installed-release validation fails. `current_revocation`, `latest_revocation`, and `blocked_by` are nullable objects. Revocation objects contain `artifact_version` and `reason`. `blocked_by` contains `minimum_pv_version` and `current_pv_version`. `reason` explains a failed track, an unavailable track, a blocker without a `blocked_by` version requirement, or a blocker for a revoked track.

The daemon protocol adds a read-only `managed_resource_update_check` request:

```json
{
  "protocol_version": 4,
  "command": "managed_resource_update_check"
}
```

The daemon response is a normal response line with `status: "ok"` and an `update_check` object:

```json
{
  "type": "response",
  "protocol_version": 4,
  "status": "ok",
  "message": "Managed Resource update check completed",
  "update_check": {
    "managed_resources": [
      {
        "status": "current",
        "resource": "redis",
        "track": "8.8",
        "current_artifact_version": "8.8.0-pv1",
        "current_artifact_path": "/Users/me/.pv/resources/redis/8.8/releases/8.8.0-pv1",
        "latest_artifact_version": "8.8.0-pv1",
        "current_revocation": null,
        "latest_revocation": null,
        "blocked_by": null,
        "reason": null
      }
    ]
  }
}
```

The daemon returns all installed Managed Resource tracks, including current tracks, not only tracks with available updates. If the artifact manifest requires a newer PV version, the daemon still returns all installed tracks from local state and marks each one `blocked` with `blocked_by`. For a compatible manifest, PV checks that each installed track has its recorded release and points to it before assessing the track’s update. A track with only artifacts requiring a newer PV reports the minimum version. A PHP or FrankenPHP update is available only when its installed members pass validation and the pair has a selectable common PHP patch. The check names any member that fails validation or has no candidate. Per-track failures and blockers still let the check report all other tracks. Global refresh failures other than manifest incompatibility, such as network failure with no usable metadata, return a normal daemon error response and make the command fail.

PV does not auto-check for updates in the background. Update-related network checks happen only when users run `pv update`, `pv update --check`, setup/install commands that need manifests, or explicit install/update commands for Managed Resources.

Resource-specific update commands do not support `--check` in v1. Update preview is available only through top-level `pv update --check`.

PV application self-update metadata comes from a PV app update manifest that is separate from the Managed Resource artifact manifest. The app update manifest includes PV application version metadata, platform-specific download URLs, SHA-256 checksums, and compatibility fields needed by the self-updater.

Each channel names a single PV app release, including the matching privileged helper for every platform. Beta and stable use the same numeric versions. A rejected version is never reused.

```json
{
  "schema_version": 2,
  "channel": "stable",
  "version": "0.2.0",
  "minimum_pv_version": "0.1.0",
  "published_at": "2026-06-11T12:00:00Z",
  "assets": [
    {
      "platform": "darwin-arm64",
      "url": "https://downloads.prvious.test/pv/0.2.0/pv-darwin-arm64",
      "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "size": 12345678,
      "helper": {
        "version": "1.0.0",
        "protocol_version": 1,
        "url": "https://downloads.prvious.test/pv/0.2.0/pv-helper-1.0.0-darwin-arm64",
        "sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        "size": 2345678
      }
    },
    {
      "platform": "darwin-amd64",
      "url": "https://downloads.prvious.test/pv/0.2.0/pv-darwin-amd64",
      "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      "size": 12345678,
      "helper": {
        "version": "1.0.0",
        "protocol_version": 1,
        "url": "https://downloads.prvious.test/pv/0.2.0/pv-helper-1.0.0-darwin-amd64",
        "sha256": "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
        "size": 2345678
      }
    }
  ]
}
```

`schema_version` must be `2`; other schema versions fail as unsupported rather than being partially interpreted. `channel` must match the selected channel, `stable` or `beta`. `version`, `minimum_pv_version`, and helper `version` use PV's simple version identity, `major.minor.patch` with no leading zero components. `minimum_pv_version` is the minimum currently installed PV application version that may apply this release; if the running PV binary is older than that value, self-update manifest parsing fails clearly and tells the user that a newer PV parser is required.

`published_at` must be an RFC 3339 timestamp for the PV application release. Each entry in `assets` describes a native PV application binary and separate native helper binary for one exact target platform. App update metadata recognizes `darwin-arm64`, `darwin-amd64`, `linux-amd64`, and `linux-arm64`; `any` is not valid. Helper `protocol_version` is a positive integer versioned independently from the app and helper release versions. Each `url` must be HTTPS, include a host, and include a non-empty final path segment that is not `.` or `..` and does not contain backslashes. Each `sha256` must be a 64-character hexadecimal digest, normalized case-insensitively by the parser. Each `size` must be a positive byte count.

The manifest must contain at least one asset and must not contain duplicate assets for the same platform. Selecting the current platform returns the matching asset for the current target platform. If the current target platform is missing, selection fails clearly instead of falling back to another platform.

PV reads `https://blob.pv.prvious.dev/channels/<channel>/app.json` and `resources.json` from the same channel. Each file identifies its channel. A channel change never installs an older app or Managed Resource. When the selected channel is behind, keep the installed release until a newer one is available. Update checks only offer replacements that PV can apply without downgrading either member of a PHP pair. Selecting PHP or installing Composer can reuse a working installed pair ahead of the channel.

Owner installations rely on HTTPS for the PV app update manifest. The app update manifest format should allow signatures to be added later without breaking compatibility.

For `pv update`, the CLI fetches the PV app update manifest and performs PV binary self-update before handing Managed Resource update work to the daemon. The daemon owns Managed Resource manifest refresh, install, update, and runtime reconciliation through a mutating `RunJob` request with `kind = "update"` and `scope = "system"`.

The mutating PV application phase runs in the foreground `pv update` process. The foreground process activates the new `~/.pv/bin/pv` symlink when needed, restarts the daemon, waits for daemon health, reports success or rollback, and releases the update and daemon-job locks before Managed Resource work begins. App-current continuation submits the daemon update job from the same process. App-updated continuation re-execs the active `~/.pv/bin/pv` into a hidden internal continuation path so the newly active CLI/protocol submits the daemon update job.

The PV application update phase runs in this order:

1. Print `PV update`.
2. Acquire `~/.pv/run/update.lock`, then `~/.pv/run/jobs.lock`.
3. Validate the installed active release symlink and running version.
4. Validate or normalize the PV-owned LaunchAgent to `~/.pv/bin/pv daemon:run`.
5. Fetch and parse the PV app update manifest.
6. Compare the app version plus installed helper version/protocol with the selected platform asset. If both are current, report current, release both locks, and continue to the Managed Resource phase in the same process.
7. Download and verify only the changed components. For a combined app/helper update, store the checksummed helper and its user-owned version, protocol, and checksum metadata beside the target app release, then install or replace the root helper before app activation. For a helper-only update, install and lifecycle-probe the root helper from the command-scoped download first, then promote the helper plus metadata into the current release; promotion failure restores both the previous registered helper and release files. `pv setup` uses the active release metadata for later helper repair. A helper lifecycle failure stops before app activation.
8. Install and activate the newer app release when its version changed.
9. Capture the verified daemon identity, tolerantly boot out the validated PV-owned LaunchAgent, and wait up to 10 seconds for that exact daemon to exit before bootstrap, without submitting `reconcile system`. If the initial capture found no daemon, repeat the capture after bootout to find a daemon that published its identity during unload. Stale LaunchAgent replacement during enable or restart uses the same wait. A timeout prevents replacement startup. On macOS, PV then stops the Gateway, so launchd can open fresh sockets on ports 80 and 443 (see Low Ports); these transitions preserve every other managed runtime.
10. Wait for daemon health.
11. Release both locks and re-exec the active `~/.pv/bin/pv` into the internal Managed Resource continuation.

The two locks cover the network fetch, binary swap, and daemon transition. `pv update` does not enqueue `reconcile system` or `update system` while it holds them. The Managed Resource update job is submitted only after the foreground app phase releases both locks or after the re-execed continuation starts.

If the PV application and helper are already current, top-level `pv update` reports both current and continues to the daemon-owned Managed Resource update phase without download, reinstall, reactivation, or daemon restart. A helper change ships with an app release. If the installed helper is already current, the update leaves it running without requesting administrator authentication.

Top-level `pv update` covers all installed Managed Resource tracks, including tracks that no linked Project uses. When an intact installed track has no installable artifact, PV reports it as blocked with the reason, keeps its installed version, and continues updating other tracks. A blocked track alone does not cause the update to fail.

The daemon `update system` job refreshes the Managed Resource artifact manifest once for the whole top-level Managed Resource phase, including when no Managed Resource tracks are installed. All installed-track update decisions in that phase use the same refreshed manifest snapshot. The job considers installed PHP/FrankenPHP tracks as paired update groups, then Composer track `2` when installed, then backing service tracks in deterministic canonical order. It updates only installed tracks within their existing tracks, does not install manifest defaults just because they exist, does not install tracks that are only demanded by Project config, and does not rewrite Project config.

After one or more Managed Resource artifacts change, the daemon update job runs system reconciliation before reporting success so running updated resources restart or continue under existing runtime ownership rules. If no tracks changed, the job may skip heavier runtime restart work and report the blocked tracks, `current`, or `none installed`. If reconciliation fails after artifacts were updated, the update job fails and reports the reconciliation/runtime failure. If an updated PHP track prevents a worker from being configured, validated, or started, `pv update` and `pv php:update` restore the previous PHP and FrankenPHP releases together and reconcile again. If the update manifest revokes either previous release, PV leaves the new pair installed and reports why it could not restore the old pair. A worker still serving the previous release keeps running. Unrelated successful updates stay in place. The command reports the original failure and any failure during recovery.

For `pv update --check`, the CLI fetches the PV app update manifest and computes PV application update availability, then asks the daemon to refresh the Managed Resource artifact manifest and report installed Managed Resource track update availability.

User-facing `pv update` only performs PV application self-update when PV is running from the installed active release layout. Before mutation, `~/.pv/bin/pv` must be a symlink to `releases/<version>/pv`, that symlink target must exist and be a file, and the symlink version must match the running PV application version. If any precondition fails, `pv update` fails before download or activation and does not repair the layout by copying `current_exe()`.

PV application update is version-driven. If the manifest app version equals or is lower than the running version, it does not download, reinstall, or reactivate that app version. For an older app manifest, PV accepts only a strictly newer helper on the already-running protocol; it never downgrades a helper or uses the older manifest to repair a missing/protocol-mismatched helper. Downgrades are out of v1 scope.

Installed and self-updating PV uses the stable active symlink as the LaunchAgent program path: `~/.pv/bin/pv daemon:run`. During update preflight, a PV-owned stale LaunchAgent plist is normalized to that stable path. After every actual app release activation, PV reloads the validated PV-owned launchd job with a tolerant bootout and a bootstrap, so launchd resolves the active symlink again and uses the current `ProgramArguments`. The bootstrap also starts the daemon. PV doesn't kickstart it afterwards: `kickstart -k` would kill the daemon that just started, and launchd starts a job only once in 10 seconds, so every site would stay down that long. This reload is required whether the plist was already current or was normalized during preflight. If post-activation health fails, rollback restores the previous active symlink and repeats the same bootout/bootstrap sequence before checking daemon health. A missing LaunchAgent fails before activation with guidance to run `pv setup` or `pv daemon:enable`. A non-PV-owned LaunchAgent fails before activation and is left unchanged. If LaunchAgent normalization succeeds but the manifest says the PV application is current, `pv update` exits zero without restarting or reloading the daemon.

PV app and helper downloads use freshly created command-scoped temporary files under `~/.pv/downloads/`; an existing path is never reused or truncated. While streaming each response, PV computes SHA-256 and counts bytes. After the stream completes, PV verifies byte count and digest against the selected manifest component. Verification failure deletes the temporary file, fails before activation, and leaves the active release unchanged. Successful installation stores the binaries in the selected release directory, then removes the temporary downloads; v1 does not introduce a persistent app-component download cache.

PV self-update keeps the previous PV application binary and helper candidate for rollback. If the updated binary cannot restart the daemon and report healthy, `pv update` restores the previous app and helper identities, restarts the daemon again, and reports that the app update was rolled back. If no helper was registered before the update, helper rollback removes the newly registered helper. A daemon protocol mismatch during the post-activation health check means the newly activated daemon is running with a newer protocol and is not by itself a rollback reason; subsequent user commands run through the newly active `~/.pv/bin/pv` binary.

PV application rollback applies only to PV app update failures or post-update daemon health failure. If the PV app self-update succeeds but later Managed Resource updates fail, PV keeps the newer app binary installed and reports the Managed Resource update failure.

PV applies database migrations after swapping to the new PV binary and restarting with that binary. The new binary owns its embedded migrations; rollback remains safe because migrations are required to be backward-compatible with the immediately previous PV version.

If the new PV binary's database migration fails during self-update, `pv update` rolls back to the previous PV binary, restarts the daemon with the previous binary, and reports the migration failure. Transactional migrations should leave `pv.db` unchanged on failure.

The daemon writes a minimal startup failure marker at `~/.pv/run/daemon-startup-error.json` when startup fails before it can serve health. A marker has `kind` set to `migration_failed` for `StateError::MigrationFailed` and `StateError::MigrationNameMismatch`, or `startup_failed` for other daemon startup errors, plus a user-facing `message`. The daemon removes any stale marker on successful startup before it serves health. `pv update` clears stale marker content after the old daemon has exited and before the updated one can start, and reads this marker only after post-update daemon health wait fails; missing or malformed marker content falls back to a generic daemon health failure. Failure to publish the daemon process record after listener startup also writes this marker after cleanup, preserving the publication error and any cleanup failure.

`pv update` does not create an extra `pv.db` backup before every PV application self-update. The embedded migration system creates a timestamped backup only when migrations are about to run.

PV application self-update restarts the daemon/control plane but does not stop currently running Gateway, Project-serving workers, or backing Managed Resource processes before swapping the PV binary. The updated daemon automatically schedules startup System reconciliation to apply current desired state, adopting running runtimes through their monitors. A monitor never re-executes its binary after startup, so pruning an older release does not affect it. PV 0.2.6 is the only release that moves runtimes PV started before monitors, which it tracked by pid files, onto monitors. Later releases set `minimum_pv_version` to at least 0.2.6, so `pv update` cannot skip that step. The release workflow defaults to 0.2.6 and rejects any lower value.

App rollback is attempted after activation was attempted. Helper rollback is also attempted when helper replacement itself fails, before any incompatible app can be activated. If daemon startup, daemon health, or migration health fails after activation and rollback succeeds, stdout reports `PV application: update failed; rolled back to <previous-version>` and stderr reports the original failure. A generic daemon health failure is reported as `daemon did not become healthy after update`; migration failure is reported as `database migration failed after update: <message>`.

If restoring the previous active symlink fails, stdout reports that rollback failed and stderr includes both the original failure and the symlink restore failure. When the update replaced the helper, PV attempts to restore the previous helper state—reinstalling the previous helper or removing the newly registered helper—only when the previous app release is active after the rollback attempt. If the previous app release is not active, PV keeps the updated helper and retains its rollback candidate for repair. If the previous symlink is restored but daemon restart or health after rollback fails, stdout reports that the previous app release was restored, stderr includes the original failure, says daemon restart after rollback failed, and suggests `pv daemon:restart` or `pv setup`. After the previous symlink is restored, PV attempts to remove the failed new release directory even if daemon restart after rollback fails; cleanup failure is a warning, not the primary result.

If reactivating the previous release reports an error but the active symlink already names that release, PV restores the previous helper and attempts to restart the daemon. Because the symlink update was not confirmed durable, rollback still reports failure and retains both the failed application release and helper rollback candidate for repair.

PV uses OS-level advisory filesystem locks. `~/.pv/run/update.lock` protects foreground self-update and the daemon transition. `~/.pv/run/jobs.lock` protects the daemon mutation queue. `pv update` acquires `update.lock` and then `jobs.lock` before changing the application or daemon; the daemon queue acquires only `jobs.lock` and never waits while holding `update.lock`. Ordinary mutating CLI preflight checks only `update.lock`, so an active daemon reconciliation does not reject unrelated intent recording. Direct foreground Managed Resource install, update, and PHP selection commands refuse to start while `jobs.lock` is held, then download without it, so the daemon keeps working. Once the download is done they wait for a running job, hold `jobs.lock` through artifact and related selection mutations, and release it before submitting daemon reconciliation. Once startup reconciliation begins running, daemon shutdown waits for it to finish so blocking installation work retains the jobs lock through completion. Startup waiting for the jobs lock remains cancellable.

The external `~/.pv-runtime-lifecycle.lock` admits foreground mutations and short daemon bootstrap with shared ownership. Shared admission opens an existing lock file read-only, so it works where the home directory is read-only. PHP and Composer shims hold shared admission during initialization and release it before executing PHP. `pv link` holds it except while each hook list runs, then reacquires it; if disable or uninstall owns admission at that point, link exits non-zero without recording state or contacting the daemon. Disable and uninstall hold it exclusively until shutdown and removal finish, including removal of `~/.pv` itself. Uninstall acquires it after prune confirmation and before the helper lifecycle lock. Declining confirmation or refusing a noninteractive prune creates no lifecycle lock file.

Contention errors describe the active coordination lock and its backing path. Persistent lock files are not themselves evidence of contention: they may remain after the owning process exits, and unlocked stale files do not block work. Active OS locks are released automatically when their owning file handles close.

While `update.lock` is held, mutating commands that perform the update preflight fail clearly instead of waiting. While `pv update` owns `jobs.lock`, the daemon rejects direct mutation requests rather than queueing them behind the foreground update. Read-only commands may still run against the previous daemon during the pre-activation update phase.

After a successful PV application self-update, PV keeps the current app release plus one previous app release under `~/.pv/bin/releases/`. Older app releases are pruned. Pruning never removes the active release or the previous rollback release. If pruning fails after a successful app update and healthy daemon restart, `pv update` exits zero and reports the cleanup failure as a warning on stderr.

To roll back a reinstall, set `version` to a previous release still present under `~/.pv/bin/releases/`. Clear the generated shell exports before switching releases so new shells ask the active executable for its settings. Then restore the previous helper and restart the daemon.

```sh
rm -f "$HOME/.pv/bin/env.sh" "$HOME/.pv/bin/env.fish" &&
  ln -sfn "releases/$version/pv" "$HOME/.pv/bin/pv" &&
  "$HOME/.pv/bin/pv" setup --no-path
```

`pv restart` asks the daemon to restart all currently running PV-managed runtime processes, including the Gateway, Project-serving workers, and running Managed Resource processes, then reconcile desired state. Desired-but-stopped runtime processes are started during that reconciliation. It streams progress and exits when restart/reconciliation completes or fails. `pv daemon:restart` is the lower-level command for restarting the daemon/LaunchAgent itself.

`pv restart` may restart daemon-owned runtime tasks such as the internal DNS resolver without restarting the daemon process itself. If DNS repair requires privileged system config changes, PV reports repair required instead of mutating privileged config in the background.

If `pv restart` is run while the daemon is not running, it fails with a clear message suggesting `pv daemon:restart` or `pv setup`.

Managed Resource list commands, such as `pv php:list` and `pv mysql:list`, list installed tracks by default. For backing Managed Resources, list output shows whether each track is running, its assigned port when running, and linked Project usage counts. It does not show secrets.

`pv php:list` marks the global default PHP track and may show Project usage counts for each installed track.

PV supports Managed Resource aliases for ergonomics: `pg` for Postgres, `mail` for Mailpit, and `s3` for RustFS. Command help output and documentation show canonical resource namespaces first, such as `postgres:*`, while documenting aliases as secondary.

The canonical Managed Resource name is `postgres` for commands, filesystem paths, Project config storage, and internal state. Project config accepts registered Managed Resource aliases, including `postgresql`, and normalizes them to canonical names.

Project config, command namespaces, filesystem paths, and internal state use canonical lowercase Managed Resource names: `mysql`, `postgres`, `redis`, `mailpit`, and `rustfs`. Prose may use display names such as MySQL, Postgres, Redis, Mailpit, and RustFS.

Managed Resource uninstall commands stop the track and delete its installed binaries. Its data, credentials, settings and logs stay, as does the Composer home, unless `--prune` is provided. PV deletes files only after confirming that none of its services or workers run from them. The daemon does this in the next system reconciliation. A failure is reported, retried by the next one, and doesn't hold up other tracks or Projects. Reinstalling a track before its data is deleted keeps that data whole, never partly deleted.

`--prune` asks for an interactive confirmation that defaults to No. `--force` skips it, except when linked Projects still use the track: PV then names them, asks anyway, and refuses without a terminal. RustFS data created after a prune gets a new secret key.

PV refuses to uninstall a Managed Resource track currently needed by a linked Project unless `--force` is provided. Without it, PV also keeps a PHP track that still serves a Project whose switch to another track failed. Forced uninstall stops the track, marks affected Projects failed or pending, and leaves other Projects working. Projects on that PHP track are then no longer served. Reconciliation preserves explicit removal intent and reports a removed-track error while Project config still demands the track.

`pv uninstall` is safe by default. It stops and unregisters the LaunchAgent, removes `/etc/resolver/test`, removes PV local CA trust, removes PV's Linux port setting, deregisters and removes the root helper, removes the PV-managed `PV ENV` shell profile block when present, stops PV-managed processes, and removes PV app binaries, shims, runtime metadata, sockets, generated configs, served folder markers, and installed Managed Resource binaries. Helper removal cleans the exclusively PV-owned system support directory, including interrupted work files. macOS may request administrator authentication when helper artifacts exist; an installation created with `--no-setup` does not prompt merely to remove an absent helper. Before editing a shell profile during uninstall, PV creates a backup.

By default, `pv uninstall` preserves logs, `pv.db`, certificates, Composer home/cache, Managed Resource data, credentials and settings, and Project `.env` blocks. After PV is installed again, `pv setup` reinstalls the tracks it had, and they use what was kept. A track the user had uninstalled stays uninstalled. `pv uninstall --prune` removes all PV-owned state under `~/.pv` and PV-owned system integration files/trust. Prune deletes local PV-owned data trees rather than attempting logical cleanup inside Managed Resources first. Shell profile backups created by PV are user safety artifacts and are not removed by `--prune`. `--prune` asks for an interactive confirmation that defaults to No, unless `--force` is also provided.

## Filesystem Layout

PV stores machine state and installed assets under `~/.pv`:

```text
~/.pv/
  pv.db
  bin/
    releases/
  run/
  logs/
    hooks/
  downloads/
  config/
  certificates/
  served/
  composer/
  resources/
    caddy/
    php/
    frankenphp/
    composer/
    mysql/
    postgres/
    redis/
    mailpit/
    rustfs/
```

Any change to the layout of PV's home folder must ship with a daemon startup migration that moves existing files to their new locations.

PV enforces user-only filesystem permissions. `~/.pv` should be `0700`; sensitive files such as `pv.db`, CA private keys, and generated secret material should be `0600`.

PV detects unsafe permissions on user-owned files under `~/.pv`. Foreground repair commands such as `pv setup` may repair permissions; daemon startup records repair-required status when it cannot safely repair in the background. `pv doctor` remains strictly read-only and suggests repair commands instead of mutating state.

PV changes the mode of a PV-owned file or directory only when it differs from the expected mode. Commands that only read state, `pv list`, `pv project:env`, `pv open` and the PHP and Composer shims, open an existing, fully migrated `pv.db` read-only; a missing or outdated database is created or migrated as for any other command. Where PV may not write that state, they fail with an error that says so and suggests running `pv list` once outside the sandbox, instead of a filesystem or SQLite error. Together these let them work where `~/.pv` and the home directory are read-only, as inside a coding agent's sandbox. `pv status`, `pv doctor`, `pv jobs` and `pv logs` already open `pv.db` read-only. Closing a read-write connection checkpoints the WAL and truncates `pv.db-wal` to zero bytes, unless another connection is inside a read transaction at that moment; a later close catches up. When the last connection closes, PV keeps `pv.db-wal` and `pv.db-shm` instead of letting SQLite delete them, because a read-only connection that cannot create those files can open the WAL database only while they exist.

`pv setup` repairs unsafe permissions on PV-owned user-local files automatically and reports what changed.

`resources/` owns PV-managed binaries, versions, and resource-specific runtime/data layout. `bin/`, `run/`, `logs/`, `downloads/`, `config/`, `certificates/`, `served/`, `composer/`, and `pv.db` are top-level because they belong to PV itself rather than one Managed Resource.

Generated config files live under `~/.pv/config/`, with subdirectories for Gateway, resolver, and LaunchAgent config.

Generated config files are disposable outputs regenerated from `pv.db`, Project config, and the artifact manifest. They are not source of truth and may be overwritten during reconciliation.

During reconciliation and `pv restart`, the daemon regenerates and validates Gateway/worker configs before loading them through the Caddy admin API or starting a lifecycle-replacement process. If config generation or validation fails, PV keeps currently working processes running and reports the failure.

Gateway config validation uses the installed Caddy track `2` binary, while worker config validation uses the matching installed FrankenPHP binary. Each validates its generated Caddyfile before an admin load or lifecycle replacement. If validation fails, PV keeps the previous active config and process and surfaces the validation error in observed state and logs.

PV removes what it leaves behind when it is interrupted. Every System reconciliation, including the one at daemon startup, deletes unfinished downloads, unpacked artifacts, partly deleted directories, and temporary files older than one day. It deletes only names that PV gives to unfinished work, only inside PV's own directories, and never through a symlink inside them. Data directories, editable settings, and a helper rollback candidate kept for repair are left alone. A failed cleanup is logged and retried by the next System reconciliation. It never fails a job or daemon startup.

Generated Gateway/worker config writes are atomic. PV writes new config to temporary files, validates them, then atomically renames them into place so runtime processes never read partial config files.

PV keeps the previous active generated Gateway/worker config until the new config validates and `POST /load` accepts it. An API rejection restores the previous generated files while Caddy keeps the previous in-memory config active. Once a running process accepts a config through `POST /load`, PV keeps it: a later readiness failure marks the runtime for replacement instead of reloading the previous config. A freshly started process that never becomes ready is still stopped and its previous files restored.

PV v1 does not support user-editable Caddy snippets or custom Gateway/worker config. Generated Gateway and worker config is fully PV-owned.

`pv.db` is PV's only machine-owned source-of-truth store. PV avoids storing source-of-truth machine state in separate JSON or YAML files.

`pv.db` stores both desired state and observed state. Desired state records what PV should make true; observed state records the daemon's latest view of reality, including health, pending work, and failures.

PV enables SQLite WAL mode for `pv.db` to improve concurrent read/write behavior between CLI commands and the daemon. Transactions should stay short.

PV enables SQLite foreign key enforcement for every `pv.db` connection.

Observed state in `pv.db` stores the current/latest status only. Historical detail belongs in logs, not database event history, for v1.

PV writes structured JSONL logs under `~/.pv/logs/` for daemon, reconciliation, and Managed Resource events. CLI output remains human-readable.

Managed Resource process logs are split by resource and track, such as `~/.pv/logs/resources/mysql/8.0.log` and `~/.pv/logs/resources/redis/8.6.log`, because multiple tracks can run simultaneously.

PV rotates logs by size and retains a small fixed number of rotated files. PV v1 does not need compression or complex retention policy. Once no Project needs a PHP worker or Managed Resource track and it has stopped, PV deletes its logs that have not changed for one day.

CLI commands may write desired state directly to `pv.db`, including when the daemon is down. CLI and daemon code must use the same state library and SQLite transactions. When the daemon is running, commands notify it over the Unix socket after committing desired state changes.

Concurrent writes use SQLite transactions with a short busy timeout. If a command cannot acquire the write lock quickly, it fails with a clear message that PV state is busy.

The daemon accepts multiple reconciliation requests but runs reconciliation jobs one at a time in a queue for v1. Internal work inside a job, such as artifact downloads, may still run in parallel.

Daemon reconciliation job metadata and final status are persisted in `pv.db`. Live progress streaming is kept in memory. Every successful daemon startup schedules one System reconciliation through the mutation queue after listener and DNS health are available. If the previous daemon was interrupted mid-job, startup first marks those jobs failed or abandoned. Startup waits asynchronously for `jobs.lock` without blocking daemon health or recording a failed job for lock contention. Startup, ordinary System reconciliation, and System update jobs have distinct queue identities; repeated ordinary `reconcile system` requests received while startup is queued or running coalesce into at most one trailing ordinary reconciliation that rereads current desired state.

After self-update restarts the daemon, the startup System reconciliation may begin as soon as `jobs.lock` is released. If startup is already reconciling, CA migration waits for it to finish. The daemon applies available Managed Resource updates before reconciling changed artifacts or a pending CA replacement. An update with neither change needs no second reconciliation.

Once the daemon accepts a long-running job, the job continues even if the initiating CLI process disconnects. The CLI socket stream is a progress subscriber, not the owner of the work.

PV v1 does not support reattaching to an active job's progress stream. Users inspect active/recent work through `pv jobs`, `pv status`, and logs.

PV v1 does not support cancelling active daemon jobs. Jobs run to completion or failure; `pv daemon:restart` remains the blunt recovery option for stuck work.

When `pv daemon:restart` interrupts active jobs, PV marks those jobs abandoned or failed in job history. On startup, the daemon reconciles desired state again to repair any interrupted work.

On macOS, `pv daemon:restart` boots out the LaunchAgent, waits for the daemon to exit, stops the Gateway, then bootstraps it, so launchd starts the daemon and opens the Gateway's sockets again; `kickstart -k` alone would keep the old ones. `pv daemon:restart` waits for the LaunchAgent to restart, for the Unix socket to become available, and for the daemon to report healthy. If the daemon does not become healthy within 15 seconds, the command exits non-zero. After the daemon is healthy, it enqueues reconciliation and returns without waiting for full runtime reconciliation.

PV keeps a fixed recent daemon job history in `pv.db`, such as the last 100 jobs. Detailed history belongs in logs.

Filesystem watcher events are briefly debounced. Queued reconciliation requests are coalesced by scope where possible, and each job reconciles from current `pv.db` and Project config rather than stale event payloads.
Background Project reconciliation verifies that the Project remains linked before admission and again after waiting in the queue. A request for a Project removed before admission is discarded. An admitted job whose Project was removed while queued completes successfully as skipped with no diagnostic coverage. An explicit foreground request for a missing Project remains an error.

Reconciliation scopes are `system`, `project:<id>`, and `resource:<name>:<track>`. Whole-system setup/update uses `system`; Project config changes use `project:<id>`; explicit Managed Resource install/update work uses `resource:<name>:<track>`. If dependencies overlap in a way that is hard to isolate safely, the daemon may promote work to `system` scope. Project-to-System promotion is fail-closed: only explicit ownership or scope-proof uncertainty — an unprovable active process, fingerprint, or persisted identity — promotes. Invalid configuration, database, permission, filesystem, and substantive runtime errors remain visible and fatal instead of promoting.

Reconciliation records elapsed time per phase in the structured daemon log. Top-level phase timers run sequentially and never overlap one another, so their elapsed times sum within the job's total execution time. Resources additionally suppresses the per-operation records that its artifact work would otherwise time inside it, so that work is counted once by the phase that owns it. Artifact downloads still report live progress to the waiting command while Resources is open, but that progress is streamed rather than recorded as its own timed phase.

Project-scoped reconciliation applies a Project in two stages around the Resources phase. The first Project Apply validates Project config and records every Managed Resource the Project needs — its declared backing resources and its PHP/FrankenPHP pair. It may read cached artifact metadata to resolve a default or `latest` track, but it downloads and installs nothing; a failure there ends the job before Resources runs. Resources then installs the Project's declared installable backing-resource tracks, and owns the download progress reporting for that work; other desired artifacts are installed only by the conditional repair pass described below, under its gate. The final Project Apply reconciles the Project's resources and allocations, starts what the Project needs, and renders the Project environment.

A Project scope installs the installable Managed Resource tracks that Project declares, meaning those PV has a runtime adapter for. A declared track with no adapter has no artifact to install, so it is left to Project Apply, which tolerates it when its track env context is already seeded and otherwise records the failure. The Project scope then may run a system-wide repair pass, gated on the Project requesting optional PHP extensions and any desired Gateway runtime track being missing. That pass installs every desired track that is missing, so an unrelated missing artifact can still be installed by it and can still fail the Project's Resources phase. A `resource:<name>:<track>` scope for a backing service installs the named track's install set, while `caddy`, `php`, and `frankenphp` resource scopes reconcile the Gateway runtime instead of installing artifacts. Resources is reported as skipped when the scope needs no install work.

Whole-system reconciliation replaces the first Project Apply with a read-only Demand Discovery pass, so it normally proceeds through Demand Discovery, Resources, then Project Apply. Demand Discovery resolves every linked Project's demand without writing state; a Project whose demand cannot be resolved falls back to its last applied demand. Resources installs the discovered demand, retrying the install once before the apply when the first attempt fails, then discovers demand from Projects linked while it was running and installs anything they newly require. The final Project Apply is staged and cannot install: it reports a missing artifact instead of fetching it. The apply records per-Project failures instead of stopping, continuing with each linked Project.

At daemon startup, a download doesn't keep installed sites down. When something has to be installed, the startup reconciliation first applies the Projects that need none of it and starts the Gateway, then runs the whole pass above, which decides the job's result. Only a Project whose service didn't get ready in time isn't tried again: its failure stands. A Project that waits for the install keeps the site it last served, if it has one, and a new worktree stays held. PV skips this step when a waiting Project's hostname is directly under another Project's, because the parent's wildcard would answer for it.

A `resource:<name>:<track>` scope stages the same way around its own Resources phase: it records requirements, installs the scope's track when a runtime adapter provides it, reconciles the track's runtime and allocations, then applies the dependent Projects' environments. A dependent Project whose recorded demands no longer match its config, whose PHP identity changed, or whose established backing resource is unready keeps its failure and is skipped by the apply rather than rendered from a runtime another scope owns.

Because artifact download and installation belong to Resources, a failure while locating, downloading, or installing an artifact in that phase is attributed to Resources rather than to Project Apply. Resolving a default or `latest` track from cached artifact metadata happens in the first Project Apply, so a failure there is a Project Apply failure; otherwise a Project Apply failure means the Project's own configuration, resource application, or environment rendering failed. Project-scoped reconciliation reports Resources as skipped when no in-scope resource work is needed; whole-system reconciliation reports that pass as succeeded whether or not it had anything to install.

`~/.pv/bin/` contains the active `pv` application symlink plus PV-managed shims and symlinks. PV application self-update stores versioned app binaries under `~/.pv/bin/releases/<version>/pv` and atomically swaps the active `~/.pv/bin/pv` symlink to point at the selected release. Actual Managed Resource versioned binaries and assets live under `~/.pv/resources/`, which keeps upgrades and multi-version binaries easier to manage.

PV v1 exposes generic shims only. It does not create versioned shims like `php8.4` or `mysql8.0`; exact versioned binaries remain available under `~/.pv/resources/` for advanced use.

The `php` shim is Project-aware, similar to version managers such as `fnm` or `nvm`. When run inside a linked Project, it uses that Project's resolved PHP runtime identity. Outside a linked Project, it uses the global default PHP track without Project-level optional extensions.

Composer is split by responsibility: the Composer PHAR and version metadata live under `~/.pv/resources/composer/`, the Composer shim lives under `~/.pv/bin/`, and `~/.pv/composer/` is the user-facing `COMPOSER_HOME` for global packages and cache.

The Composer shim invokes the Composer PHAR through PV's `php` shim so Composer inherits Project-aware PHP selection. Inside a linked Project, Composer uses that Project's PHP runtime identity; outside, it uses the global default PHP track without Project-level optional extensions.

Composer uses the same artifact track model as other Managed Resources, but v1 exposes only one Composer track: `2`. PV installs and updates the latest non-revoked Composer artifact in the `2` track. Composer 1 compatibility is out of v1 scope.

Composer commands keep the user-facing UX simple in v1. `pv composer:install` resolves internally to Composer track `2` and does not accept a version argument while only one track exists. If Composer 3 or another supported Composer track is added later, PV may expose an explicit Composer version argument then.

PV does not package Composer as a platform-specific binary in v1. Composer remains a managed Composer 2 PHAR invoked through PV's `php` shim. For artifact lifecycle consistency, PV distributes Composer as a PV-owned `.tar.gz` artifact containing `composer.phar` and license metadata rather than downloading the raw PHAR directly.

Other Managed Resource CLI shims, such as `mysql`, `psql`, `redis-cli`, or `rustfs`, use global/default installed tracks in v1. They are not Project-aware. When multiple tracks are installed, these shims use the manifest default track if installed, otherwise the highest installed track according to manifest ordering. If the choice is ambiguous, the shim errors and lists installed tracks.

PV v1 has no global default commands for non-PHP Managed Resources, such as `pv mysql:default`.

Managed Resource data directories live inside the owning resource tree. For example, MySQL data lives under `~/.pv/resources/mysql/<version>/data/`.

Managed Resources that require initialized data directories, such as MySQL and Postgres, have an idempotent init step before process start. Reconciliation initializes missing per-track data directories and never reinitializes data that already exists.

Database-style Managed Resource initialization happens only when a resource track is first needed to run. `pv setup` installs default artifacts but does not initialize backing resource data directories unless a linked Project needs that track.

PV application releases are separate from Managed Resource artifact releases. The PV app update manifest is separate from the Managed Resource artifact manifest. Managed Resource artifacts are PV-owned rolling releases that can be rebuilt on their own cadence, such as weekly or when upstream dependencies change.

PV discovers available Managed Resource artifacts through a PV-owned remote artifact manifest. The manifest lists artifact metadata: resources, tracks, versions, platforms, download URLs, checksums, sizes, publication timestamps, default versions, manifest schema version, and minimum supported PV version. The manifest and artifact archives are published to PV-owned object storage/CDN endpoints, such as Cloudflare R2 behind a PV-owned HTTPS domain. PV does not scrape GitHub release asset names at runtime and does not hardcode artifact versions in the app binary.

The Managed Resource artifact manifest points only to PV-owned packaged artifacts, not raw upstream archives or local build recipes. PV never builds Managed Resource binaries on the user's machine during setup, install, update, or reconciliation.

The CLI and daemon use a separate cached artifact manifest for each channel. An offline switch never falls back to another channel's manifest. PV compares the installed artifact's publication time with the selected build, even when the selected manifest omits the installed version. This also prevents a fallback to an older build after a withdrawal.

The PV artifact release pipeline may either wrap suitable upstream binaries or build missing binaries from source, but it always produces a normalized PV artifact archive before publishing. For example, if Redis does not publish the macOS binary shape PV needs, the release pipeline builds Redis ahead of time and publishes the resulting PV-owned Redis artifact. The release pipeline is expected to run in hosted automation such as GitHub Actions, not on user machines.

Artifact recipes prefer wrapping official upstream binaries when those binaries pass PV's archive validation and smoke-test requirements. Recipes build from source when upstream binaries are unavailable, do not match PV's required build matrix, cannot be packaged to run from PV's installed resource layout, or fail PV's smoke tests.

Managed Resource artifact build recipes, scripts, patches, and expected archive layouts live in the PV repository, such as under `release/artifacts/`, so artifact production changes are reviewed with PV adapter and manifest compatibility changes. Deployment secrets and storage credentials stay in CI/provider configuration, not in the repository.

Artifact recipes may apply small versioned build or packaging patches when required for macOS portability, static-style PHP/FrankenPHP builds, PV-installed resource layout compatibility, or reproducible packaging. PV avoids long-lived behavior-changing forks of upstream Managed Resources. Any patch that changes runtime behavior rather than build/packaging behavior requires an explicit design decision before publication.

PV v1 keeps Managed Resource artifact build/release automation in the same repository and CI system as the PV application. A separate artifact-build repository is deferred until coordination or security needs justify the split.

Managed Resource artifact build and publication workflows are separate from PV application binary build and release workflows. Normal PV application CI/release does not rebuild Managed Resource artifacts. Artifact publication is an explicit release workflow with resource, track, upstream version, PV build revision, and target platform inputs.

Shared artifact release metadata validation and manifest generation are implemented in Rust as internal repository tooling, such as an `xtask` or `pv-release` crate. Resource-specific build recipes remain shell scripts because they mostly orchestrate upstream tools such as `configure`, `make`, `cmake`, `spc`, `go build`, `cargo build`, `codesign`, `otool`, and `tar`.

PV repackages even usable upstream binaries into a consistent artifact layout instead of exposing raw upstream archive layouts to the client. This keeps install, validation, rollback, and adapter behavior stable when upstream packaging changes.

Each Managed Resource artifact is distributed as a single `.tar.gz` archive per resource, track, upstream version, PV build revision, and platform. PV downloads one archive, verifies it against the remote artifact manifest, unpacks it into a temporary directory, validates the expected adapter-specific files, and then atomically installs it.

Each Managed Resource artifact archive expands into exactly one top-level directory named from the artifact identity, such as `redis-7.2.5-pv1-darwin-arm64/`. The archive must not place files directly at the extraction root.

Each Managed Resource artifact archive includes upstream license and notice files where required by the redistributed resource and bundled dependencies. PV v1 does not provide a dedicated licenses command.

License and notice validation happens in the artifact release pipeline, not in PV's client-side resource adapters. Runtime adapters validate files required to install and run the resource, while publication checks enforce licensing metadata before an artifact appears in the public manifest.

Managed Resource artifacts must run from PV's installed resource layout before publishing. Any shebang, rpath, install-name, or embedded path fixes happen in the release pipeline before final signing and checksum generation. User machines do not patch Managed Resource binaries during install.

Native recipe metadata requires `darwin-arm64`, `darwin-amd64`, `linux-amd64` and `linux-arm64`. Composer remains platform-independent with `any`. Source archives shared across platforms stay common inputs; recipes that wrap upstream binaries pin a source URL and SHA-256 for each platform.

Linux artifacts are built separately for each CPU architecture in the digest-pinned Ubuntu 22.04 builder from `scripts/linux/builder.Dockerfile`. Its glibc 2.35 baseline is the portability ceiling. Recipe validation checks every ELF file the way it checks Mach-O files: the CPU matches the target, no symbol needs a glibc newer than 2.35, bundled files depend only on bundled libraries, glibc, libgcc and libstdc++, and library search paths are `$ORIGIN`-relative. Archive validation rejects links. Linux binaries are not signed. Linux MySQL 9.7 uses upstream’s bundled static curl 8.14.1 to retain its server and client telemetry modules without external curl dependencies. macOS keeps its system curl selection. This is a narrow dependency-provider exception to shared build flags: Linux telemetry export uses HTTP/1.1 rather than HTTP/2. The artifact carries the bundled curl license, and its smoke test loads both telemetry modules.

Every native build must pass its archive and smoke checks before publication. On every system in Platform Scope, the published beta test installs PV, checks uninstall before setup, runs each available resource track’s smoke test from the installed files, and checks Project HTTPS and resource connectivity. Where stable exists, a linked PHP Project must still serve after updating to beta. Native checks cover DNS, trust, daemon restart and uninstall, including logout recovery on Linux.

Artifact recipes prove portability through archive layout validation, adapter-required file checks, the platform-specific Mach-O or ELF checks, and target-platform smoke tests. Binary or string scans are not a substitute for these checks.

For v1, PV ad-hoc signs Managed Resource Mach-O binaries in the release pipeline after any binary path fixes. Paid Developer ID signing and notarization for Managed Resource artifacts are deferred unless macOS Gatekeeper or quarantine behavior requires them for a reliable v1 install experience. Checksums are computed only after final signing and packaging. No correctness path may depend on the signing identity of PV or of any ancestor process.

The remote Managed Resource artifact manifest is the only manifest in v1. PV-owned artifact archives do not contain per-archive manifest files in v1; validation comes from the remote manifest plus the compiled-in resource adapter rules.

Published Managed Resource artifact archive URLs are immutable. Artifact object keys include enough identity to distinguish the resource, track, upstream version, PV build revision, platform, and content. If a published artifact is bad, PV publishes a new build revision and updates the manifest to point at the new artifact instead of replacing the existing object in place.

Managed Resource artifact identity includes both the upstream resource version and a PV build revision. For example, a Redis artifact may represent upstream Redis `7.2.5` with PV build revision `pv1`; if PV changes packaging, patches, build flags, or validation for the same upstream version, it publishes `pv2` rather than mutating `pv1`.

The artifact manifest stores upstream version and PV build revision as separate fields, such as `upstream_version` and `pv_build_revision`, plus a derived display/install identity such as `artifact_version: "7.2.5-pv1"`. Each artifact also records `published_at`, the timestamp when that artifact became installable through the public manifest. PV uses the separate version fields and `published_at` for update logic and diagnostics while showing the combined artifact version where concise output is useful.

The artifact manifest may include artifact provenance metadata such as upstream source URL, upstream checksum, applied patch identifiers, PV repository commit SHA, recipe path/version, build run ID, and build timestamp. Provenance metadata is for diagnostics, audit, and release operations; it is not a client-side build instruction set.

The artifact manifest does not define Managed Resource lifecycle behavior or resource-specific archive layout requirements. Install, start, init, readiness, allocation, reconciliation behavior, and required file/path validation live in PV's resource adapters because each Managed Resource has different lifecycle rules. For example, the Redis adapter knows it needs `bin/redis-server`, while the Postgres adapter knows it needs `bin/postgres`, `bin/initdb`, and supporting files such as `share/postgres.bki`.

PV resource adapters are compiled into the Rust binary. PV will not support plugin resource adapters; all control-plane and adapter behavior lives in the single `pv` binary. Managed Resources remain external binaries/artifacts managed by PV.

Each Managed Resource artifact declares its own minimum PV version. If a track only has active artifacts for newer PV releases on the current platform, the command reports `needs PV <version>; run pv update` with the lowest PV version that can install one of them. Other compatible artifacts in the same manifest remain installable. The resource manifest protects older readers by setting its version floor to the highest artifact minimum, capped at the first PV release that supports per-artifact minimums. The app update manifest keeps its manifest-wide minimum so an update can require an intermediate release.

A manifest version floor that the installed PV cannot meet is reported as an upgrade requirement. If a manifest format needs a breaking change, it gets a new address and the previous address remains available to installed clients.

Manifest incompatibility does not stop already-installed local runtime from working. Existing linked Projects, Gateway, DNS, installed Managed Resources, and desired state continue using local `pv.db` and installed artifacts. Only commands that need artifact metadata fail.

The artifact manifest defines resource-specific update tracks. Project config versions select a track, not necessarily a full upstream semantic version. `pv update` and resource-specific update commands update installed Managed Resources only within their existing tracks.

Examples: MySQL `8.0` tracks update within `8.0.x`, MySQL `8.4` tracks update within `8.4.x`, PostgreSQL `17` tracks update within `17.x`, and PostgreSQL `18` tracks update within `18.x`.

The initial v1 Managed Resource artifact track set is Caddy `2`; PHP/FrankenPHP `8.3`, `8.4`, and `8.5`; MySQL `8.0`, `8.4`, and `9.7`; Postgres `17` and `18`; Redis `8.8`; Composer `2`; Mailpit `1`; and RustFS `1`. Manifest defaults are Caddy `2`, PHP/FrankenPHP `8.5`, MySQL `8.4`, Postgres `18`, Redis `8.8`, Composer `2`, Mailpit `1`, and RustFS `1`. MySQL `8.0` is compatibility-only, not a default.

Install commands and Project config versions resolve to the latest artifact in the requested track. "Latest" means the compatible, non-revoked artifact with the newest `published_at` timestamp after platform selection. If two candidate artifacts for the same resource, track, and platform have the same `published_at`, the manifest is ambiguous and invalid. For example, `pv mysql:install 8.0` installs the latest available MySQL artifact in the `8.0` track.

`latest` is accepted as a version alias that resolves to the manifest's default track for that Managed Resource. PV stores the resolved track, not `latest`, so existing Projects do not float when manifest defaults change later.

If a Project config Managed Resource block omits `version`, PV treats the omitted value as the `latest` selector and resolves it to the artifact manifest's default concrete track before writing desired state. Existing Projects keep their internally stored concrete track when manifest defaults change later.

PV does not rewrite Project config to replace `latest` with the resolved track. The resolved track is stored internally in `pv.db` and shown in status/list output.

PV v1 supports track-based versions only. It does not support exact artifact pinning in Project config.

Projects attach to Managed Resource tracks. When PV updates an installed track to a newer artifact, Projects using that track automatically use the updated artifact.

When updating a running Managed Resource track, PV restarts it immediately as part of the explicit update command. If restart fails, PV preserves the previous artifact when possible and reports the failure.

PV saves the last valid artifact manifest. Setup, installs, and Project starts can use that copy after a network failure, server error, or unreadable response. PV reports the cause when it uses the saved copy.

`pv update` refreshes the artifact manifest every time. The top-level Managed Resource phase refreshes it once per run and uses that same snapshot for every installed-track decision, including the no-installed-tracks case. Update checks report a failure when PV cannot read the current manifest. They need fresh metadata to report update availability.

`pv setup` fails if it cannot fetch the artifact manifest and no cached manifest exists, because default Managed Resource installation cannot be planned without artifact metadata. Completed system integration steps remain in place and setup remains safe to rerun.

PV always verifies each downloaded Managed Resource artifact against the manifest-provided SHA-256 before unpacking or installing. If verification fails, PV deletes the bad download, fails the job, surfaces the error, and does not perform install/unpack side effects for that artifact.

Checksum verification failure is always a hard stop for the current operation. PV deletes the bad download, records expected/actual checksum details in logs, and does not continue past failed checksum verification.

When a Managed Resource download is interrupted, PV waits 300ms and asks for the remaining bytes. The checksum covers the whole file, including bytes received before the interruption. When the server sends the whole file again, PV skips the bytes it already has. If the server rejects the range or replies with the wrong starting byte, PV makes one final attempt from scratch. Partial downloads never carry over to another operation.

All requests, including a fresh start, count toward the limit of two attempts that add no bytes or five attempts in total. There is no overall time limit. A slow download finishes as long as data keeps arriving, and an attempt fails when the connection drops or goes silent.

Parallel artifact downloads are limited to 4 concurrent downloads. When a command and a daemon job, or two commands, need the same archive at once, one downloads it and the other waits for that file.

PV removes Managed Resource downloads after a successful install and expires leftover archives older than one day. A retry can reuse a leftover archive whose checksum still matches. Reinstalling a valid local release works without downloading it again.

Managed Resource installation is atomic. PV unpacks/installs into a temporary directory, verifies expected files, then renames into the final resource track location. If installation fails, PV deletes the temporary directory and leaves any previous installed version intact.

Each Managed Resource track separates immutable artifact releases from mutable data/config. For example, `~/.pv/resources/mysql/8.0/releases/<artifact-version>/` contains unpacked binaries/assets, `~/.pv/resources/mysql/8.0/current` points to the active artifact revision, and mutable data/config stays outside `releases/` under the track directory.

Managed Resource updates are atomic. PV installs the new artifact side-by-side, validates it, updates the track pointer only after validation succeeds, and keeps the previous artifact available for rollback if restart fails.

After a successful Managed Resource update, PV keeps the current artifact revision plus one previous artifact revision per track for rollback. Older non-current artifact revisions are pruned. Mutable data/config outside `releases/` is never pruned by update cleanup.

PV v1 relies on HTTPS trust for the artifact manifest itself plus SHA-256 verification for each downloaded artifact archive. PV v1 does not require cryptographic manifest signatures. The manifest format should allow signatures to be added later without breaking compatibility. A manifest can add another digest alongside SHA-256. Replacing SHA-256 or changing the archive encoding requires a new manifest format at a new address.

Public v1 should support separate Managed Resource artifacts for both Apple Silicon and Intel macOS: `darwin-arm64` and `darwin-amd64`. PV v1 does not use universal macOS Managed Resource artifacts. If build complexity blocks progress, Apple Silicon-only is acceptable for an initial preview, but not as the intended public v1 scope.

Managed Resource artifact recipes retain an explicit macOS deployment target of macOS 13.0 even though PV supports macOS 14 and newer. Keeping otherwise compatible artifacts runnable on macOS 13 does not make that operating system supported. Recipes must not silently inherit a newer GitHub runner deployment target, and raising an artifact deployment target requires a separate compatibility decision.

The artifact manifest may use `platform: "any"` only for truly portable artifacts that do not contain platform-specific binaries. Composer is the expected v1 `platform: "any"` artifact because PV packages `composer.phar` inside a PV-owned archive. Native Managed Resource artifacts use explicit platform values such as `darwin-arm64` or `darwin-amd64`.

When resolving artifacts, PV prefers an exact platform match over `platform: "any"`. PV uses `platform: "any"` only when no exact platform-specific artifact exists for the selected resource, track, and artifact version.

The artifact release pipeline should build and validate `darwin-arm64` and `darwin-amd64` artifacts on native macOS runners for each architecture when available. Cross-compilation is acceptable only for resources where target-architecture smoke tests prove the artifact works. For database/runtime artifacts such as Postgres, MySQL, and FrankenPHP, target-architecture validation is required before publication.

For macOS v1 artifacts, recipes rely on GitHub-hosted macOS runners plus recipe-managed build dependency setup rather than containerized builds. Recipes should pin build tool versions where practical. Homebrew may be used as a CI build-time dependency source, but published artifacts must not retain unmanaged Homebrew runtime dependencies or absolute Homebrew paths.

Maintainer-local macOS artifact builds also run natively on macOS. Docker is not a supported path for producing or validating macOS Managed Resource artifacts because it cannot exercise native Mach-O linking, signing, rpaths, or runtime behavior.

Linux artifact builds must use the shared builder definition under `scripts/linux/`, based on Ubuntu 22.04 pinned by digest, so glibc 2.35 is the runtime baseline for both `linux-amd64` and `linux-arm64`. Docker is the supported path for local Linux builds and tests. Each architecture builds and runs natively; Apple Silicon development uses ARM64 containers and amd64 validation uses native CI runners.

Linux system integration tests run in disposable systemd containers, separate from the builder.

The Real Artifact E2E workflow runs its Gateway, resource-matrix and runtime-contract suites on a native runner for the selected macOS or Linux architecture, defaulting to `darwin-arm64`. Privileged checks run in Test published beta.

Strict byte-for-byte reproducible Managed Resource builds are not a v1 requirement. Artifact recipes should still record provenance and pin source/dependency/tool inputs where practical, but v1 does not block publication on deterministic rebuild verification.

The artifact release pipeline must pass adapter-specific smoke tests before publishing a Managed Resource artifact. Redis starts `redis-server`, checks `redis-cli ping` returns `PONG`, and stops cleanly. Postgres runs `initdb`, starts `postgres`, runs `psql SELECT 1`, and stops cleanly. MySQL initializes a temporary data directory, starts the server, connects as admin, runs `SELECT 1`, and stops cleanly. Mailpit starts the server, checks the HTTP UI and SMTP port bind, and stops cleanly. RustFS starts the server, checks S3 API readiness, creates or lists a test bucket, and stops cleanly. FrankenPHP/PHP runs `php -v`, verifies the expected PHP version and required fixed extension set, serves a tiny PHP site through FrankenPHP over loopback, and stops cleanly. PHP extension validation verifies that every PV-required v1 extension is compiled into both standalone PHP and FrankenPHP; extra compiled extensions do not fail publication.

PV offers only artifacts named in the selected channel’s manifest. A beta release may add a single tested build to the catalog. Stable promotion requires an installable default for every resource on each supported target. Composer is portable. Optional tracks may support fewer targets.

A release uploads verified archives and their immutable release records before saving the complete manifest and replacing beta’s channel file. Stable uses the tested snapshot, even if beta has moved on. PV clients must never observe a half-written manifest.

To withdraw a build, list its identity and reason in `release/artifacts/withdrawn.toml`. Catalog publication takes the list from current `main`, including on retries. Removing the entry and refreshing the catalog restores the build. Git retains the history. Neither operation changes the original archive or release record.

PV retains artifact archives referenced by any still-supported artifact manifest version indefinitely. Unreferenced candidate artifacts, failed builds, and superseded artifacts that were never referenced by a published manifest may be pruned on a fixed retention window, such as 30-90 days. PV must not delete an artifact archive while an older supported manifest could still point to it.

The artifact manifest supports emergency artifact revocation with a reason. Fresh installs refuse revoked artifacts. Already-installed revoked artifacts may continue running so existing local development is not abruptly broken, but `pv status` and `pv update --check` warn clearly. `pv update` moves installed revoked artifacts to a non-revoked replacement when one is available.

If the newest artifact in a requested track is revoked, fresh install commands may fall back to the newest non-revoked artifact in the same track when the manifest explicitly lists that artifact as installable. PV warns that the newest artifact was revoked and identifies the installed fallback artifact. PV never falls back across tracks automatically.

MySQL, PostgreSQL, Redis, Mailpit, and RustFS run as shared machine-level Managed Resource instances per resource/track. Multiple tracks of the same Managed Resource can run simultaneously. PV v1 does not create isolated per-Project service instances.

PV runs MySQL with binary logging off because it provides neither replication nor binary-log backups. This lets ordinary database dumps with triggers and stored routines load without the extra privileges MySQL requires when binary logging is enabled. Each track allows 300 connections so parallel test suites across worktrees have room to run. For faster local commits, InnoDB writes the redo log at each commit and flushes it to disk about once a second. An OS crash or power loss can lose about a second of commits. MySQL defaults to UTC so database timestamps agree with Laravel’s default timestamps. When MySQL’s time zone tables are empty, PV fills them from the host’s zone data so sessions and `CONVERT_TZ()` can use named zones. A host without zone data still gets its databases; PV logs a warning and named zones stay unavailable, as on a stock MySQL install.

Backing Managed Resources bind only to IPv4 loopback (`127.0.0.1`) by default in v1.

Backing Managed Resources use TCP connectivity only in v1. PV does not expose Unix socket connection paths for Managed Resources in v1.

For backing Managed Resource env placeholders, `${host}` renders `127.0.0.1` in v1.

For Mailpit, SMTP host placeholders render `127.0.0.1`, while dashboard URL placeholders render a full HTTP URL using the assigned Mailpit UI port, such as `http://127.0.0.1:<ui_port>`. `${smtp_username}` renders the Project's slug, and `${smtp_password}` renders a dummy value because Mailpit accepts any password.

For RustFS/S3 env placeholders, `${endpoint}` renders the S3 API endpoint as a full URL such as `http://127.0.0.1:<port>`. `${url}` renders the browser/public object base URL when RustFS exposes one cleanly. Separate `${host}` and `${port}` placeholders may still exist when needed.

Managed Resource runtime data is version-scoped. For example, MySQL 8.4 data lives under `~/.pv/resources/mysql/8.4/data/`.

Managed Resources should behave like a fresh install from Homebrew, Postgres.app, or an official Docker image. PV changes defaults only to ease local development and leaves application configuration to the application. Changes must preserve application behavior, with two exceptions. PV may use UTC and speed up writes at the cost of losing recent writes in a crash, but it must never risk data corruption.

For Managed Resources other than the Gateway, the daemon assigns runtime ports by first trying the resource's conventional default port, then incrementing until it finds an available port. For example, MySQL may run on `3307` if `3306` is already used by a process PV does not manage.

A port is available when a bind with the runtimes' own socket options (`SO_REUSEADDR`) succeeds on both `127.0.0.1` and `0.0.0.0`. The second bind catches wildcard listeners that a loopback runtime would otherwise shadow. Ports held only by closing connections count as available.

Assigned backing Managed Resource ports are persisted in `pv.db` per resource track. PV reuses the same port across restarts when available. If the stored port is occupied by a non-PV process, PV chooses a new free port, updates `pv.db`, restarts or reconfigures dependent runtime state, and updates PV-managed `.env` blocks during reconciliation.

PV does not need a separate port reservation system in v1. Reconciliation picks a port that passes the availability probe and starts the runtime. If another process takes the port before the runtime binds it, the runtime fails readiness with an error identifying the runtime. The next reconciliation finds the foreign listener and picks another port for Managed Resources. The Gateway always uses ports 80 and 443 (see Low Ports).

When PV needs fallback high ports, it uses the `15000-18999` range. The range sits below every supported OS's outgoing-connection range (Linux hands out source ports from 32768, macOS from 49152), so a loopback client's source port can never hold a port PV is about to bind. Backing Managed Resources still try conventional default ports first, then fall back into the PV high-port range.

Gateway, DNS, Project-serving workers, and backing Managed Resources all draw fallback ports from the same `15000-18999` range. PV relies on persisted assignments and collision checks rather than partitioning the range by runtime type.

Fallback port selection is deterministic. PV scans sequentially within `15000-18999`, starting from the preferred/default port when applicable, then persists the chosen port.

Before assigning a fallback port, PV checks existing port assignments in `pv.db` and avoids reusing a port already assigned to another desired runtime, even if that runtime is not currently running.

PV releases persisted port assignments for runtimes that are no longer desired so those ports can be reused later.

PV tries up to 10 candidate ports for a runtime during one reconciliation. If no candidate works, PV fails that runtime with a clear no-available-port error.

When a backing Managed Resource port changes, PV regenerates PV-managed `.env` blocks for all linked Projects that opt into env rendering and depend on that resource track.

## PostgreSQL Extensions

PV's PostgreSQL 17 and 18 Managed Resource artifacts supply every extension from PostgreSQL's source tree that builds without the deliberately excluded Perl, Python, UUID, XML, or SELinux dependencies. `uuid-ossp` and `xml2` are therefore outside this contract. Exact per-track catalogs belong in checked-in release and test fixtures rather than hard-coded design counts.

PostgreSQL is built with OpenSSL so supplied extensions such as `pgcrypto` and `sslinfo` are available. The artifacts bundle their required OpenSSL runtime libraries and must not retain Homebrew, staging-prefix, or build-runner runtime dependencies.

PostgreSQL artifact validation uses the selected artifact platform’s shared-library names, independently of the host running the validator.

PV's tested `pgcrypto` contract covers digest, `gen_salt`, and AES operations. Blowfish and DES require the OpenSSL legacy provider and are not part of PV's tested contract.

Extensions are packaged as available for an explicit `CREATE EXTENSION`; PV does not automatically create them in user databases. `plpgsql`, which `initdb` installs, is the only extension initially installed in a new database cluster.

The PostgreSQL 17 and 18 artifacts bundle pgvector.

Stable PostgreSQL artifact publication requires native builds and validation for all supported macOS and Linux architectures. Each packaged artifact is tested after relocation from its build and staging paths.

PV does not preload PostgreSQL extensions. `pg_stat_statements` is available through `CREATE EXTENSION`, but its statistics require preloading and are already unavailable with PV’s default configuration.

PV initializes new PostgreSQL clusters with UTF-8 encoding and the `en_US.UTF-8` locale on macOS or `C.UTF-8` on Linux. Project databases inherit these settings from the cluster. Existing clusters keep their encoding and locale. To switch a `SQL_ASCII` cluster to UTF-8, back up any data and settings you want to keep. Once no linked Project needs the track, run `pv postgres:uninstall <track> --prune`. Wait for the daemon to finish deleting the track's databases and settings before running `pv postgres:install <track>`.

PV generates `max_locks_per_transaction = 2048` for each PostgreSQL track so concurrent schema resets in separate Project databases can share the lock table. That covers eight worktrees that each reset 14 test databases at the same time, if one reset takes at most about 8,900 locks. How many tables that is depends on the schema: about 350 with a few indexes each, or 240 with many indexes and foreign keys. Users with larger schemas or more parallel resets raise it in the track's settings file. PV also generates `max_connections = 300` so several worktrees can each run a parallel test suite over direct connections to the same track.

PV defaults PostgreSQL sessions and logs to UTC (`timezone` and `log_timezone`) and sets `default_text_search_config = 'pg_catalog.english'`. PV sets `wal_buffers = 16MB` to speed up parallel database creation and `synchronous_commit = off` so commits can return before PostgreSQL flushes them to disk. A crash can lose the last fraction of a second of acknowledged commits while leaving the database consistent. Existing clusters pick up these defaults on the next restart. If a Project stores search vectors built with the previous simple configuration, set `default_text_search_config = 'pg_catalog.simple'` in the track's settings before restarting to keep queries consistent with those vectors.

PV seeds `~/.pv/resources/postgres/<track>/etc/postgresql.conf` with a comment header. The file is user-owned track data. PV preserves it during reconciliation, artifact updates, old-release pruning, and ordinary uninstall. Uninstall with `--prune` removes it. PV includes the file after its generated defaults and requires PostgreSQL to read it at startup.

PV pins `data_directory`, `hba_file`, and `ident_file` to the track's cluster and authentication files. It pins `listen_addresses` to IPv4 loopback, `port` to the assigned port, and `unix_socket_directories` to an empty value for TCP-only access. It pins `dynamic_library_path` to PostgreSQL's artifact library directory (`$libdir`). It pins `logging_collector` to `off` and `log_destination` to `stderr` so PostgreSQL diagnostics reach the track log. Users can override all generated defaults in the track's settings file. Pinned settings always take precedence.

Saving the settings file does not reload or replace a running server. `pv postgres:restart <track>` submits a serialized daemon job for an installed, running track. If the track is intentionally stopped or removed while the job waits, the job completes as skipped with no diagnostic coverage. The job runs `postgres -C` with the configuration and options the replacement will use. A failed check reports PostgreSQL's diagnostic and the settings path while the current server keeps serving. If `postgresql.auto.conf` overrides a setting in the user configuration, PV names the setting and shows how to clear it with `ALTER SYSTEM RESET`. If PV cannot check for overrides, it streams a warning and continues with the restart. A successful restart includes that warning in its saved job summary.

After the check, PV warns that every Project and worktree on the track will be disconnected, stops PostgreSQL using fast shutdown with a 60-second grace period before immediate shutdown and last-resort kill, then starts it and waits for readiness. If startup fails during a restart or a natural start, PV reports the settings file and track log paths. A stopped track applies the saved file when it next starts.

Once the replacement is ready, PV checks for settings PostgreSQL could not apply from the user configuration and its includes, then streams and saves a warning for each setting or for a failed lookup.

Managed Resource updates do not execute `ALTER EXTENSION` in user databases. Before PV changes a bundled third-party extension version, a separate design decision must define the explicit upgrade experience, compatibility checks, and failure diagnostics.

## Project Configuration and Environment

Projects may opt in to Project-specific Managed Resource requirements and environment variable rendering through Project config (`pv.yml`). PV also accepts `pv.yaml`, but documentation should prefer `pv.yml`. Project config is read only from the Project root. PV does not search parent directories. If both files exist, Project config validation fails with a clear conflict. Symlinked Project config files are allowed only when the resolved file remains inside the canonical Project root. PV v1 does not support JSON Project config.

An empty Project config is valid and means no Project-specific overrides. PV uses defaults and does not touch `.env`.

Project config accepts the top-level keys `serve`, `proxy`, `env_file`, `php`, `root`, `env`, `hooks`, and registered backing Managed Resource names. See Project Hooks for the prepare and setup command lists.

Project config accepts a root-level `serve` boolean. It defaults to `true`. With `serve: false`, the Project remains linked and PV still reconciles its declared Managed Resources, Resource allocations, and environment mappings, but PV does not create a Gateway route, TLS demand, or PHP worker for the Project. PV does not start framework or application development servers on the Project's behalf.

`proxy: 3000` selects a Gateway route to a user-owned HTTP server on `127.0.0.1:3000`. The field accepts an integer from 1 through 65535. A served proxy Project cannot also declare `php` or `root`. With `serve: false`, the proxy port is validated but dormant, and other settings follow the resource-only rules. A served proxy Project requests no PHP or FrankenPHP tracks or worker ports. It keeps the same Project identity, resource allocations, and environment rendering as other served Projects, including the primary HTTPS `${url}` and TLS placeholders.

The Gateway terminates TLS with PV's local CA, preserves the incoming Host, and sets `X-Forwarded-Host`, `X-Forwarded-Proto`, and `X-Forwarded-For`. PV creates the route even if the app has yet to start. When Caddy cannot reach the upstream and generates a 502, the response names the expected address. Open WebSockets to the app survive config loads, so a change to another Project doesn't reload an open Vite page. The developer starts and stops the server with their usual tools. PV tracks the last successfully reconciled proxy port. An invalid Project keeps using its saved upstream port while its route meets the Gateway and worker reload contract. An active proxy port must be distinct from other Projects' proxy ports, the Gateway listeners on 80 and 443, and PV-managed port assignments. PV's port allocator skips active proxy ports. Disabling serving releases the claim after reconciliation. A missing Project directory keeps its hostname reservation and loses its proxy route on reconciliation until the directory returns.

Serving-only config remains valid but dormant while `serve: false`. This includes `root`, the primary Project hostname, root env entries that use `${url}`, and env entries at any scope that use `${tls.cert}`, `${tls.key}`, or `${tls.ca}`. PV preserves those values in user-owned config, ignores them for runtime planning, and omits env entries that depend on serving-only placeholders. If serving is enabled again, PV validates and applies those values normally and restores the omitted env entries. Resource and allocation `${url}` values remain active while serving is disabled.

Basic YAML types, unknown keys, env key rules, and placeholder spelling are validated in both serving modes. A malformed dormant value is still a config error when it can be validated without serving context. Hostname collision and document-root existence checks are deferred until serving is enabled. As with other invalid Project config, a failed transition keeps the last valid desired state active.

Empty string values for meaningful config fields, such as `php` or Managed Resource `version`, are invalid.

Version/track fields may be YAML strings or numbers. PV normalizes them to strings during validation.

Project config can request Managed Resource tracks and define environment variable mappings for a Project. The mappings may use PV-provided placeholder values such as resource username, password, database, bucket, prefix, endpoint, and assigned port.

A Project's only configured hostname is its primary hostname, which comes from `pv link --hostname` or the directory-derived default; its one-label subdomains are routed automatically. Project config has no hostname key, so `hostnames:` fails validation as an unknown key.

Primary Project hostnames are unique. If `pv link --hostname` tries to use another Project's primary hostname, it fails with a clear collision error. A subdomain of another Project's hostname is not a collision.

When a served Project changes to `serve: false`, it retains its primary hostname reservation so another Project cannot take it during a temporary serving pause. A Project first linked with `serve: false` does not need or reserve a real `.test` hostname.

Project config can override the served document root with `root:`. The value must be relative to the Project root; `.` is allowed and means the Project root. PV rejects absolute paths, document roots that escape the Project directory, or paths that do not exist as directories. PV validates document roots using canonicalized paths and rejects symlink-resolved paths that escape the canonical Project root.

Project config validation rejects unknown top-level keys and unknown nested keys with clear errors. Typos in resource, env, or allocation sections fail validation and keep the last valid desired state active.

Project config accepts YAML anchors, aliases, and merge keys as YAML syntax. PV resolves them before validation. Helper keys are not a PV feature; unknown keys that remain after YAML merge and alias resolution fail validation.

If Project config asks for a Managed Resource track that is not installed, daemon reconciliation installs it automatically.

Declaring a Managed Resource in Project config means the Project needs that resource. Reconciliation installs and starts the selected track even when no env mappings or Resource allocations are declared.

An explicit `php:` selection remains available to the Project-aware `php` and Composer shims for a resource-only Project and installs the selected PHP/FrankenPHP lifecycle pair when required. It does not create a PHP worker while `serve: false`. Without explicit `php:`, a resource-only Project creates no Project-specific PHP demand and Project-aware CLI commands may use the global PHP runtime fallback.

If no linked Projects need a running Managed Resource track anymore, the daemon stops that process. Installed Managed Resource assets remain on disk unless explicitly uninstalled.

Project config can also request that PV create Resource allocations inside shared machine-level Managed Resource instances. Examples include databases, buckets, credentials, prefixes, or similar resource-specific objects.

MySQL and Postgres Resource allocations create databases only in v1. They do not create dedicated per-allocation users/passwords.

SQL database creation uses the database provider defaults in v1. PV does not customize MySQL charset/collation or Postgres locale/encoding settings.

For SQL Resource allocations, PV only ensures the database exists and is reachable. PV does not inspect schemas, run migrations, or manage application database contents. Application schema and framework setup are user-owned.

PV creates and checks SQL Resource allocation databases through `sqlx` for MySQL and Postgres rather than shelling out to managed `mysql` or `psql` binaries. PV uses `sqlx` only for PV-owned admin operations such as readiness checks and database creation, not for application schema or migrations.

PV uses runtime/dynamic `sqlx` queries for these admin operations. It does not require `sqlx` offline query metadata in v1.

MySQL and Postgres use one PV-managed root/superuser credential per Managed Resource instance/track for local Project access. `${username}` and `${password}` come from the Managed Resource instance context, while `${database}` comes from the Resource allocation context.

For SQL database names, allocation names are normalized to underscore-style identifiers: hyphens are converted to underscores. Project config allocation names may still use hyphens.

SQL database names use the Project's immutable slug with underscores: `<project_slug>_<allocation_name>`. Hyphens in both the Project slug and allocation name are converted to underscores. For example, Project slug `acme` and allocation `app-db` creates database `acme_app_db`.

SQL database names are generated when the Resource allocation is first created and then stored in `pv.db`. If the Project's hostname, path, slug derivation input, or serving mode changes later, PV keeps using the existing stored database name instead of renaming the database or creating a new database.

Generated local development secrets are stored plainly in the user-owned SQLite database for v1. PV relies on filesystem permissions rather than macOS Keychain encryption at rest.

Generated credentials are stable. PV creates them once for the relevant Managed Resource instance/track or Resource allocation and does not rotate them during reconciliation or update. Credentials change only when the owning resource/allocation data is explicitly pruned or PV-owned state is removed.

PV v1 does not support credential rotation commands.

Redis Resource allocations create generated key prefixes only in v1. PV does not manage Redis logical DB indexes or ACL users in v1. Redis prefix values use `<project-slug>.<allocation>.`. For example, Project slug `acme` and allocation `cache` renders `acme.cache.`. Slugs and normalized allocation names never contain `.`, so one generated prefix is never the start of another, and deleting one allocation's keys cannot match another allocation's keys. Allocations created before this format keep their stored `<project-slug>-<allocation>-` prefix, which can be the start of another: `acme-cache-` also starts `acme-cache-v2-`. When PV deletes a prefix's keys, it keeps every key under a longer prefix recorded on that track, whether that prefix is current, retired, or itself waiting for cleanup. Redis prefixes are generated when the Resource allocation is first created and then stored in `pv.db`. Later Project changes do not switch the stored key namespace.

For Redis prefixes, allocation names are normalized the same way as RustFS bucket allocation segments: underscores are converted to hyphens.

Mailpit does not support Resource allocations in v1. It is a shared capture service that may expose resource-level env values such as SMTP host, SMTP port, and dashboard URL.

Mailpit tags each message with the SMTP username that sent it. A Project that maps `${smtp_username}` therefore gets its mail tagged with its slug, and each worktree gets its own tag because it has its own slug. Authentication is optional: a Project that sends no SMTP credentials needs no config change, and its mail arrives untagged in the same inbox. `pv init` maps both credentials when it configures Mailpit.

RustFS uses one randomly generated PV-managed root/access credential per Managed Resource instance/track so PV can manage and access the local RustFS instance. RustFS Resource allocations create per-Project buckets and render the shared instance access credentials plus bucket name. PV v1 does not create dedicated per-allocation RustFS access keys.

RustFS Resource allocation bucket names use the Project slug and allocation name: `<project-slug>-<allocation_name>`. For example, Project slug `acme` and allocation `uploads` creates bucket `acme-uploads`.

For RustFS bucket names, allocation names are normalized to bucket-safe lowercase DNS-style labels: underscores are converted to hyphens. Project config allocation names may still use underscores.

For resources that normalize allocation names when generating underlying Resource allocation identifiers, such as SQL database names, Redis prefixes, and RustFS buckets, PV rejects Project config when two allocation names for the same resource normalize to the same generated name.

RustFS bucket names are generated when the Resource allocation is first created and then stored in `pv.db`. If the Project's primary hostname changes later, PV keeps using the existing stored bucket name instead of renaming the bucket or creating a new bucket.

PV manages RustFS buckets through S3-compatible APIs from PV's Rust code. PV v1 does not include `mc` as a Managed Resource just to manage RustFS.

PV uses path-style S3 addressing for local RustFS endpoints, such as `http://127.0.0.1:<port>/<bucket>`, instead of virtual-hosted bucket subdomains. This avoids extra local hostname, certificate, and Gateway routing requirements for buckets.

After creating or confirming a RustFS Resource allocation bucket, PV checks that the bucket exists and is accessible with the credentials PV will render for the Project. This check leaves the bucket contents unchanged.

Each Managed Resource uses a generic `allocations:` map for Project-specific Resource allocations. Allocation names are scoped to the Project and Managed Resource. PV does not require an allocation `type` field in v1.

Allocation names must match `^[a-z][a-z0-9_-]*$`.

Resource allocations are reconciled even when they do not declare env mappings.

Empty allocation configs such as `app: {}` are valid; the allocation name alone requests creation.

If a Resource allocation is removed from Project config, PV stops reconciling it but leaves the underlying database, bucket, prefix, credentials, or other resource-specific objects in place.

PV never deletes the data of a linked Project on its own, including an allocation removed from Project config or left on a previous track. The only automatic deletion is the delayed cleanup described in Project Unlinking and Git Worktrees, which covers Projects that are no longer linked.

PV uses readable Project-slug-based generated names for user-visible Resource allocation objects. SQL database names use `<project_slug>_<allocation_name>`, RustFS bucket names use `<project-slug>-<allocation_name>`, and Redis prefixes use `<project-slug>.<allocation>.`. These names are generated at first allocation creation and stored in `pv.db`; reconciliation always reuses the persisted `generated_name` and never renames an existing database, bucket, or prefix.

PV limits generated SQL database names to 55 bytes to leave room for Laravel’s parallel test suffix through `_test_99`. Redis prefixes and RustFS bucket names have a 63-byte limit. If a generated name exceeds its limit, PV fails Project config/reconciliation with a clear error. PV does not truncate, hash, or silently rewrite generated Resource allocation names in v1.

If a Resource allocation is removed from Project config and later re-added with the same name for the same Project and Managed Resource, PV reuses the same stored generated Resource allocation object name and reconnects to the existing underlying object when it still exists.

If Project config moves a Managed Resource to a different track, PV creates each allocation on the new track under its stored generated name. It leaves the object on the previous track in place and records it in `pv.db` as a retired allocation, so worktree cleanup can still find it. A retired allocation keeps its generated name reserved on that track. Moving back to the previous track reconnects to the existing object and removes the retired record.

If an underlying object for a desired Resource allocation is manually deleted outside PV, reconciliation recreates it and records the drift repair.

For existing Resource allocation objects with unexpected permissions or configuration, PV repairs only what it owns and understands. Ambiguous drift is reported instead of aggressively rewritten. V1 repair focuses on existence and basic access.

Resource allocation creation is best effort across multiple allocations and Managed Resources. PV creates what it can, records failures, and does not render `.env` until the full Project reconciliation succeeds.

If Resource allocation reconciliation fails but Project serving can still be configured, PV keeps serving the Project where possible and marks the Project degraded or failed for resources. It does not update `.env` with incomplete values.

Project config supports three environment mapping scopes:

- Root-level `env:` for Project-level values such as `APP_URL`.
- Managed Resource-level `env:` for shared service values such as host, port, or dashboard URL.
- Allocation-level `env:` for Resource allocation values such as database credentials or bucket names.

Env mapping precedence is deepest wins: root-level `env:` is the base, Managed Resource-level `env:` overrides root-level keys for that resource, and allocation-level `env:` overrides both root-level and Managed Resource-level keys for that allocation.

If two same-depth sibling env mappings render the same final env key and neither mapping overrides the other by precedence, Project env rendering fails with a duplicate rendered env key error. For example, two allocation siblings under the same Managed Resource cannot both render `DATABASE_URL`; the Project config must use distinct keys such as `APP_DATABASE_URL` and `ANALYTICS_DATABASE_URL`.

Project config env values support PV's simple placeholder syntax: `${name}`. PV replaces placeholders with values from the current Project, Managed Resource, or Resource allocation context.

`$$` escapes a literal dollar sign in env values. For example, `$${name}` renders `${name}`, and `$$${name}` renders `$` followed by the resolved value of `${name}`.

Placeholder names must use lowercase snake_case, such as `${url}`, `${access_key}`, `${secret_key}`, and `${smtp_port}`. `${tls.ca}`, `${tls.cert}`, and `${tls.key}` are the only dotted placeholder names.

At root `env:`, `${url}` renders the URL for the primary Project hostname, such as `https://acme.test`. It does not vary by the requested subdomain. In resource and allocation `env:`, `${url}` renders that resource or allocation's URL where its placeholder contract provides one.

`${tls.key}` renders the stable PV-owned path to the TLS private key for the Project's primary hostname. `${tls.cert}` renders the stable PV-owned path to the Project's leaf certificate followed by the intermediate certificate. `${tls.ca}` renders the path to the public root certificate. PV must never expose a CA signing key through Project env placeholders.

Existing Project config must replace `${tls_ca}` with `${tls.ca}`, `${tls_cert}` with `${tls.cert}`, and `${tls_key}` with `${tls.key}`. PV does not accept the old names or edit user-owned config for this rename.

While `serve: false`, root `${url}` and `${tls.key}`, `${tls.cert}`, and `${tls.ca}` at any scope remain recognized placeholders, but PV omits any complete env entry containing one of them instead of rendering a partial or fake serving value. Other entries at the same mapping scope continue to render.

TLS placeholders are scoped to the primary Project hostname only. Their files do not cover the Project's wildcard subdomains; those use the Gateway's standalone Caddy-managed TLS certificates.

PV owns stable Project TLS files under Project-specific storage in `~/.pv/certificates/` and refreshes them during reconciliation when the Project's primary hostname or local CA changes. Placeholder values must not point at Caddy's internal certificate storage; that layout is an implementation detail of the managed Gateway.

Unknown placeholders fail Project config validation. PV keeps serving the last valid desired state and surfaces the validation error in `pv list` and `pv status`.

Placeholders resolve only from PV-provided context values. They do not reference other generated env keys.

Env mappings may also use literal values with no placeholders, such as `APP_ENV: local`.

Env mapping values may be YAML strings, numbers, or booleans. PV normalizes them to strings before rendering.

Env mapping values must be scalar. Arrays and objects are invalid.

Generated env keys must use uppercase shell-style names matching `^[A-Z_][A-Z0-9_]*$`.

PV does not provide default env mappings for Managed Resources in v1. Every generated `.env` key must be explicitly declared in Project config.

Example Project config:

```yaml
php: "8.4"

root: public

env:
  APP_URL: "${url}"

mysql:
  version: "8.0"
  env:
    DB_HOST: "${host}"
  allocations:
    app:
      env:
        DB_DATABASE: "${database}"
        DB_USERNAME: "${username}"
        DB_PASSWORD: "${password}"
        DB_PORT: "${port}"
    analytics:
      env:
        ANALYTICS_DB_DATABASE: "${database}"
        ANALYTICS_DB_USERNAME: "${username}"
        ANALYTICS_DB_PASSWORD: "${password}"
        ANALYTICS_DB_PORT: "${port}"

rustfs:
  version: "latest"
  env:
    AWS_ENDPOINT: "${endpoint}"
    AWS_DEFAULT_REGION: "us-east-1"
    AWS_USE_PATH_STYLE_ENDPOINT: "true"
  allocations:
    uploads:
      env:
        AWS_BUCKET: "${bucket}"
        AWS_ACCESS_KEY_ID: "${access_key}"
        AWS_SECRET_ACCESS_KEY: "${secret_key}"
```

Any `env:` mapping in Project config is explicit opt-in to PV-managed `.env` rendering, including root-level `env:` without Managed Resource mappings.

When a Project opts in with environment mappings, the daemon reconciles the requested Managed Resources and updates a PV-owned delimited block inside the configured env file. Outside that block, PV only comments out user-owned assignments that PV overrides, and later restores them, as described below. If the configured env file does not exist, PV creates it automatically with the PV-owned block.

PV renders `.env` only after required Managed Resource ports and Resource allocations are known. Env rendering is all-or-nothing for the full Project config. If a required allocation or resource reconciliation fails, PV keeps the last valid managed block and records the failure instead of rendering incomplete values.

Project config accepts a root-level `env_file` path and defaults it to `.env`. The path is relative to the canonical Project root. Absolute paths, lexical `..` escapes, and symlinks that resolve outside the canonical Project root are rejected. The target's parent directory must already exist; PV does not create parent directories.

When creating a missing configured env file, PV creates a user-owned file containing only the PV-owned block with `0600` permissions. It does not copy `.env.example`. When updating an existing env file, PV preserves the existing file permissions.

If `env_file` changes, PV writes or updates only the newly configured target. PV leaves the prior target, its last PV-managed block, and its `# pv: ` lines untouched and does not track historical env targets for cleanup. If config later switches back to a previous target, PV updates the existing block there normally.

PV uses these exact `.env` delimiters:

```env
# >>> PV MANAGED
APP_URL=https://acme.test
# <<< PV MANAGED
```

If one complete PV-managed block already exists, PV replaces only the content between the delimiters. The block is fully regenerated on each reconciliation; user edits inside the PV-managed block are overwritten.

If multiple complete PV-managed blocks exist, PV removes all complete PV-managed blocks, preserves user-owned content around and between them, and writes one fresh PV-managed block.

Malformed PV-managed block markers fail safely. A start marker without an end marker, an end marker without a start marker, or nested markers cause env rendering to fail and leave the existing `.env` file unchanged.

PV appends the managed block at the end of `.env` and preserves surrounding formatting, including final newline, where practical.

During `.env` rendering, PV comments out every active assignment outside the PV-managed block whose key PV renders, including `export` and indented assignments. PV prefixes each original line, unchanged, with `# pv: `. This includes every line of a multiline double-quoted value. Lines inside such a value are never treated as assignments. A `# pv: ` line stays as is while PV still renders its key, so repeated renders are idempotent. When PV no longer renders a key, it removes the prefix from that key's `# pv: ` lines and restores them exactly. PV restores only `# pv: ` lines whose remainder is an env assignment and never changes other comments or assignments.

```env
# pv: APP_URL=https://user.test
USER_ONLY=1
# >>> PV MANAGED
APP_URL=https://acme.test
# <<< PV MANAGED
```

Overridden keys are not reported as warnings. `pv project:env` prints generated values without warning about keys a render would comment out.

PV writes `.env` values unquoted when safe and quotes/escapes values when necessary, such as values containing spaces, `#`, quotes, or newlines.

If a Project has no Project config, PV does not touch the env file. If its Project config has no environment mappings, including after the last mapping is removed, PV clears any PV-managed block in the configured env file down to its delimiters and restores the `# pv: ` lines there. PV does not create a missing env file for this cleanup, and malformed markers fail safely as above. A served Project still uses the default PHP version, or the `php` version requested in Project config when present.

PV does not watch `.env` files. It only writes the PV-managed block and `# pv: ` lines during reconciliation when Project config or Managed Resource state requires an update.

PV v1 includes `pv init [path]` as a guided Project config initializer for existing directories. By default, it inspects local Project files, suggests conservative PHP, document root, env, and Managed Resource config, allows structured edits (text prompts for tracks, document root, and allocations; a multi-select for Managed Resources), previews the generated YAML, and writes only after confirmation. `pv init --yes` writes the detected defaults without prompting, while `pv init --print` prints the generated YAML without writing. Existing Project config values are preserved unless changed through the guided flow. A declared `proxy` port skips PHP and document-root defaults and prompts, even with `serve: false`.

`pv init` directly writes only Project config. It does not link the Project, request reconciliation, call the daemon, install or start Managed Resources, write `.env`, edit `vite.config.js`, or run framework or package commands. Writing config for an already-linked Project can still trigger the daemon's normal file-watcher reconciliation. For Projects without a declared `proxy` port, Vite detection generates the exact `VITE_DEV_SERVER_CERT` and `VITE_DEV_SERVER_KEY` env mappings, but the Project's Vite config must read them. PV v1 does not migrate Herd config and does not generate `serve: false`.

PV does not create sample Project config files during setup and does not create Project config during `pv link`.

## Project Linking

`pv link [path]` registers a Project as desired state and immediately requests daemon reconciliation. PV reads and validates Project config before choosing whether the new Project is served or resource-only.

When a Project has a config file, `pv link` checks the configured env file for malformed PV-managed block markers before running hooks or recording the Project. Malformed markers cause `pv link` to exit non-zero.

If `path` is omitted, `pv link` uses the current directory.

The target path must exist and be a directory. `pv link` fails for missing paths or non-directory paths.

PV allows linking any directory. It is Laravel-first in defaults and UX, but `pv link` does not require Laravel/PHP detection. If a linked Project cannot be served, observed status reports the failure.

PV allows nested linked Projects. Current-directory resolution uses the nearest linked Project ancestor within the same Git checkout (see Opening Projects), and hostname uniqueness prevents routing ambiguity.

For a PHP-served Project, PV serves the Project's `public/` directory when it exists, otherwise it serves the Project root.

When the selected document root contains `index.php`, PV uses front-controller-friendly PHP routing so clean URLs route through `index.php`. This is framework-friendly rather than Laravel-specific. PV v1 does not support Laravel Octane.

If the selected document root has no `index.php`, PV serves static files normally.

PV v1 does not manage Project background processes such as Laravel queues, scheduler, Horizon, Reverb, or similar long-running Project commands.

PV does not choose package manager or framework commands to run. It runs only the commands a Project declares in `hooks`; see Project Hooks.

PV v1 does not diagnose Laravel application state, such as missing `APP_KEY`.

Without setup hooks, the command succeeds after recording desired state and submitting reconciliation. With setup hooks, it waits for the accepted reconciliation job to succeed, then runs setup. If that job fails, it skips setup, exits non-zero, shows the job's error and says to run `pv link` again once it is fixed. Hook failure also exits non-zero. A prepare failure records no new Project and leaves an existing Project unchanged; a setup failure leaves the Project linked with its allocations and env block. A resource-only Project reconciles its resources, allocations, and env without a Gateway route.

`pv link` can run before `pv setup`. It runs prepare, records desired state, and warns that reconciliation is pending. Without a running daemon, setup hooks are skipped with a warning to run `pv link` again after `pv setup`; the command exits zero and records no deferred-hook marker. `--skip-hooks` skips both terminal lists; a discovered Project still gets daemon setup on its first successful reconciliation.

By default, PV derives the Project hostname from the Project directory basename, normalized to a DNS-safe slug. For example, `/Users/me/Code/Acme Store` becomes `acme-store.test`.

Project hostnames are normalized to lowercase and validated as DNS-safe `.test` hostnames. PV accepts and trims one trailing DNS dot, such as `acme.test.` to `acme.test`. Hostname uniqueness checks are case-insensitive because PV stores normalized lowercase hostnames.

`pv.test` is reserved for PV diagnostics or future internal UI and cannot be assigned to a Project.

PV identifies a Project by its canonical absolute path. Project slugs, generated names, and Project hostnames are unique attributes, but they are not Project identity. Discovered worktree Projects are the exception: Git Worktrees describes their identity. Running `pv link` more than once for the same canonical path updates the existing Project record.

PV stores both the original linked path string and the canonical absolute path. The canonical path is used for identity, routing, and equality; the original path is display/debug metadata. If `pv link` updates a Project during reconciliation, that reconciliation preserves the newly linked hostname and original path.

PV also assigns each Project a random stable Project ID at first link and stores it in `pv.db`. The Project ID is PV's stable internal reference for the Project and does not change when the Project hostname changes. Project IDs should be short random URL-safe IDs, roughly 8-12 characters, to avoid local collisions while keeping diagnostics readable.

PV also assigns every Project a globally unique, immutable Project slug at first link and stores it in `pv.db`. The base slug is derived from the canonical directory basename using the same lowercase DNS-safe normalization as a default hostname label. If that slug is already stored by another Project, PV appends the first available numeric suffix: `appointment`, `appointment-1`, `appointment-2`, and so on. Slug collision checks use PV state, not underlying Managed Resource data. Relinking the same canonical path preserves its assigned slug.

The Project slug is the stable readable namespace for all newly generated Resource allocation names in both serving modes. It does not change when the Project path, hostname, or serving mode changes.

Persisted Project state records serving mode and Project slug additively. Where the current database hostname invariants require a non-null unique value for a newly linked resource-only Project, PV stores a unique internal `.invalid` hostname. This compatibility value is storage-only and must never appear in user-facing text or JSON, selectors, Gateway or TLS planning, env rendering, Resource allocation names, status, or logs.

If a Project directory moves and is linked again at the new path, the Project keeps its identity and data when PV can tell for certain that it moved, as described in Project Unlinking. Otherwise PV treats it as a new Project. A discovered worktree Project instead follows `git worktree move`, as described in Git Worktrees.

If a linked Project path no longer exists, PV marks the Project failed or missing in observed state but keeps desired state. After 2 hours PV unlinks it, as described in Project Unlinking. A discovered worktree Project follows the rules in Git Worktrees instead.

Missing Projects continue to own their Project hostnames until they are unlinked or repaired. If technically feasible, the Gateway returns a specific missing-Project response for linked hostnames whose Project path is missing.

If the derived Project hostname is already assigned to another Project, `pv link` fails with a clear collision error. The user can pass an explicit Project hostname with `--hostname <hostname>` to resolve the collision.

When a newly linked resource-only Project is later enabled for serving without an established real hostname, PV derives its initial hostname from its immutable Project slug. Normal hostname collision and document-root validation applies, and a collision fails clearly instead of silently choosing a different hostname.

`--hostname` accepts either a bare label or a full `.test` hostname. A bare label always normalizes to `<label>.test`; for example, `--hostname acme` and `--hostname acme.test` both normalize to `acme.test`. Multi-label hostnames must be provided in full, such as `api.acme.test`. PV v1 rejects non-`.test` hostnames.

Primary Project hostnames may contain multiple labels as long as they end in `.test`, such as `api.acme.test`.

If `pv link` is run for an already linked Project with a different `--hostname`, PV updates that Project's hostname after checking for collisions, then requests reconciliation.

Changing a Project's primary hostname triggers full Project reconciliation, including Gateway routing updates, certificate configuration updates, and PV-managed `.env` updates when the Project has opted into env rendering.

If `pv link` is run for an already linked Project with the same hostname, PV refreshes desired state, requests reconciliation, and reports that the Project was already linked. Each invocation reruns its declared hooks, subject to the guards in Project Hooks, unless `--skip-hooks` is passed.

If `pv link` is run for an already linked Project without `--hostname`, PV preserves the existing Project hostname, including any previously configured custom hostname.

## Project Unlinking

`pv unlink` with no argument unlinks the Project resolved from the current directory, using the nearest linked Project ancestor rule.

`pv unlink <selector>` unlinks the Project resolved by an exact Project slug or hostname. Hostname selectors accept the same forms as `pv link --hostname`, so `acme` and `acme.test` can normalize to `acme.test`. Selectors match exact primary hostnames only; a wildcard subdomain such as `tenant.acme.test` does not resolve the Project that serves it. Output identifies the primary Project hostname for a served Project and the Project slug for a resource-only Project.

If a bare selector could resolve both an exact Project slug and a normalized hostname belonging to different Projects, PV fails clearly and suggests using the full `.test` hostname to select the served Project.

`pv unlink` asks for no confirmation, because its data waits 30 minutes and `pv link` brings it back until then, but output must make the resolved Project explicit.

`pv unlink` exits non-zero if the target cannot be resolved to a linked Project.

`pv unlink` removes the Project from desired state, stops its queued and running daemon hooks, deletes their logs, and requests reconciliation. PV stops reconciling and watching the Project. Unlinking a source does the same for its discovered Projects. PV never deletes the Project directory.

**Its data is deleted after 30 minutes.** That covers the databases, Redis keys, and buckets PV made for the Project on any track, including allocations no longer in its config. Until then they wait on the cleanup list described in Git Worktrees, so `never` keeps them and `pv cleanup:run` deletes them at once. For each unlinked Project with data, output says how many objects will be deleted and when, and gives the `pv link` command that brings them back. Waiting data doesn't count as use of a track, so the track can still be uninstalled.

**Linking the same path again takes the data back** until PV starts to delete it. The Project gets its old slug and stored generated names, so it reconnects to the same objects, and a Managed Resource without a `version` returns to the track that holds its data. `pv link` says how many objects it took back and from which path. An object whose deletion has started never comes back. While it is still on the list, the Project gets a new slug, and PV creates that object anew under a new name. A `prepare` hook runs before the Project is linked, so starting it from `pv link` starts the 30 minutes over. After a source is linked again, each worktree Project gets its data back when PV discovers it, and the 30 minutes start over for that data. PV never deletes that data while the worktree is there and waits to be linked, such as while its `prepare` hook runs or its config can't be read, or while the source's folder is missing or PV can't read the Git entry that could be the worktree's; only `pv cleanup:run` does. PV recognizes the worktree by its ID in Git and by its source, so another worktree at the same path gets nothing, and neither does another Project in the same repository.

**A moved folder also gets its data back**, but only when the match is certain: nothing waits for the linked path itself, exactly one unlinked Project with the same folder name waits, and its old folder no longer exists. Otherwise PV links a new Project and leaves the waiting data alone.

**A folder that moved while its Project was still linked takes the Project along.** `pv link` in the new place then keeps the Project's slug, hostname, and data instead of linking a second Project, and says where it was linked before. That needs an equally certain match: exactly one linked Project with the same folder name is gone, its drive is mounted, it wasn't inside a Git checkout, and no unlinked Project with that name waits. The new folder's hooks need approval, and the old folder's approvals expire as after an unlink.

`pv unlink` clears PV's values from the configured env file, as removing the last env mapping does, and restores the `# pv: ` lines. PV doesn't write them back, even if a reconciliation was already running. A missing folder, Project config, or env file leaves nothing to clear. A Project config PV can't read or damaged markers cause a warning, and the unlink still succeeds.

**PV unlinks a Project whose folder has been missing for 2 hours**, with the same effect as `pv unlink`: its data waits another 30 minutes, and `pv link` brings it back until then. A missing source takes its discovered Projects with it. The 2 hours count from when PV first saw the folder missing, and start again if it comes back and goes once more. `pv status` shows when PV will unlink the Project, and the daemon log records it. PV leaves the Project linked when the folder may still exist somewhere:

- PV can't look the folder up, such as after a permission error.
- The drive that held it isn't mounted. PV remembers where that drive was mounted when it last saw the folder, so an empty mount folder left behind doesn't count as the drive. Once the drive is mounted again, the 2 hours start over if the folder is still missing.
- PV never saw the folder, as when it was already gone before PV started to remember drives.
- Its parent folder is missing too, because that one may have been renamed.
- It was inside a Git checkout, where another branch may still have it.

## Git Worktrees

PV discovers the Git worktrees of linked Projects and links each one as its own Project. There is no worktree config key and no PV worktree command. A discovered worktree Project gets its own hostname and its own Resource allocations, and shares the running Managed Resource processes with every other Project.

A discovery source is a linked Project inside a repository's main checkout, the checkout whose `.git` is a directory. Projects linked inside a linked worktree, including every checkout of a bare repository, are ordinary Projects and never sources. Discovered Projects never act as sources.

For each source, PV reads the repository's `.git/worktrees/` directory directly instead of running `git`. Each entry directory holds a `gitdir` file naming the worktree checkout's `.git` file; PV resolves a relative `gitdir` path against the entry directory. The main checkout is never discovered. The discovered Project's path is the source's path relative to the main checkout, applied to the worktree checkout: a source linked at `<repo>/apps/web` discovers `<worktree>/apps/web`. PV does not register a worktree until that directory exists. If the discovered path is already a linked Project, it stays an ordinary Project.

Every system reconciliation, including the one at daemon startup, applies worktree discovery before it reads the linked Projects. The daemon watches each source repository's `.git` and `.git/worktrees/` through file events and requests system reconciliation when an entry appears or goes, when an entry's `gitdir` or `locked` file changes, or when its index appears. Git rewrites `gitdir` when it moves a worktree, and once `git worktree add` has checked the worktree out, it writes the index and deletes `locked`. The daemon compares those entries with what it last read, because Git rewrites an entry's other files, such as its index, on every command run in the worktree. PV doesn't link a worktree that `git worktree add` is still checking out, because its Project config and hooks may not be there yet. After that, a new worktree, or a worktree of a newly linked source, is usually linked within a second and served once that reconciliation finishes. The daemon's 30-second runtime health scan also reads the worktree entries without changing anything and requests system reconciliation when they no longer match the linked Projects, which catches anything the events missed. The queued job reads the entries again before changing state.

A discovery change that fails, such as linking a worktree whose config can't be read, is logged and tried again by every later system reconciliation. The health scan doesn't request system reconciliation for it again until the change differs, such as after the worktree moves, or, for a link, until the worktree's `pv.yml` or `pv.yaml` changes. So a change that keeps failing doesn't make PV reconcile every 30 seconds. The daemon remembers failed changes in memory, so a restart tries them all again.

On first discovery, PV writes a random worktree ID to a PV-owned `pv-id` file inside the worktree's entry directory, such as `.git/worktrees/feature/pv-id`. Git keeps that directory when it moves a worktree and deletes it when it removes or prunes one, so the ID lasts exactly as long as Git's registration. A discovered Project is identified by its source Project and its worktree ID rather than by its path. Moving a worktree updates the Project's path and keeps its Project ID, slug, hostname, and Resource allocations. If an entry has no ID file but its checkout path matches a discovered Project's stored path, PV treats it as the same worktree and writes the ID again. Any other entry without a known ID is a new worktree, even when Git reuses the entry name of a removed worktree.

A discovered Project's slug is `<source-slug>-<worktree-directory>`, where the worktree directory is the basename of the worktree checkout, normalized like any other slug. Its primary hostname is the slug followed by `.test`. For example, source slug `acme` and a worktree at `.claude/worktrees/happy-otter` become slug `acme-happy-otter` and hostname `acme-happy-otter.test`. A source linked before PV assigned slugs has its Project ID as its slug, so PV uses its normalized directory basename in place of the source slug. If either is taken, PV appends the first numeric suffix that leaves both free. The name does not follow the branch and does not change when the worktree moves. Because the hostname sits beside the source's hostname rather than under it, it never takes over one of the source's wildcard subdomains.

A discovered Project reads only its own Project config. It does not inherit the source's config; without a `pv.yml`, it behaves like any linked Project without Project config.

When PV first discovers a worktree and the discovered Project's configured env file does not exist, PV copies the source Project's configured env file to it before linking the worktree. In the copy, PV restores the source's `# pv: ` lines and empties the source's PV-managed block, so nothing in the copy points at the source's Resource allocations; reconciliation then renders the discovered Project's own block as usual. The copy is owner-only. PV never overwrites an existing env file and never changes the source's env file. A source without an env file means there is nothing to copy. If the worktree's config can't be read, or a copy is needed and the source's config or env file can't be read, PV doesn't link the worktree or write its `pv-id` yet, and tries again like any failed discovery change. PV runs only the worktree's declared prepare and setup hooks, as described in Project Hooks.

A discovered Project gets no Gateway route or PHP worker until its first reconciliation of Resource allocations and env completes successfully, including when there is nothing to render. PV records that success in `pv.db`. After it, the normal rules apply, including serving the last valid state when later reconciliation fails.

**A worktree whose checkout is missing for 15 minutes counts as removed**, even though Git still registers it: Git keeps such entries until someone prunes them. Until then it stays a linked, missing Project, and `pv status` shows when PV will treat it as removed. The 15 minutes count from when PV first saw the checkout missing, and start again if it comes back and goes once more. Afterwards PV unlinks the Project and deletes its data after the usual period, as described below. They don't run while the drive that held the checkout isn't mounted, as for an ordinary Project. They also don't run while the checkout is still where PV last saw it but Git's entry names another folder, as a relative one does after the main checkout moved. PV never removes a worktree locked with `git worktree lock` because its checkout is missing.

If the checkout comes back after that, PV links the worktree again. It gets back the data whose deletion hasn't started, and its old slug with it. PV recognizes it by its worktree ID and by the folder's `.git` file, so nothing else at the same path gets that data: not another worktree, a clone, or a plain folder.

When a worktree's entry directory no longer exists, including after `git worktree remove` or `git worktree prune`, PV unlinks the discovered Project and, once a period has passed, deletes its PV-owned data. In one transaction, PV unlinks the Project and records each allocation object it owned in a cleanup list: active and inactive allocations, and retired allocations left on previous tracks. Because the Project is no longer linked, reconciliation cannot recreate those objects. After the Gateway reloads without the Project's routes, PV stops the worktree's queued and running daemon hooks and deletes its hook logs. When the period is over, it deletes each object: MySQL and Postgres databases, Redis keys with the allocation's prefix in every logical database, and RustFS buckets with their contents. A deletion that finds the object already gone succeeds. Deleting a database also deletes the numbered copies parallel test runners make of it, named exactly `<database>_<N>` or `<database>_test_<N>` with a one- or two-digit `<N>`. PV keeps every other similar name, such as `acme_app_backup`, `acme_app_2025`, or `acme_app_v2`, because the user may have made it. It also keeps a database recorded for any Project on that track, and a copy that another recorded database could own until that one is cleaned up too. The copies go first, so a cleanup that stops partway stays listed and the next one finishes it. A drop that a client blocks fails soon rather than hold up other daemon jobs: on MySQL after waiting 1 second for a lock that an open transaction holds, and on Postgres after 5 seconds, because Postgres waits for every session on the server, even one whose client stopped reading its result. After a failed deletion, PV leaves the track's other objects to the next job.

The period leaves time to rescue data after a removal by mistake. It is 5 minutes by default, counts from when PV noticed the removal, and applies to the whole machine. `pv cleanup:delay` shows it, and `pv cleanup:delay <period>` sets it, also for data that is already waiting: minutes, hours, or days such as `30m`, `12h`, or `7d`, `0` to delete as soon as the worktree is gone, or `never`. The data of a Project the user unlinked waits 30 minutes whatever the period is, and `never` stops that deletion too. PV deletes nothing while the daemon isn't running or the machine sleeps, and catches up afterwards. The period isn't an undo: a new worktree at the same path becomes a new Project with new, empty data, while the old data keeps its old name until it is deleted.

`pv cleanup:run` deletes everything on the list now, even with `never`. It shows the objects grouped by Project and asks first; `--force` skips the question, and without a terminal the command refuses unless it is given. It deletes only what it showed, not data that started waiting meanwhile.

The running daemon notices by itself when objects come due, and deletes a long list in batches so other jobs aren't held up. The daemon log records each deletion with its resource, track, and name.

PV removes an object from the cleanup list only after its deletion succeeds. It tries a failed one again on the first system reconciliation at least 5 minutes later, so an object that stays blocked doesn't slow down every job; `pv cleanup:run` tries at once. System reconciliation runs at daemon startup, on `pv daemon:restart`, `pv unlink`, and `pv cleanup:run`, after a Managed Resource install, update, or uninstall, and when a worktree appears or goes. It doesn't retry on a timer, so an object that can't be deleted yet doesn't make PV reconcile every 30 seconds. A failed cleanup never fails the reconciliation job. When an object's track is installed but stopped, PV starts it for cleanup and stops it again when no Project uses it. When the track is no longer installed but its data directory remains, the object stays pending and `pv status` gives the install command that lets PV finish. When the data directory is gone, as after uninstalling the track with `--prune`, the object went with it, and PV drops it from the list without waiting for the period.

Slugs and generated names in the cleanup list stay reserved, so no new Project receives a name that is about to be deleted. A previous PV version ignores the list, so after a rollback it can give a listed name to a new Project. While a linked Project owns that name, as a current or retired allocation, PV drops it from the list without deleting the object. PV never deletes Project directories, env files, shared Managed Resource data directories, or Mailpit data, which has no per-Project allocation.

Only a missing entry directory, or a checkout missing for 15 minutes, counts as removal. A checkout PV can't look up isn't missing. A missing source directory says nothing about its worktrees, which go only when the source itself is unlinked. An unreadable `.git/worktrees/` directory changes nothing for that source. PV skips an entry it can't read or trust: one without a `gitdir` file, as while `git worktree add` runs or after a removal that stopped partway, one whose `gitdir` is half-written, one with an invalid `pv-id`, and every entry sharing a `pv-id`. PV still links, moves, and restores the IDs of the source's other worktrees, but while it skips an entry it removes no discovered Project, starts no 15-minute wait, and forgets no `pv unlink` for that source, because the skipped entry may be theirs.

System reconciliation records the source and its skipped entries or blocked registration directory. It logs new skipped entries as warnings and a newly blocked directory as an error. The read-only health scan requests reconciliation when the findings change or clear. A scan that cannot reach the source keeps its last observation. Git can list a registration with a missing or incomplete `gitdir` for pruning even when the checkout still exists. From the source repository's main checkout, run `git worktree repair '/path/to/checkout'` first with the surviving checkout's current path, even if it never moved. For deliberately deleted checkouts, preview with `git -C '/path/to/source' worktree prune --dry-run --verbose`. Prune only after confirming that every listed checkout was deliberately deleted. Pruning a discovered worktree's registration starts the period after which PV deletes its databases, Redis keys, and buckets.

`pv unlink` on a discovered Project stops PV from discovering that worktree again until Git removes it. Its data waits 30 minutes, like that of any unlinked Project. Running `pv link` on its path links it as an ordinary Project and takes the data back. Running `pv link` on a discovered Project that is still linked updates it like any relink, and it stays discovered. Unlinking a source also unlinks its discovered Projects and lists them in its output. When Git later removes a worktree whose Project was unlinked, the data still waits out its 30 minutes.

## Project Hooks

Projects may declare prepare and setup shell commands. PV runs them only after the user approves each command's exact text, as described in Approving hook commands. Approved commands receive the user's whole environment and can read and send away credentials such as `COMPOSER_AUTH`. PV does not manage long-running Project processes.

### Config

`hooks` is a top-level key in Project config:
- It is a mapping with two optional keys, `prepare` and `setup`.
- Each value is a list of non-empty strings, one shell command per item. A single string instead of a list is an error.
- Unknown keys under `hooks` fail validation, like every other unknown key.
- `hooks: {}` and empty lists are valid and mean no hooks.
- It is valid in both serving modes.
- Like other config errors, invalid hooks keep the last valid desired state active. `pv link` fails before running anything.

A discovered worktree uses only its own `pv.yml`, as today. Its hooks are the ones committed on its branch.

### Approving hook commands

PV runs a hook command only after the user has approved its exact text for the Project's folder. Approvals are stored in `pv.db`, outside any repository, so nothing committed on a branch can approve a command.

- **Approval folder.** It is the Project's folder in the repository's main checkout. For a Project inside a linked Git worktree, PV reads the worktree's `.git` file and that entry's `commondir` to find the main checkout, and keeps the Project's path relative to the worktree, so `<worktree>/apps/web` uses `<main>/apps/web`. The entry must sit inside that repository's `.git/worktrees/`, and the checkout folder its `gitdir` names must be the folder being linked once symlinks are resolved, so neither a hand-made `.git` file nor a `.git` symlinked to a real worktree's lets a folder claim a repository it doesn't belong to. A worktree anywhere on disk therefore shares its main checkout's approvals. Anything else, including a submodule, a bare repository's worktree or an entry PV can't read, uses the Project's own folder, which means PV asks again.
- **Exact commands.** Each approval is one command's exact text. A changed or new command needs approval; removing or reordering commands doesn't.
- **All or nothing.** Hooks run only when every command in both lists is approved. Otherwise PV skips both lists.
- **Approvals end with the Project.** When the last linked Project that uses an approval folder is unlinked, the folder's approvals expire after 30 minutes, so PV asks again about a repository put at that path later. Linking it again within that time keeps them. `pv cleanup:delay` doesn't change this. Approving a folder without a linked Project isn't affected. Neither are the approvals of a worktree linked by hand whose checkout was deleted before the unlink, because PV can no longer tell which main checkout it belonged to.
- **Linking never waits for approval.** A Project whose hooks aren't approved is linked and provisioned as if it had no hooks.
- **Terminal approval.** `pv link` and `pv hooks:trust` list the unapproved commands with their phase on stderr, next to the prompt, showing every character outside printable ASCII as an escape such as `\u{1b}` or `\u{200b}` and backslashes doubled, so control sequences, invisible characters and look-alike letters can't make two commands look the same, and ask once with default No. The exact text is still what's approved and run. There is no `--yes`. With `pv link`, Yes approves them and runs the hooks. No, or no terminal, links the Project without hooks, warns which commands were skipped and that `pv hooks:trust` in a terminal reviews them, and exits zero.
- **Trust without execution.** `pv hooks:trust` reads and validates config in the current Project directory, using the same canonical Project root and approval folder as `pv link`. It needs neither a linked Project nor a running daemon. Yes saves approvals only; No or no terminal saves none, reports the skipped approval, and exits zero. Escape or Ctrl-C cancels with status 130. Empty hooks and already-approved hooks succeed without prompting. It does not capture the login-shell environment, run hooks, link or reconcile a Project, provision resources, or run framework setup/migrations. It uses the normal mutation lifecycle/update preflight. Saving approval does not retry a previously skipped hook run: use `pv link` when ready to run hooks. Independently scheduled discovery may still use newly approved commands under the existing lifecycle below.
- **The daemon never asks.** A discovered worktree whose hooks aren't all approved is linked without `prepare`, and its `setup` is skipped. Each skipped daemon run completes with a summary that names `pv hooks:trust` in the worktree, and records no coverage, so it shows in `pv jobs` but not as a failure. After approval, `pv link` runs its hooks there; approval alone does not replay a skipped run.
- **Approval covers a command's text, not the files it runs.** An approved `./bin/setup` runs whatever that script contains.

### When hooks run

| Event | `prepare` | `setup` |
|---|---|---|
| `pv link`, first or again | Yes, in the terminal, before PV records the Project | Yes, in the terminal, after the accepted reconciliation job succeeds |
| `pv link --skip-hooks` | No terminal hooks | No terminal hooks; daemon setup still runs on a discovered Project's first-success transition |
| `pv hooks:trust` | No | No |
| Discovery links a new worktree | Yes, in the daemon, after the env copy and before linking | Yes, in the daemon, after the Project's first successful reconciliation |
| Editing `pv.yml`, any other reconciliation, daemon start, `pv setup`, `pv update`, `git worktree move` | No | No |

PV keeps no persistent completed-hook marker to decide whether to rerun hooks. An ordinary Project that is already linked does not get them automatically; a discovered Project runs setup on its first successful reconciliation. Running `pv link` again reruns hooks. Discovery remembers successful prepare runs in memory only until linking, as described below. In every row, hooks run only when all of the Project's hook commands are approved.

### Running a hook list

One hook run is one Project's `prepare` list or `setup` list. A `pv link` invocation is a single run that covers both.

1. **Capture the environment.** Once per run, as described in the next section.
2. **Run each command** as `/bin/sh -c '<command>'`:
   - The working directory is the Project root.
   - stdin is `/dev/null`, everywhere, so a hook that works with `pv link` also works in the daemon.
   - Each command gets its own process group, so stopping a run stops everything it started.
   - When a command exits, PV stops anything it left running in its process group. A `php artisan serve &` started by a hook is stopped.
3. **Stop at the first command that exits non-zero.** The run fails, naming the command and its exit status.

On macOS `/bin/sh` is bash in POSIX mode. On Debian and Ubuntu it is dash. Hooks should use POSIX syntax. Parallel work needs a `wait` per process, because a plain `wait` exits 0 even when a job failed:

```sh
pnpm install & a=$!; composer install & b=$!; wait $a && wait $b
```

**Command environment**, in order of precedence (highest first):
1. `PV_SOURCE_PATH`, for discovered worktree Projects only: the source Project's path, which sits in the main checkout. It is unset for ordinary Projects.
2. PV's Composer overlay, the same values the `composer` shim sets: `~/.pv/bin` and `~/.pv/composer/vendor/bin` at the front of `PATH`, `COMPOSER_HOME` and `COMPOSER_CACHE_DIR`.
3. The captured login-shell environment.

There is no command timeout:
- In the terminal, Ctrl-C stops the running command's process group.
- In the daemon, a run stops when its Project is unlinked, when Git removes its worktree, or when the daemon stops.

### Capturing the login-shell environment

The daemon is a LaunchAgent with no `EnvironmentVariables`, so it has launchd's bare `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`). Under it, `pnpm` and `node` installed through Homebrew, fnm, nvm or mise aren't found. Saving a `PATH` at link time goes stale. fnm, for example, puts a different directory on `PATH` for every shell, such as `~/.local/state/fnm_multishells/<pid>_<time>/bin`. So PV asks the user's shell each time:

1. **Find the login shell** from the account record (`nix::unistd::User::from_uid`), not `$SHELL`.
2. **Start it interactive and login** (`<shell> -i -l -c '<script>'`):
   - It starts in `$HOME`, with the Project root passed in `PV_HOOK_PROJECT`.
   - The script runs `cd "$PV_HOOK_PROJECT"` first, so version managers that switch on directory change (fnm `--use-on-cd`, mise) pick that directory's versions, as they would in a terminal.
   - It then prints a start marker, `/usr/bin/env -0` and an end marker.
   - The script uses only syntax that zsh, bash, sh and fish all accept.
3. **Guard against shell startup quirks:**
   - Output outside the markers is ignored, so a welcome banner or a tool's warning is harmless.
   - stderr is kept only to explain a failure.
   - stdin is `/dev/null`, so a startup prompt such as an oh-my-zsh update question gets an end of input straight away instead of waiting.
   - A 10-second timeout kills the shell's process group.
4. **Parse the NUL-separated variables,** then drop shell bookkeeping: `PWD`, `OLDPWD`, `SHLVL`, `_` and `PV_HOOK_PROJECT`.

If the capture fails (timeout, non-zero exit, no markers), the run fails before any command starts. The error says "couldn't load your shell environment" and shows the end of the shell's stderr.

Captured values never go into logs, job records or error messages, because they can contain secrets.

Known limit: tools that load only after the first prompt (zinit turbo mode, lazy nvm loaders) never load under `-c`. Users fix that in their shell config, or with absolute paths in the hook.

### `pv link`

1. **Read and validate Project config,** as today. If the Project declares hooks, is discovered and `first_reconciled_at` is still null, fail before running anything: PV runs this worktree's hooks automatically after its first successful reconciliation; check `pv jobs`, or pass `--skip-hooks` to link without terminal hooks. Otherwise, if the Project declares hooks and the daemon is running hooks for this linked Project (a queued or running `hooks` job for it), fail before running anything and say to wait for that job, or pass `--skip-hooks`. Two runs of `composer install` in one directory at once can break it. Then, if any hook command isn't approved, ask once as described in Approving hook commands; when declined or without a terminal, continue without hooks, as with `--skip-hooks`.
2. **Run `prepare`** in the terminal, unless `--skip-hooks` is passed or there is no `prepare` list. On failure:
   - Exit non-zero.
   - On a first link, nothing is recorded.
   - On a relink, the existing record is left as it was and no reconciliation is requested.
3. **Record desired state and request reconciliation,** as today.
4. **Run `setup`,** if the Project has a `setup` list and `--skip-hooks` wasn't passed:
   - Wait for the job ID in the daemon's accepted response by reading its record in `pv.db` until it finishes. The ID may name a new job or an existing queued/running reconciliation into which the request was coalesced. Print the accepted job ID while waiting, and keep waiting through daemon restarts. Run setup only when that accepted job finishes successfully.
   - If the accepted job record disappears, exit non-zero: its outcome is unknown, setup was not run, and the user should run `pv link` again.
   - If the accepted job fails, skip `setup`, exit non-zero, show the job's error and say to run `pv link` again once it is fixed.
   - If the daemon isn't running (including before `pv setup`), skip `setup`. Warn that it runs when `pv link` is run again after `pv setup`, and exit zero, matching how `pv link` behaves before setup today.
   - Otherwise run `setup` in the terminal. On failure, exit non-zero. The Project stays linked with its allocations and env block.
5. **Record the run as a `hooks` job** for the Project when it finishes (next section). A `prepare` failure on a first link has no Project to record against, so it appears only in the terminal.

Details:
- The guards cover linked Projects only. Before discovery links a worktree, `pv link` can run prepare there and link it as an ordinary Project. Discovery then forgets that worktree and records a successful skipped prepare for its scope, clearing any earlier failure. A daemon prepare finishing afterwards cannot link it or trigger setup.
- If discovery links the worktree while `pv link` runs prepare there, `pv link` reads the Project again before recording it: it keeps the discovered Project's hostname and applies the guards above again.
- Hook commands allow disable and uninstall to proceed. If either operation holds lifecycle admission when hooks finish, `pv link` exits non-zero without further state writes or daemon requests. A completed `uninstall --prune` during hooks cannot recreate `~/.pv`.
- Two concurrent `pv link` invocations in the same folder are not coordinated, like running `composer install` twice by hand.
- `pv link` without setup hooks stays a fast intent command that returns once the daemon accepts reconciliation.
- Each command is announced on its own line before its output, such as `Running setup: pnpm build`. Command output is passed through unchanged.
- Ctrl-C stops the running command, records the run as interrupted and exits non-zero.

### Discovered worktrees

For a newly found worktree (not opted out, its directory exists, its config can be read):
1. **PV copies the source's env file** if the worktree has none, as today.
2. **If the worktree's config has a `prepare` list and all its hook commands are approved,** PV doesn't link it yet:
   - It hands the worktree to the hook runner, outside the job queue.
   - While that `prepare` is queued or running, discovery and the 30-second health scan leave that worktree alone.
   - When `prepare` succeeds, the runner adds the worktree ID to an in-memory prepared set and requests system reconciliation. Discovery and the health scan honour that set: discovery links the prepared worktree without another `prepare` and removes it from the set once linked. The set is empty after a daemon restart.
   - When `prepare` fails, the daemon remembers the worktree ID in memory. Discovery and the health scan skip the worktree until the daemon restarts. The failure says to fix the cause and run `pv daemon:restart`. Nothing is written to `worktree_opt_outs`, so the worktree stays a discovered worktree.
   - If the daemon restarts at any point before the worktree is linked, `prepare` runs again on the next discovery.
3. **Without a `prepare` list, or when a hook command isn't approved,** discovery links the worktree straight away, as today. A skipped `prepare` is recorded as described in Approving hook commands.
4. **Run `setup`.** When a discovered Project's allocations and env first succeed (`first_reconciled_at` goes from null to set) and its applied config has a `setup` list, the existing finalization transaction also inserts the queued `hooks` job. The caller hands that job ID and the applied commands to the runner. Setup runs even if Gateway or another Project later fails the enclosing job, whoever requested reconciliation. A crash after commit leaves a queued job that startup marks failed.

If the daemon stops while `setup` is queued or running, PV doesn't resume it. Startup marks the run's job failed, as it does for every job left running, so `pv status` shows it, and `pv link` in the worktree reruns the hooks.

The serving gate is unchanged. A worktree's route appears once its first reconciliation succeeds, which may be before `setup` finishes.

### Daemon hook runner

- Hook runs never hold `jobs.lock` and never enter the reconciliation queue. The daemon runs one job at a time, and a minutes-long `pnpm install` must not delay `pv php:install` or reconciliation.
- Up to 4 runs at once, `prepare` and `setup` alike; the rest wait in arrival order.
- Right before each run, the runner checks again that every hook command is approved for the Project's folder. If not, nothing runs: a skipped `prepare` lets discovery link the worktree without it, and the run's job completes as skipped.
- **Stopping runs:**
  - Unlinking a Project, or unlinking a source and with it its discovered Projects, stops their queued and running hooks.
  - When Git removes a worktree, PV stops its daemon hooks before cleanup deletes any allocation object, so a daemon migration never runs against a database being dropped. A foreground `pv link` belongs to the user's terminal; removing its worktree mid-command is like deleting a folder during `composer install`. There is no CLI/daemon handoff.
  - A removed or superseded worktree prepare is recorded as successfully skipped, with success coverage for its worktree scope that clears any earlier failure.
  - The daemon stopping kills every hook process group.

### Reporting

**Jobs:**
- Every hook run is recorded as a job of kind `hooks`. Scopes:
  - `project:<id>` for a linked Project. This covers `pv link` runs and daemon `setup` runs.
  - `worktree:<source-project-id>:<worktree-id>` for a daemon `prepare` run on a worktree that isn't linked yet. That pair is the discovered Project's identity (DESIGN.md, Git Worktrees).
- A successful run records success coverage for its scope's subject. A failed run records a failure naming the phase, the command and its exit status. A daemon run also names its log path, for example ``setup: `pnpm build` exited with status 1 (log: ~/.pv/logs/hooks/project-<project-id>.log)``. A `pv link` run has no log, because its output went to the terminal.
- A failure stays current until a newer success for the same subject.
- `pv status` lists current hook failures, with the log path for daemon runs.
- `pv status` ignores a hook failure whose Project, or for a `worktree:` scope whose source Project, is no longer linked. A `worktree:` failure also stops counting once that worktree is linked as a discovered Project.
- `pv jobs` lists hook runs like any other job, with the log path for daemon runs. Runs skipped for missing approval complete with a summary and no coverage, so they never count as failures.
- The daemon creates the `hooks` job row when it queues a run, in the running state. Startup fails queued runs as well as active runs, so a lost queued `setup` is visible in `pv status`, and `pv link` can see queued daemon hooks. `pv link` inserts its run and terminal outcome atomically when it finishes, so a daemon restart cannot mistake an active terminal run for an interrupted daemon run.

**Logs:**
- Each daemon run writes its commands' interleaved stdout and stderr to one log per subject, replaced at each run: `~/.pv/logs/hooks/project-<project-id>.log` for a linked Project, or `~/.pv/logs/hooks/worktree-<source-project-id>-<worktree-id>.log` for a pre-link `prepare`. The directory is `0700` and each file `0600`, because command output can contain secrets.
- Unlinking a Project and worktree cleanup delete its logs. There is no promise that logs and retained job records have the same lifetime. Historical job paths refer to the subject's latest log.
- `pv link` runs write no log; their output went to the terminal.

## Opening Projects

`pv open [hostname]` opens a served Project hostname in the user's browser from desired state. It does not require observed state to confirm that the Project is currently reachable.

On macOS and Linux, foreground commands hand the URL to the user's default browser and report any handoff error on the command's error output.

With a hostname argument, `pv open <hostname>` opens that Project directly. With no argument, it opens the current Project or falls back to the picker.

PV opens the Project's primary hostname.

The hostname argument accepts the same normalized forms as `pv unlink`, so `acme` and `acme.test` both resolve to `acme.test`. Like `pv unlink`, it does not resolve wildcard subdomains.

If no current Project can be resolved and the terminal is non-interactive, `pv open` exits non-zero unless a hostname argument was provided.

Current-directory Project resolution walks up from the current directory to linked Project roots, stopping at the filesystem root. If linked Projects are nested, PV chooses the nearest linked Project ancestor. This applies to commands that resolve a Project from the current directory.

Resolution also stops at the root of the Git checkout holding the current directory: the nearest directory with a `.git` entry, a directory for a main checkout and a file for a linked worktree or a submodule. A Project above that root never matches. A linked worktree, submodule or nested repository inside a linked Project therefore never resolves to that Project, even while PV has not linked the worktree yet, such as while its `prepare` hook runs. There, commands that need a Project fail and name the checkout, and the PHP and Composer shims use the global default PHP track, as in any directory outside a linked Project. Directories outside any Git checkout resolve as before.

An explicit resource-only Project target returns a clear non-zero error and never launches a browser. Resource-only Projects are excluded from the interactive picker.

`pv open` is Project-focused and does not open Managed Resource dashboards.

`pv mailpit:open` / `pv mail:open` opens the Mailpit dashboard only when Mailpit is already running. It does not start Mailpit or change desired state. When the current Project maps `${smtp_username}` and its Mailpit track is running, the dashboard opens filtered by the Project's tag. The tag is a search label, not proof of which Project sent a message. Otherwise it opens the shared inbox, including outside a Project or when Project config is invalid. Filtering a Project whose mail isn't tagged would show an empty inbox.

`pv rustfs:open` / `pv s3:open` opens the RustFS console only when RustFS is already running. It does not start RustFS or change desired state.

If `pv open` is run outside a linked Project, it shows a keyboard picker of linked Projects (see Terminal Presentation) and opens the selected Project in the user's browser.

The picker displays each Project's primary hostname first, followed by its canonical absolute path. For example: `acme.test  /Users/me/Code/acme`.

The picker sorts Projects by primary Project hostname.

## Listing Projects

`pv list` lists desired Projects and enriches them with the Project config and env rendering status currently stored in `pv.db`. At minimum, each row includes separate Project and Mode fields, canonical absolute path, resolved PHP version, declared Managed Resource demand, env rendering status, and currently known serving status. Mode is `served` or `resource-only`; serving observation may remain `unknown` until reconciliation.

Status values use words such as `ok`, `pending`, `failed`, `degraded`, or `unknown` by default. TTY output may add color or icons, but words remain present.

For a Project with valid config, a recorded env failure shows `failed` in both Status and Env. The Project row includes the recorded error in its detail, which is `env_detail` in JSON. For a Project without env mappings, this applies when the configured env file still has the recorded malformed-block error.

If the daemon has not reconciled a Project yet, the Project still appears with pending or unknown observed status.

In the Project field, `pv list` normally shows the primary hostname for a served Project and the immutable slug for a resource-only Project.

A Project whose directory no longer exists shows the `missing` status.

`pv list --json` includes `mode`, `slug`, nullable `hostname`, and `env_file` for every Project. The internal `.invalid` compatibility hostname is represented as `null`, never as a string.

`pv list` does not show Resource allocation details by default. It stays focused on Project-level serving status.

`pv list` sorts Projects by their displayed Project value by default.

## System Status

`pv status` reports whole-system PV status. It is not scoped to the current Project.

The status output should include daemon state, Gateway state, DNS resolver state, CA trust, installed Managed Resources, and any failed or pending Projects. It should not duplicate the full `pv list` Project table.

`pv status` shows each source's latest recorded worktree discovery problem until a later scan resolves it. Skipped entries are warnings and leave the exit code unchanged. A blocked registration directory is a failure and exits 1. When the daemon is unreachable, status labels the finding as last known and shows its observation time.

`pv status` summarizes the data that waits for deletion: for each Project, how many objects and when PV deletes them, or that they stay until `pv cleanup:run`. It names an object only when its last deletion failed, with the error, and neither case changes the exit code. JSON lists every object with its reason, when it started waiting, and when PV deletes it, which is null while automatic deletion is off.

`pv status` derives aggregate health from existing current state in v1: PV-owned files, LaunchAgent registration, socket health, SQLite state, runtime observed state, Project env observed state, recent jobs, installed Managed Resource tracks, port assignments, DNS, CA, and read-only platform inspectors. PV does not need separate persisted aggregate system-health or Project-health subjects for the first status implementation.

### Current Failures and Job History

Aggregate health uses current unresolved failures, not every retained failed job. Daemon jobs remain immutable historical records for `pv jobs`; a later success never deletes, rewrites, or changes the status of an earlier failure. PV instead treats each failure as an episode for a diagnostic subject. A diagnostic subject identifies both the affected component and the condition that was verified, such as Gateway runtime readiness, one Project's env rendering, or one Managed Resource track's runtime health. Outcomes for unrelated subjects do not supersede each other.

A failed job outcome remains current until PV records newer successful verification for the same subject. Successful verification may come from a completed job whose recorded reconciliation coverage contains that subject or from a newer healthy runtime observation that directly verifies the same condition. A generic healthy process observation does not clear a config, env-rendering, allocation, or privileged-integration failure that it did not verify. Job outcomes use a persisted monotonic sequence assigned when each success or failure is committed, so completion order rather than job start time is the total order for overlapping jobs. A healthy observed-state record supersedes a job failure only when its persisted observation timestamp is strictly later than the failure completion timestamp; equal timestamps do not supersede the failure. Unrelated newer work has no effect. A failure about a Project stops counting once the Project is unlinked, because no later job can verify it.

Observed-state failures use the existing latest-record model independently of job failure episodes. A later observed-state write for the same runtime or Project-env subject replaces the previous observation in database write order. Successful job coverage never directly supersedes an observed-state failure; successful reconciliation of that condition must also persist a matching healthy observation, or the observed failure remains current. Cross-source ordering is therefore intentionally asymmetric: healthy observation may resolve an older job failure under the strict timestamp rule above, while job success resolves only job diagnostic outcomes and relies on the reconciliation path's observed-state write to resolve observed failure.

Job supersession uses job kind plus recorded work coverage, not the requested scope string alone. Scope remains useful request and history metadata, but it is not proof that a component was reconciled. Coverage is recorded per subject only when that subject's work completed successfully and verified its condition; a successful parent job does not cover a Project or resource whose per-subject work failed. A completed `reconcile system` records the system orchestration subject plus the global Gateway, linked Projects, and demanded Managed Resources that succeeded in that run. The system orchestration subject does not implicitly cover every component subject. A successful Project reconciliation covers the selected Project and the global Gateway because the Project path invokes Gateway reconciliation. Gateway-runtime reconciliation covers the Gateway. Backing Managed Resource reconciliation covers the resource track and only the Project state successfully refreshed by that operation. Only completed successful subject coverage clears failures; failed or incomplete per-subject work does not clear an earlier failure unless a newer healthy observed-state record independently verifies the subject.

An `update system` job with no changed artifacts and no pending CA replacement verifies only the update assessment. It cannot clear a reconciliation or runtime failure. When the update successfully reconciles changed artifacts or a pending CA replacement, its coverage also includes the subjects actually reconciled.

Failure deduplication applies only within one continuous unresolved episode. A repeated background error for the same subject and equivalent error may be coalesced while no newer success exists. Once newer successful coverage or a matching healthy observation resolves the episode, the same error recurring later starts a new current failure and is recorded again. Searching retained history for any matching error string is never sufficient deduplication.

A background reconciliation failure before a job is admitted is recorded as a synthetic failed job. After a job starts, its execution failure is finalized on the originating job and is not inserted again by delayed background-task completion handling. If that finalization fails, the server logs the failure against the originating job ID.

`pv status` and `pv doctor` select repair advice from the current failure's typed subject and condition. They prefer the narrowest command that can repair and then verify that subject, such as `pv daemon:restart`, `pv ca:trust`, or an applicable Managed Resource command. They use broader `pv restart` or `pv setup` guidance only when no focused command covers the failure. Historical failures remain visible through `pv jobs` but do not make aggregate status fail after their subjects have newer successful verification.

`hooks` jobs record foreground runs for linked Projects and queued daemon prepare/setup runs. Hook failures remain current until newer success for the same subject; status ignores failures whose Project (or pre-link worktree's source Project) is no longer linked, and a pre-link worktree's failure once that worktree is linked. `pv status` shows hook failures and `pv jobs` lists hook runs, with log paths for daemon runs.

`pv status` shows the log directory and a summary of the most recent daemon or reconciliation errors without dumping full logs by default.

`pv status` may show Managed Resource health and ports, but it must not print credentials or secrets.

`pv status` distinguishes daemon states from PV-owned plist state, read-only `launchd` state, and socket health. If PV owns a LaunchAgent plist, status may use a read-only `launchctl print` inspection to distinguish loaded, running, and down states, but the lifecycle model remains `pv daemon:enable`, `pv daemon:disable`, and `pv daemon:restart`.

When the operating system refuses the connection to the daemon socket with a permission error, as a coding agent's sandbox does, PV cannot tell whether the daemon runs. `pv status` reports the socket as `denied` and the daemon as `unknown` with a warning rather than `down`, and does not fail. `pv doctor` reports the socket check as a warning that names the sandbox as the likely cause.

`pv logs` shows daemon logs by default. Daemon logs include the structured PV daemon log, such as `~/.pv/logs/daemon.log`, plus LaunchAgent stdout/stderr logs so startup failures are visible before structured daemon logging initializes. Flags may include `--follow`, `--gateway`, `--worker <php-track>`, and `--all` for broader log streams.

`pv logs` shows the last 100 lines by default. Users can change the number of lines with `-n <lines>`.

`pv logs -n` rejects negative values and caps the maximum at 5000 lines to avoid accidentally dumping huge logs into the terminal.

When showing the last N lines, `pv logs` includes recent rotated log files if the active log file has fewer than N lines.

`pv logs --follow` shows the last N lines first, then streams new lines. `pv logs --follow -n 0` streams only new lines.

`pv logs --follow` uses existing archives for its initial last-N output. If an active log is renamed while PV follows it, PV reads the remaining complete lines from that file before continuing from the start of its replacement.

When `pv logs --follow` streams multiple files, PV prefixes each line with the source, such as `daemon`, `launchd:stdout`, or `launchd:stderr`.

`pv logs` emits every stored log line unchanged. PV does not scan, recolor, pretty-print, or highlight message bodies, including JSON bodies and bodies that contain severity words or ANSI-looking bytes. Only the PV-added source prefix may be colored, and only when stdout is an interactive TTY; color is disabled automatically when output is piped, `NO_COLOR` is set, or the global `--no-color` flag is used. Users can opt into highlighting with tools such as `jq` or `bat`.

`pv logs --all --follow` includes every PV-owned log stream, including daemon, LaunchAgent, Gateway, Project-serving workers, and Managed Resource logs, with source prefixes.

`pv logs --gateway` shows Gateway access, error, and supervisor logs by default when split Gateway logs exist, in that order. When following multiple streams, PV prefixes lines with sources such as `gateway:access`, `gateway:error`, and `gateway:supervisor`. A combined v1 Gateway log remains supported and is labeled `gateway` instead of requiring a runtime log-layout redesign.

`pv logs --worker <php-runtime>` accepts explicit PHP runtime identities, such as `8.4` or `8.4+redis`, and `latest`. `latest` resolves to the manifest default PHP track without Project-level optional extensions. If the resolved runtime has no log file, PV prints a clear message that no logs exist for that PHP runtime.

`pv logs` supports Managed Resource log filtering with flags such as `--resource mysql --track 8.0`, matching the resource/track log layout.

If `pv logs --resource <name>` is used without `--track`, PV infers the track only when one track is installed for that Managed Resource. If multiple tracks are installed, PV requires `--track` and lists available tracks.

`pv logs --resource <name> --track latest` resolves `latest` to the manifest default track for that Managed Resource.

`pv logs --resource` accepts the same aliases as resource command namespaces, such as `pg`, `mail`, and `s3`, and normalizes them internally to canonical names: `postgres`, `mailpit`, and `rustfs`.

`pv doctor` is a deeper read-only diagnostic than `pv status`. It checks expected files, permissions, ports, resolver behavior, LaunchAgent registration, manifest cache, and common conflicts, then suggests repair commands. Failed checks should prefer one focused repair command where a command exists, such as `pv daemon:enable`, `pv daemon:restart`, or `pv ca:trust`; otherwise PV may suggest `pv setup` as the broad repair.

On Linux, `pv doctor` reports `Linux distribution: <PRETTY_NAME>` from `/etc/os-release` as information outside health checks, so bug reports name the distribution. Its JSON report includes the same name. Missing, unreadable or malformed names fall back to `Linux` without changing health counts, overall status or exit status.

`pv jobs` is a read-only diagnostic command that lists recent daemon jobs, including setup, install, update, restart, and reconciliation jobs. It shows status, scope, start/end time, and failure summary. Live progress remains attached to the command that started the job.

Read/status commands support `--json` output in v1, including `pv status`, `pv doctor`, `pv list`, `pv project:env`, `pv jobs`, `pv update --check`, and Managed Resource list commands. `pv update --check --json` is valid, while bare `pv update --json` is invalid because update progress is not a JSON stream in v1. Mutating progress-stream commands do not need JSON output in v1 unless it is cheap to provide. JSON output should use minimal command-specific objects and arrays that map directly to the command output; v1 does not require envelope metadata such as `schema_version` or CLI version fields unless a later automation contract needs them.

`pv update --check --json` belongs to the self-update and update-orchestration slice even though it is part of the v1 JSON surface. Diagnostics work should not change update-check behavior.

`pv status --json` and broad status/list JSON outputs do not include secrets. `pv project:env --json` includes actual generated env values, including secrets, because it is the explicit Project env command.

`pv doctor` exits zero when all required checks pass and non-zero when any required check fails. Warnings do not fail the command if PV can still operate.

`pv status` exits non-zero for clear failure states such as daemon down after setup, Gateway failed, DNS or ports repair required, or failed reconciliation. It exits zero for healthy or pending-but-not-failed states.

If the daemon is intentionally disabled while DNS, ports, or CA integrations remain installed, `pv status` reports the daemon as `disabled` and PV as not running, but does not treat DNS, ports, or CA as broken. It suggests `pv daemon:enable` or `pv setup`.

## Terminal Presentation

PV is a persistent, composable command-line application. Output stays in shell history: PV never switches to an alternate screen or a full-screen renderer. The terminal designs in `design.pen` ("Terminal 1…7") are the reference for hierarchy, spacing, symbols, prompt states, and human-facing wording. PV reports actual application state; sample values in a mockup never create a new behavior or imply data PV cannot observe. Literal pixel and hex identity is not a goal because the terminal controls fonts, glyph metrics, and palette.

### Streams

stdout carries durable results that callers may redirect or pipe: completed human reports, JSON, `pv env` and `pv project:env` output, generated completions, and generated config explicitly requested with `pv init --print`.

stderr carries transient interaction and diagnostics: prompts, spinners and progress bars, sparse phase-transition lines for setup and update flows, warnings, refusals, and errors. Command-line usage errors keep clap's own format, styled only when stderr allows color; `--help` and `--version` output go to stdout the same way. `pv setup > result.txt` therefore shows prompts and progress in the terminal while `result.txt` receives only the durable result.

### Decorated and plain rendering

Each human-facing stream is rendered in one of two forms, chosen independently for stdout and stderr:

- **Decorated** when the stream is a terminal: the glyph column, `┌ │ └` gutter flows for multi-step commands, command headings, section headings, report tables, repair hints, and semantic color, as in the terminal designs.
- **Plain** when the stream is not a terminal: the plain lines documented throughout this document, with no glyphs, ANSI escapes, spinners, or bars.

Plain output keeps each command's documented words and facts in its documented plain order. Decorated output may arrange the same facts around terminal headings, gutters, and tables. `pv init --yes` leads its decorated result with the written path, followed by detection details; the plain form keeps its detection summary before the final write result.

- Lines that explain the row above them, such as `Leaving it in place.` under a file PV does not own, are indented two spaces like other sub-lines, and repair commands read `  repair: pv setup`.
- `pv doctor` lists its checks grouped as System, Routing, and Daemon & jobs, in plain and JSON output alike.
- A flow's plain output starts with its title (`PV setup`, `PV update`, `PV init`) and reports its outcome last. `pv init` prints its detection summary before `Wrote Project config: <path>`.

Decorated output uses color only when neither `NO_COLOR` nor the global `--no-color` flag is set; without color it keeps its layout and glyphs. Color never carries meaning alone: every glyph accompanies a status word or outcome text. PV uses the terminal's default foreground for ordinary text plus a small ANSI palette (success green, warning yellow, error red, values cyan, active/prompt magenta, labels dim). PV does not detect the terminal background and does not offer user themes.

Glyph vocabulary: `✓` success, `✗` failure, `⚠` warning, `○` no-op or idle, `●` running or default, `↑` update available, `◇` completed flow step or answered prompt, `◆` active step or prompt, `│` gutter (`┌` opens, `└` closes a flow), `↳` hint or repair command, `◐` spinner. When a command's outcome depends on the states it reports, such as `pv status` and `pv doctor` exiting non-zero, each row's glyph agrees with that outcome: `✗` marks exactly what fails the command, and `⚠` marks something worth attention that does not.

Decorated output reflows to the terminal width (80 columns when the width is unknown) and is designed to avoid horizontal scrolling. A table that does not fit reflows each record into a stacked block, the first field as its title and then one `label  value` line per remaining field, without dropping fields. Secondary prose wraps at word boundaries; paths, hostnames, URLs, versions, and identifiers are never split, so a single indivisible value may extend past the target width when it cannot be shortened. Plain output does not depend on width.

### Flows

Multi-step commands (`pv setup`, `pv uninstall`, `pv update`, and interactive `pv init`) render as a `┌ │ └` flow on a decorated stdout. `pv init --yes` prints a compact result followed by detection details. Completed prompts and ordinary milestones use `◇`; completed required setup steps use `✓` or `✗`. Prompts join the gutter, and the command's outcome closes the flow.

- **Required steps** whose output is only meaningful once they finish, such as setup's DNS, CA, and daemon steps, show a spinner naming the step when stderr is a terminal, independently of stdout's rendering. On decorated stdout, the completed title appears marked `✓` or `✗`, with the step's rows beneath it; plain stdout streams the rows without that title. A failed required step closes a decorated flow with `└ ✗ PV stopped during <step>.`
- **The helper installation** is announced as an active `◆` step on stderr just before macOS asks for an administrator password.
- **A command that fails with its flow still open** closes it with `└ ✗ <title> stopped` before the error is printed on stderr. A cancelled prompt closes the flow with its own cancelled state instead.
- **`pv update`'s re-executed continuation** resumes the flow the updating process opened instead of starting a new one.

Plain output prints only the documented lines: flow titles, steps, and outcomes that have plain text keep it, while decorated-only step titles, spinners, and the `<title> stopped` closer are omitted. A failed required step still prints `PV stopped during <step>.`

### Raw output

PV styles only structure it owns. These payloads are never decorated, wrapped, masked, or recolored, even on a terminal:

- `--json` output: valid plain JSON on stdout; warnings and errors stay on stderr.
- `pv env`, `pv completions`, `pv project:env` (actual values, including secrets), and `pv init --print`.
- Log message bodies (see `pv logs`).

### Prompts

PV prompts only when the command contract permits it, stdin and stderr are both terminals, and `--non-interactive` (where the command supports it) is not active. Otherwise the command takes its documented non-interactive path or refuses with an error on stderr that names the flag to rerun with. Prompts render on stderr.

- **Confirm:** `y` and `n` answer immediately; Enter accepts the highlighted answer, initially the default; arrow keys and `h`/`j`/`k`/`l` move between Yes and No. Confirmations for the action the user just asked for (installing the privileged helper, updating the shell profile, writing `pv init` config) default to Yes.
- **Select:** Up/Down (also Left/Right, `j`/`k`, `h`/`l`) move; Enter submits the highlighted choice.
- **Multi-select:** Up/Down (also Left/Right, `j`/`k`, `h`/`l`) move; Space toggles; Enter submits.
- **Text:** Enter submits; an empty answer keeps the shown default; an invalid value is explained inline and asked again.
- **Destructive confirmation** (`pv uninstall --prune`, `pv <resource>:uninstall --prune`, and `pv cleanup:run`): the same confirm prompt, defaulting to No, so Enter alone never deletes data. Declining prints `Prune cancelled.` or `Cleanup cancelled.`, changes nothing, and exits 0. `--force` skips it, unless linked Projects still use the resource track that `pv <resource>:uninstall --prune` would delete.
- **Cancellation:** Escape or Ctrl-C cancels the prompt, restores the terminal, shows the prompt as cancelled, and exits with status 130 without a panic or backtrace. Steps that completed before the prompt stay completed.
- **Completed prompt:** once answered, a prompt collapses to its question and the chosen value instead of leaving the full list behind.

Prompts are implemented with Cliclack behind a PV prompt adapter. Ordinary output, tables, and progress do not use Cliclack.

### Progress

Live progress uses `indicatif` on stderr and is enabled only when stderr is a terminal. It shows the current daemon phase and one bar per download, redraws at a throttled rate, and is cleared before the durable result is printed. When stderr is not a terminal, setup and update report phase transitions as sparse lines on stderr; download-only commands emit no progress lines there.

### Terminal design mapping

Every terminal row in `design.pen` maps to one command state. "Stream" names where the visible content is written; prompts and progress are always stderr. "Not rendered" lists mock content that PV intentionally does not print because the code has no such data or because it would violate a contract above. Full report headings show the version of the running PV binary when it fits; at narrow widths the heading omits the version. Summaries omit elapsed time because it is not part of the command result. Mock version deltas are illustrative where the command result exposes only the new artifact version.

| Mock row | Command and state | Stream | Rendering | Not rendered |
| --- | --- | --- | --- | --- |
| `A7m5z` | Design system reference | — | Rules for this section | — |
| `Rurb6` | `pv setup` helper confirmation | stdout flow, stderr prompt | Confirm, default Yes | Mock default No and `y / yes` legend; the documented prompt contract keeps default Yes and shows keys in the prompt hint |
| `KqQlC` | `pv setup` administrator password | stderr | Active step, then sudo's own `Password:` prompt | — |
| `c9hnGM` | `pv setup` helper installed, shell profile confirmation | stdout flow, stderr prompt | Confirm, default Yes | — |
| `goXWS` | `pv setup` profile updated, required steps | stdout | Flow steps as each required step completes | Live "2 of 4" step list |
| `v7kd9B` | `pv setup` shell profile skipped or current | stdout | Status rows plus manual hint | — |
| `gY3Gp` | `pv setup` required step fails | stdout | Failed step, `└ ✗ PV stopped during …` | — |
| `zk0cN` | `pv setup` non-interactive refusals | stderr | Error with the rerun flag | — |
| `DCiog` | `pv setup` manifest warning and planning failure | stderr warning, stdout flow | Warning row; failed flow ending | — |
| `Q9Ng13` | `pv setup` installing default resources | stderr | Phase spinner and one bar per download | Per-step detail lines not produced by the code |
| `o2kox` | `pv setup` complete | stdout | Flow ending plus shell hint | Elapsed time |
| `y322y` | `pv uninstall` | stdout | Flow steps | — |
| `YP52d` | `pv uninstall --prune` confirmation | stderr | Confirm, default No | — |
| `MaTHS` | `pv uninstall --prune` completed | stdout | Flow steps | — |
| `e7dtMI` | `pv uninstall --prune` without a terminal | stderr | Error with `--force` | — |
| `TfCPu` | `pv init` detection summary | stdout flow, stderr prompt | Select Yes / No / Edit | — |
| `xYU9A` | `pv init` edit path | stderr | Text prompts with defaults | — |
| `I9uFM` | `pv init` validation failure | stderr | Inline text-prompt error, asked again | Unknown-resource exit (resources are a multi-select) |
| `G5ytn` | `pv init` preview and confirm | stdout preview, stderr prompt | Confirm, default Yes | — |
| `EH7uC` | `pv init` cancelled by answering No | stdout | Flow ending, exit 1 | — |
| `yUEX0` | `pv init` invalid selection | — | Not reachable: the select only accepts listed choices | Whole row |
| `AwYmd` | `pv init` without a terminal | stderr | Error naming `--yes` and `--print` | — |
| `IJvHi` | `pv init --print` | stdout | Raw YAML | YAML coloring |
| `z21m1m` | `pv init --yes` | stdout | Status rows, with a note when init suggests Vite TLS mappings | — |
| `T2ldI` | `pv init` finished session | stdout, stderr | Answered prompts collapse to their values | — |
| `IueHq` | `pv link` | stdout, stderr warning | Full HTTPS URL for served Projects, path detail, status row plus job line | — |
| `QZGEG` | `pv open`, `pv unlink` | stdout, stderr errors | Full opened HTTPS URL and exact opened hostname, status rows and relevant repair hints | — |
| `wlvuh` | `pv open` Project picker | stderr | Select by keyboard; resource-only Projects excluded | Typed numbers; `pv unlink` picker (unlink has none) |
| `D40aND` | `pv open`, `pv unlink` after selection | stdout | Status rows | — |
| `hTBHd` | `pv list` | stdout | Grouped Project report with table labels, path and env details, summary counts | Sample `running` state when PV has no serving observation; report `unknown` instead |
| `U0FXx` | `pv project:env` | stdout raw | Raw `KEY=value` | Heading, rule, value coloring |
| `iz40G` | `pv project:env --json` | stdout raw | Raw JSON | Heading, rule, JSON coloring |
| `glhPM` | `pv doctor` healthy | stdout | Heading, grouped status rows, summary | Elapsed time |
| `D3tQw` | `pv doctor` needs attention | stdout | Failed rows with detail and repair hint | Elapsed time |
| `E06oP` | `pv status` | stdout | Heading, summary, daemon and gateway observation, sections, resource table | Daemon uptime and pid |
| `NwDwS` | `pv jobs` | stdout | Report table and summary counts | — |
| `qgTVJ` | `pv logs --all` | stdout | Prefixed lines, only the prefix styled | Severity tinting of bodies, heading, summary |
| `vmsp3` | `pv logs --all --follow` | stdout | Same, streaming | Severity tinting, footer |
| `Q3MhoA` | Empty `pv list`, `pv jobs`, `pv logs` | stdout | `○` status row with a relevant next command | — |
| `YFsqg` | Errors in a shell session | stderr | `✗ error:` summary, dim continuation lines; clap errors keep clap's own format | Hint chips |
| `VudiT` | `pv update --check` | stdout | Status rows per component, `↑` for available updates, summary footer | — |
| `AIBcI` | `pv update` | stdout flow, stderr progress | Flow steps | Elapsed time |
| `KRCXi` | `pv php:install` downloading | stderr | One bar per artifact | Resolved-artifact step |
| `FN4cW` | `pv php:install` complete | stdout, stderr warnings | Status rows | Byte totals |
| `Z8n4Uf` | `pv php:use` Project and global | stdout | Status rows (missing tracks are installed) | — |
| `r692j` | `pv php:list`, `php:update`, `php:uninstall` | stdout, stderr error | Table and status rows | Version deltas |
| `O5ORTC` | `pv composer:*` | stdout | Status rows | PATH note and update version delta |
| `wiFpO` | `pv <resource>:install` / `:update` | stdout | Status rows | "starts when" note and update version delta |
| `I2QUwp` | `pv <resource>:list` | stdout | Report table with path under each backing-service row, stacked rows when narrow | — |
| `wbsN6` | `pv <resource>:uninstall --prune` confirmation | stderr | Confirm, default No | Typed `yes`, data size |
| `MveUZ` | `pv <resource>:uninstall` outcomes | stdout, stderr error | Status rows | — |
| `BIc96` | `pv mailpit:open`, `pv rustfs:open` | stdout | Status rows | "it starts when" note |
| `MUHcB` | `pv daemon:*` | stdout, stderr errors | Status rows | — |
| `mJ0B3` | `pv dns:*` | stdout | Status rows with details | — |
| `od0HF` | `pv ca:*` | stdout | Status rows with details | — |
| `MPKC7` | `pv env` | stdout raw | Raw shell code | Syntax highlighting, install hint |
| `Q7EWy` | `pv completions` | stdout raw | Raw completion script | Syntax highlighting, install hint |

# Commands

## CORE

| command                  | what it does                                                                                                      |
| ------------------------ | ----------------------------------------------------------------------------------------------------------------- |
| pv link [path] [--hostname <hostname>] [--skip-hooks] | Register a Project, run declared hooks, and request daemon reconciliation                                                    |
| pv hooks:trust           | Review and approve the current Project's hook commands without running them                                       |
| pv open [hostname]       | Opens a Project in the browser                                                                                    |
| pv project:env [selector] [--json] | Print generated Project environment values without editing the configured env file                          |
| pv list [--json]         | List linked Projects with PHP, declared Managed Resource demand, env status, and currently known serving status    |
| pv logs [--follow]       | Show PV daemon/reconciliation logs                                                                                |
| pv status [--json]       | Show whole-system PV status                                                                                       |
| pv setup [--yes] [--non-interactive] [--no-path] | Configure the `.test` resolver, CA trust, daemon registration, and default Managed Resources |
| pv uninstall [--prune] [--force] | Uninstall PV, preserving data by default                                                                  |
| pv unlink [selector]     | Unlink a Project by current directory, Project slug, or Project hostname                                           |
| pv update [--check] [--json] | Update the PV application and installed Managed Resources to their latest versions, or report available updates with `--check`; `--json` requires `--check` |
| pv restart               | Restart PV-managed runtime processes and reconcile desired state                                                   |
| pv env [--shell <shell>] | Print shell exports for PV-managed binaries and Composer environment                                              |
| pv completions <shell>   | Generate shell completions                                                                                        |

## Daemon

Run pv as a background LaunchAgent that starts on login. This daemon is responsible for orchestrating all PV-managed processes.
| command | what it does |
| --- | --- |
| pv daemon:disable | Disable the pv login daemon |
| pv daemon:enable | Enable pv as a login daemon (starts on boot) |
| pv daemon:restart | Restart the pv daemon |

## Cleanup

| command | what it does |
| --- | --- |
| pv cleanup:delay [period] | Show or set how long PV keeps the data of a removed worktree |
| pv cleanup:run [--force] | Delete the data of removed worktrees and unlinked Projects now |

## Diagnostics

| command   | what it does                                                                                  |
| --------- | --------------------------------------------------------------------------------------------- |
| pv doctor [--json] | Run read-only diagnostics for setup, DNS, ports, CA, daemon, Gateway, manifest cache, conflicts |
| pv jobs [--json] | List recent daemon jobs and their final status                                           |

`pv doctor` reports the same worktree discovery observations as `pv status` under Daemon & jobs, with the same severities, last-known label, and advice from Git Worktrees. For a missing or unreadable `gitdir` file, both commands show `git worktree repair` with a checkout path placeholder as the repair command, in text and JSON.

## CA

| command       | what it does                  |
| ------------- | ----------------------------- |
| pv ca:status  | Show PV local CA trust status |
| pv ca:trust [--rotate] | Repair local HTTPS trust or replace the CA |
| pv ca:untrust | Remove trust for PV's local CA |

## DNS

| command          | what it does                                      |
| ---------------- | ------------------------------------------------- |
| pv dns:status    | Show PV `.test` resolver configuration status     |

## PHP + Frankenphp

| command                                           | what it does                                                                  |
| ------------------------------------------------- | ----------------------------------------------------------------------------- |
| pv php:use <version> [--global]                   | Set the Project PHP track, or the global default with `--global`/`-g`. Installs matching PHP and FrankenPHP artifacts before recording the selection. |
| pv php:install [version]                          | Install a PHP track (e.g., pv php:install 8.4). Uses the manifest default track if omitted. |
| pv php:update                                     | Update all installed PHP tracks and matching FrankenPHP artifacts              |
| pv php:restart <track>                            | Restart the running Project-serving FrankenPHP workers for a PHP track        |
| pv php:uninstall <version> [--prune] [--force]    | Uninstall a PHP/FrankenPHP track pair. `--force` bypasses active selection guards. |
| pv php:list [--json]                              | List installed PHP tracks                                                     |

## Composer

| command                                      | what it does                                    |
| -------------------------------------------- | ----------------------------------------------- |
| pv composer:install                          | Install Composer track `2` and ensure the resolved global/default PHP and FrankenPHP pair is installed |
| pv composer:uninstall [--prune] [--force]    | Remove Composer track `2`. Preserve Composer home/cache unless `--prune` is provided; `--force` bypasses removal guards. |
| pv composer:update                           | Update Composer track `2` to the latest non-revoked artifact |

## Postgres (Alias: pg)

| command                                 | what it does                                                                      |
| --------------------------------------- | --------------------------------------------------------------------------------- |
| pv {postgres or pg}:install [version]   | Install a Postgres track. Uses the manifest default track if omitted. |
| pv {postgres or pg}:uninstall <version> [--prune] [--force] | Uninstalls a Postgres track. `--force` bypasses active-use guards, and prune confirmation if no linked Project uses the track. |
| pv {postgres or pg}:update              | Update all installed Postgres tracks                                              |
| pv {postgres or pg}:restart <version>   | Check and apply settings by restarting a running Postgres track                    |
| pv {postgres or pg}:list [--json]       | List installed Postgres tracks                                                    |

## Mysql

| command                      | what it does                                                                   |
| ---------------------------- | ------------------------------------------------------------------------------ |
| pv mysql:install [version]   | Install a MySQL track. Uses the manifest default track if omitted. |
| pv mysql:uninstall <version> [--prune] [--force] | Uninstalls a MySQL track. `--force` bypasses active-use guards, and prune confirmation if no linked Project uses the track. |
| pv mysql:update              | Update all installed MySQL tracks                                               |
| pv mysql:restart <track>    | Restart a running MySQL track and wait for readiness                           |
| pv mysql:list [--json]       | List installed MySQL tracks                                                     |

## Mailpit (Alias: mail)

| command                                  | what it does                                                                     |
| ---------------------------------------- | -------------------------------------------------------------------------------- |
| pv {mailpit or mail}:install [version]   | Install a Mailpit track. Uses the manifest default track if omitted. |
| pv {mailpit or mail}:uninstall <version> [--prune] [--force] | Uninstalls a Mailpit track. `--force` bypasses active-use guards, and prune confirmation if no linked Project uses the track. |
| pv {mailpit or mail}:update              | Update all installed Mailpit tracks                                              |
| pv {mailpit or mail}:restart <track>     | Restart a running Mailpit track and wait for readiness                            |
| pv {mailpit or mail}:list [--json]       | List installed Mailpit tracks                                                    |
| pv {mailpit or mail}:open                | Open the running Mailpit dashboard, filtered by the current Project's tag when its mail is tagged |

## Rustfs (Alias: s3)

| command                               | what it does                                                                    |
| ------------------------------------- | ------------------------------------------------------------------------------- |
| pv {rustfs or s3}:install [version]   | Install a RustFS track. Uses the manifest default track if omitted. |
| pv {rustfs or s3}:uninstall <version> [--prune] [--force] | Uninstalls a RustFS track. `--force` bypasses active-use guards, and prune confirmation if no linked Project uses the track. |
| pv {rustfs or s3}:update              | Update all installed RustFS tracks                                               |
| pv {rustfs or s3}:restart <track>     | Restart a running RustFS track and wait for readiness                             |
| pv {rustfs or s3}:list [--json]       | List installed RustFS tracks                                                     |
| pv {rustfs or s3}:open                | Open the running RustFS console                                                 |

## Redis

| command                      | what it does                                                                   |
| ---------------------------- | ------------------------------------------------------------------------------ |
| pv redis:install [version]   | Install a Redis track. Uses the manifest default track if omitted. |
| pv redis:uninstall <version> [--prune] [--force] | Uninstalls a Redis track. `--force` bypasses active-use guards, and prune confirmation if no linked Project uses the track. |
| pv redis:update              | Update all installed Redis tracks                                               |
| pv redis:restart <track>    | Restart a running Redis track and wait for readiness                           |
| pv redis:list [--json]       | List installed Redis tracks                                                     |
