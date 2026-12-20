# Native Windows support

See the [engineering journal](windows-journal.md) for failed experiments,
changes of approach and follow-up investigations.

Last updated 2026-12-20. Implementation reviewed at `b740d99469a2`.
Rechecked Gateway reloads, PHP updates and resource tracks against
[`main` at `f1141067`](https://github.com/prvious/pv/tree/f11410674ef44fdbf4bee19b2c73fb325636b79d).
The notes on shell startup, database initialization and Gateway certificate
retries also consider [open PR #609](https://github.com/prvious/pv/pull/609)
at [`cd2db0e9`](https://github.com/prvious/pv/commit/cd2db0e90ba3a4a48bb52bb5c4a405b043649530).

**Windows support is in development.** [PV currently supports macOS and Linux](../DESIGN.md#platform-scope).
[Simplification decision 7](simplification-plan.md#6-decisions) dropped the Windows
compile check and stubs. The first milestone is a developer running `pv link`
in a Windows checkout, opening `https://acme.test`, and getting the same PHP
version in the terminal and browser.

Where macOS and Linux agree, carry over the user experience and safety
guarantees. Share the implementation wherever possible and isolate the
parts that need Windows APIs.

## Decisions

| Area | Agreed outcome | Reason |
| --- | --- | --- |
| Native execution | PV, PHP, Composer and the Managed Resources run directly on Windows. No WSL, Docker or VM is required. | Developers can use their Windows tools and checkouts directly. |
| Project locations | Support [local Windows drives](#project-locations) only in the first release, including Dev Drives and junctions to local directories. | PV relies on file notifications for Project config and Git worktree discovery. |
| First release | Ship one native x64 build. Test Windows 10, Windows 11 and Windows Server 2022 and 2025. Check capabilities during setup and leave 32-bit Windows out. | Follow the [Linux approach](../DESIGN.md#platform-scope) so other editions can work when they meet the prerequisites. |
| Installation | Offer [PowerShell and manual installation](#installing-from-powershell-or-a-zip) from the same Windows x64 ZIP. Both use PV's native installation logic. | Developers can install PV even when PowerShell scripts are disabled. |
| Code signing | Defer [Windows publisher signing](#windows-publisher-identity) until public release, as on [macOS](../DESIGN.md#L101). | Development builds can exercise both installation paths without a paid signing service. |
| Updates | Use [directory junctions](#updates-without-developer-mode) to activate and roll back PV and each Managed Resource track. | Switch related commands together without requiring Developer Mode or asking developers to close their Projects. |
| PV home | Keep per-user files under `%USERPROFILE%\.pv`. Install the privileged helper separately in an administrator-controlled directory. | Share the [existing layout](../DESIGN.md#filesystem-layout) across platforms and keep the service executable out of user-writable storage. |
| Installation owner | One Windows account per machine owns PV's setup. A second account cannot take it over. | The helper, `.test` DNS rule, machine trust and Gateway ports are shared across accounts. |
| Daemon | Start a per-user daemon at sign-in and run Projects and Managed Resources as that user. Keep privileged operations separate. | Match the [daemon lifecycle](../DESIGN.md#daemon-lifecycle) on macOS and Linux. |
| Privileged helper | Install `pv-helper` as a Windows service. Accept only predefined requests from the installing account to inspect and manage PV's DNS rule and public CA trust. | Restore a missing PV rule without another administrator prompt. The daemon and all Project code run as the user. |
| Runtime supervision | Each monitor holds the only handle to its runtime's Windows Job Object. Enable termination on last handle close, including for databases. | Runtimes survive daemon restarts. Losing a monitor stops its runtime and may require database crash recovery. |
| Certificate trust | Install the public PV CA in the Windows Local Machine Trusted Root Certification Authorities store. Keep the signing key private to the installing account. | Match the system-wide trust scope of the other platforms. All accounts using this store trust certificates the key can sign. |
| Managed PHP and Composer | [Public HTTPS and trusted PV sites](#https-trust-for-managed-php) work by default. Developers configure any additional private roots they need. | Match the [macOS trust policy](user/README.md#https-certificate-trust). |
| DNS | Use a Windows Name Resolution Policy Table (NRPT) suffix rule to send `.test` queries to PV's internal resolver. Leave ordinary DNS and adapter settings alone. | Support Project hostnames and subdomains without editing the hosts file for each Project. |
| Gateway ports | [Use only ports 80 and 443](#gateway-port-policy) on IPv4 loopback. Report conflicts and leave the other program running. | Project URLs stay the same on every machine. |
| Terminal commands | With setup consent, add PV to the user `PATH` and put its PHP and Composer launchers first in the selected supported shell. Honor `--no-path`. | Project-aware PHP selection should work even if another PHP installation appears later. |
| Project hooks | Keep shared commands as strings. Use [`os` and `run`](#project-hooks) for platform-specific steps. Run hooks in Windows PowerShell 5.1 on Windows and `/bin/sh` on macOS and Linux. | Teams can share one `pv.yml` without requiring Git Bash or WSL. |
| Hook environment | [Capture the selected shell's environment](#hook-environment) once per approved run in the CLI and daemon. Run each step in a fresh Windows PowerShell 5.1 process with `-NoProfile`. | Background worktree hooks can find tools such as `pnpm` that the developer's profile adds to `PATH`. |
| PHP versions | Ship [PHP 8.3, 8.4 and 8.5](#php-versions-for-the-first-windows-release) in the first Windows release. Match the CLI and FrankenPHP patch version on each track. | Teams can keep their existing PHP selection in `pv.yml` across all three platforms. |
| Rejected worker reloads | [Keep the current recovery policy](#recovery-after-a-rejected-php-worker-reload) for the Windows release. Investigate PHP failures separately on all three platforms. | The Windows experiment forced a listener conflict. A rejected reload alone does not show that PHP stopped working. |
| PHP extensions | Accept Windows-specific gaps in extension availability. | A Unix-only extension need not block native Windows support. |
| Managed Resources | Match the [macOS and Linux resource tracks and setup defaults](#managed-resources-for-the-first-windows-release) from the first Windows release. Start backing services only when a Project needs them. | Teams can use the same service versions and allocations in `pv.yml` across all three platforms. |

## Implementation order

1. **Make state writes reliable.** Start with [`pv-fs`](../crates/pv-fs/src/lib.rs).
   Verify private file permissions, [atomic replacement](#atomic-file-replacement)
   and [release junctions](#updates-without-developer-mode) on a local drive.
   Then exercise state locking and recovery across two processes.
2. **Run the native processes.** Keep Unix listener passing on Unix. Build
   `pv` and `pv-helper` with the Windows service, per-user daemon and monitors.
   Verify that only the installing account can issue privileged requests and
   that a daemon restart preserves healthy runtime PIDs.
3. **Link one real Project.** On a disposable Windows installation, run setup
   and then `pv link` as a normal user. Use the system resolver and a client
   with certificate verification enabled to visit `https://acme.test`.
   Compare the PHP 8.5 patch version served by FrankenPHP with the CLI.
   Then cover the remaining [PHP tracks](#php-versions-for-the-first-windows-release)
   and [Managed Resources](#managed-resources-for-the-first-windows-release)
   before release.

## Windows compatibility

The table lists planned x64 coverage. PV has yet to pass these checks on
Windows. Setup should identify missing prerequisites and explain how to fix
them. An edition name alone should never block installation.

| System | Coverage |
| --- | --- |
| Windows 10 | Exercise the full runtime set before choosing a minimum build. [Home and Pro support ended on October 14, 2025](https://learn.microsoft.com/en-us/lifecycle/products/windows-10-home-and-pro). LTSC releases have separate lifecycles. |
| Windows 11 | Test Home and Pro directly, including the default resolver and certificate trust. |
| Windows Server 2022 and 2025 | Use [GitHub Actions runners](https://github.com/actions/runner-images#available-images) for automated checks. Verify the per-user sign-in flow separately. The daemon still starts at user sign-in. |

Verify setup, sign-in, DNS repair, HTTPS, a real PHP request, matching CLI
and browser PHP versions, and uninstall on each target. Microsoft documents
both [NRPT](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gpnrpt/dc820b87-120d-48c4-8fc4-66966b463d2f)
and [assigning a process to a job at creation](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-updateprocthreadattribute)
on Windows 10 and Windows Server 2016 onward. Neither feature requires Windows 11.

[PHP offers x86 binaries](https://www.php.net/manual/en/install.windows.manual.php),
but [FrankenPHP's Windows build targets x64](https://github.com/php/frankenphp/blob/main/.github/workflows/windows.yaml#L106-L127)
and [MySQL 8.4 requires 64-bit Windows](https://dev.mysql.com/doc/refman/8.4/en/windows-installation.html).
The standard PV installation needs both. Native Arm64 packaging is deferred.

### Project locations

The first release supports Projects only on local Windows drives, including
drives other than `C:`. Resolve the checkout path before deciding whether it
is local. Test NTFS and [Windows Dev Drives](https://learn.microsoft.com/en-us/windows/dev-drive/)
(ReFS). Keep PV's state under `%USERPROFILE%\.pv` regardless of the Project drive.

Follow [Project identity](../DESIGN.md#project-linking) after resolving
junctions. Two paths to the same directory must share a Project, hostname
and allocations. Preserve distinct directories on case-sensitive volumes.
Check that a junction cannot take a configured document root or env file
outside the Project.

Network shares and mapped network drives are outside the first release.
[WSL-hosted checkouts](https://learn.microsoft.com/en-us/windows/wsl/filesystems)
will be addressed in a separate plan.

PV watches Project config and Git worktree changes.
[Windows directory notifications](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-readdirectorychangesw)
depend on support from the remote filesystem. Losing access to a checkout
must never count as removal of a [Git worktree](../DESIGN.md#git-worktrees).

## Installing from PowerShell or a ZIP

Publish one Windows x64 ZIP per release containing `pv.exe`, `pv-helper.exe`
and `pv-helper.json`. Both installation paths run as the installing user.

- **PowerShell.** Publish `install.ps1` alongside the [existing shell installer](../crates/pv-release/src/app.rs).
  It downloads the ZIP, verifies its published size and SHA-256, extracts it
  and invokes the bundled executable by absolute path.
- **Manual.** Download the same ZIP, check it against the published checksum,
  extract it and run `.\pv.exe setup` from PowerShell or Command Prompt.
  This path works when [PowerShell policy blocks script files](https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/about/about_execution_policies?view=powershell-5.1#powershell-execution-policies).
  Leave execution policy unchanged. Warn if profile integration is unavailable.

Keep one installation path in Rust. Check the app and helper sizes and
SHA-256 values against the published release metadata before installing
either. Stage the release under `.pv`, [activate it](#updates-without-developer-mode)
and continue [setup](../DESIGN.md#setup) from the installed executable with
the user's consent. Setup requests administrator approval for the helper
service and handles shell integration. The extraction directory can then
be deleted.

Use [the existing home directory layout](../crates/state/src/paths.rs) under
`%USERPROFILE%\.pv` for PV releases, command launchers, `pv.db`, Managed
Resources and their data, logs and certificates. Keep the CA signing key
private to the installing account. The Windows service must never run a
helper executable from the user's `.pv` directory.

Preserve `--yes`, `--non-interactive`, `--no-setup` and `--no-path` on the
PowerShell installer. With `--no-setup`, stop after installing the release.
If setup fails, keep the installed CLI and show the full command to retry
`pv setup`. Test both paths through `pv update` and `pv uninstall` after
removing the extracted files.

### Windows publisher identity

Keep development builds unsigned. Defer Authenticode signing of `pv.exe`,
`pv-helper.exe` and `install.ps1` until public release. When signing is
enabled, sign before computing checksums and packaging. Check the
publisher shown in the
[administrator prompt](https://learn.microsoft.com/en-us/windows/security/application-security/application-control/user-account-control/how-it-works)
and test both download paths on a clean machine. [SmartScreen](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/smartscreen-reputation)
can still warn about a new build even when the publisher is verified.

Keep the size and SHA-256 checks on development builds. The separate
[release signing plan](simplification-plan.md#313-signing) still applies
before the first person other than the maintainer installs PV. Both
installation paths need a way to verify the download before running
`pv.exe` for the first time.

## PHP and Composer in the terminal

[Windows appends the user PATH to the system PATH](https://devblogs.microsoft.com/oldnewthing/20231212-00/?p=109137).
With consent, `pv setup` puts PV's launchers first on the user `PATH` and
configures the selected shell to move them to the front of the session
`PATH` at startup. Do this even when setup detects no conflict. Leave the
machine `PATH` and other installations alone.

- Support Windows PowerShell 5.1, PowerShell 7 and Git Bash. Discover the
  actual [PowerShell profile](https://learn.microsoft.com/en-us/powershell/module/microsoft.powershell.core/about/about_profiles)
  and respect execution policy. Follow the [existing setup flow](../crates/cli/src/commands/setup.rs)
  for consent, backups and repeatable edits. Uninstall removes only PV's changes.
- `pv setup --no-path` skips both user `PATH` and profile changes. Provide
  a session-only command for manual activation.
- A separately launched Command Prompt or IDE [inherits its parent's environment](https://learn.microsoft.com/en-us/windows/win32/procthread/environment-variables).
  When another PHP or Composer wins, `pv doctor` should show the resolved
  executable and explain how to use PV's launcher.

**Proposed shell startup.** Follow [#609's generated shell settings](https://github.com/prvious/pv/blob/cd2db0e90ba3a4a48bb52bb5c4a405b043649530/crates/cli/src/commands/env.rs).
Stage private `env.ps1` and `env.sh` files beside each release's `pv.exe`.
The profile reads the matching file through [`bin\current`](#updates-without-developer-mode)
so activation and rollback switch the commands and settings together without
editing the profile. If the file is missing, unreadable or itself a link,
fall back to the active `pv.exe env` by absolute path when policy permits.
Both paths must move PV to the front even if it already appears later on
`PATH`. Generate only PV's own settings. Never save a user's captured
[hook environment](#hook-environment) in these files.

## Privileged helper

Keep the [privilege separation used on macOS and Linux](../DESIGN.md#daemon-lifecycle).
macOS uses launchd and Linux uses systemd to activate the helper. On Windows,
`pv setup` requests [administrator approval to install the service](https://learn.microsoft.com/en-us/windows/win32/services/service-security-and-access-rights).
Replacing, repairing or removing the service also requires elevation. Routine
commands and health checks run without elevation prompts.

As on [macOS and Linux](../crates/platform/src/helper.rs#L273-L281), the
account that starts `pv setup` owns the installation, even when a different
administrator approves elevation. If another account runs `pv setup`, stop
without changing the existing helper, DNS rule or certificate trust. Explain
that the owner must run `pv uninstall` before another account can take over.
If the owner is unavailable, direct the user to manual administrator recovery.

Follow the [existing helper protocol](../crates/platform/src/helper.rs).
Authenticate the installing account on every connection. The service accepts
no arbitrary commands, paths or configuration. The user daemon runs the DNS
resolver and asks the helper to restore PV's missing `.test` rule. If another
policy conflicts, report the conflict and leave that policy alone. Change
Local Machine trust only during explicit setup, trust, untrust or uninstall
operations. The CA signing key stays with the user.

## Monitor lifecycle

On Windows the monitor [assigns the runtime at creation](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-updateprocthreadattribute)
to a [Job Object](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)
with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. The monitor keeps the only job
handle. The daemon and runtime receive no copy.

- **Normal stop.** The monitor requests graceful shutdown, observes the
  server's exit and verifies that the whole job has emptied.
- **Daemon restart.** The monitor keeps the runtime alive. The new daemon
  reconnects to the monitor and retains responsibility for restart policy.
- **Monitor death.** Windows closes the last handle and terminates the
  processes in that job. Active connections drop. The next database start
  may require crash recovery.

This keeps the division of responsibility close to [containerd's shim model](https://github.com/containerd/containerd/blob/main/docs/runtime-v2.md#L226-L232).
Microsoft's [Windows job container implementation](https://github.com/microsoft/hcsshim/blob/main/internal/jobcontainers/jobcontainer.go#L109-L124)
also enables termination on last handle close. A second handle let the daemon
stop a database gracefully in our experiments, but would require coordinating
handle transfer and cleanup on every daemon restart.

**Still to verify.** Establish how PV proves all old processes have exited
after the monitor dies. A broken control connection alone cannot establish
monitor death. We observed exit code 0 even on forced termination. Keep the
records and block replacement or data pruning when the required proof is missing.

### Database initialization before the monitor starts

[#609 overlaps independent service starts](https://github.com/prvious/pv/blob/cd2db0e90ba3a4a48bb52bb5c4a405b043649530/crates/daemon/src/managed_resources/mod.rs#L1327-L1355).
PostgreSQL's `initdb` and MySQL's `mysqld --initialize-insecure` run before
the server monitor exists. Its Job Object cannot protect this step. Keep
[#609's shutdown ordering](https://github.com/prvious/pv/blob/cd2db0e90ba3a4a48bb52bb5c4a405b043649530/crates/daemon/src/server.rs#L219-L225)
on Windows so each initializer finishes before its job releases the lock.
After an abrupt daemon exit, block startup and pruning until PV can rule
out an active writer. The presence of `PG_VERSION` or the `mysql` directory
alone cannot prove initialization succeeded.

Test a daemon restart while both engines initialize for the first time.
Verify that neither track starts a second initializer or launches its
server while the first initializer is writing. Concurrent starts must
never inherit another monitor's job handle or keep its reservation locked.

### How macOS and Linux handle monitor loss

On macOS and Linux, a daemon restart leaves healthy database monitors running.
If a **monitor** dies, its database can keep running. What PV does on the next
reconciliation depends on the database.

- **MySQL and Redis.** [Recovery](../crates/daemon/src/monitor/unix.rs) checks
  the boot session and the process leader's start identity before signalling a
  live group. PV requests a graceful stop, allows up to 10 seconds, and checks
  ownership again before forcing a stop. It can restart a still-needed database
  once the old group is gone.
- **PostgreSQL.** Backends can leave the process group. During the same boot,
  [the supervisor](../crates/daemon/src/supervisor.rs) requires the monitor to
  confirm that the server exited with code 0. If the monitor is gone, PV leaves
  the server alone, retains its records and blocks replacement and data pruning.
  The recovery guidance is to reboot the computer and retry.

### Why PostgreSQL is different on Unix

A replacement daemon can ask a verified postmaster to shut down. The difficulty
is proving the result. PostgreSQL [starts backends in separate sessions](https://github.com/postgres/postgres/blob/REL_18_7/src/backend/utils/init/miscinit.c#L119-L133).
An empty postmaster process group can leave a backend alive. Once the monitor
dies, the daemon generally [cannot collect the postmaster's exit status](https://pubs.opengroup.org/onlinepubs/9799919799/functions/wait.html).
[`pg_ctl stop -w`](https://github.com/postgres/postgres/blob/REL_18_7/src/bin/pg_ctl/pg_ctl.c#L667-L693)
checks for PID file removal. Its own success cannot replace the
[exit status PV requires](../DESIGN.md#daemon-lifecycle).

[Issue #608](https://github.com/prvious/pv/issues/608) tracks recovery without
a reboot. PostgreSQL can [use a stale lock file to check for processes still
attached to the cluster's shared memory](https://github.com/postgres/postgres/blob/REL_18_7/src/backend/utils/init/miscinit.c#L1297-L1336).
Investigate what that protects during startup. Data pruning needs its own proof.

## What we verified locally

These were isolated experiments on Windows 11 Pro 25H2, build 26200. They used
temporary processes and files. No system DNS rule or certificate was installed.
PV itself has yet to pass these checks on Windows.

| Experiment | Observation | Still to verify |
| --- | --- | --- |
| Loopback ports | [Caddy served HTTP and HTTPS](#caddy-on-ports-80-and-443) on `127.0.0.1` without elevation. An unelevated process bound UDP and TCP port 53 on `127.0.0.2`. | Verify PV's conflict diagnostics and automatic recovery. |
| DNS | With an explicit server, `Resolve-DnsName` returned `127.0.0.1` for a Project name and a subdomain. Both transports worked on `127.0.0.3:53` while another socket held UDP on `127.0.0.2:53`. | Install a rule on a disposable machine and resolve through the default Windows resolver without specifying a server. |
| Monitor isolation | In three repeated runs, a simulated daemon exited and its replacement contacted both monitors. The runtimes kept their PIDs. Losing one monitor terminated its job and left the other job alive. | Repeat with the chosen sign-in mechanism and PV's control channel. |
| Shutdown | The simulated runtime exited with code 0. Windows still counted one active process briefly. The job included `conhost.exe` alongside the runtime and child. | Verify that PV waits for the whole job to empty. |
| PHP configuration | Windows PHP 8.3.9 loaded neither test directory with a colon between paths in `PHP_INI_SCAN_DIR`. With a semicolon it loaded both in order. Its cURL extension used OpenSSL. | Check PV's own CLI and worker builds, including overlays, Composer and HTTPS trust. |
| Command lookup | We simulated putting PV first on the user `PATH`. Windows PowerShell, PowerShell 7, Command Prompt and Git Bash all resolved PHP to the machine-wide 8.3.9 installation and Composer to the stand-in. Putting PV first on the session `PATH` selected both stand-ins. | Repeat with real PV launchers, shell profiles and a linked Project. |
| Repeated activation | The existing [`pv env` script](../crates/cli/src/shell.rs) skipped an existing PV directory later on `PATH`. Moving it to the front twice in Windows PowerShell 5.1, PowerShell 7 and Git Bash kept a single entry at the front. | Verify setup, repair and uninstall with pre-existing entries. |
| Hook commands | Git for Windows' `sh.exe -c` passed an inline `APP_ENV=testing` assignment to Windows PHP 8.3.9. Both PowerShell versions rejected the same syntax. A separate PHP command that exited with code 23 returned 23 through `sh -c` and 1 through PowerShell's `-Command`. | Verify the chosen shell with PV's launchers, paths containing spaces, cancellation and daemon-run hooks. |
| Restricted Windows PowerShell 5.1 | With `Restricted` scoped to a child process, an inline command set `APP_ENV` and PHP read it. The read-only `Get-DnsClientNrptRule` and `Get-ScheduledTask` commands succeeded. `npm --version` selected `npm.ps1` and failed, while `npm.cmd --version` worked. | Verify full setup, including privileged changes, without relying on profiles or script files. Check that a blocked hook reports the failure. Teams can explicitly approve a Windows step using `npm.cmd`. |

### Native build

At `b740d99469a2`, `cargo check --locked -p pv -p pv-privileged-helper --keep-going`
on `x86_64-pc-windows-msvc` stops in three places. [`pv-fs`](../crates/pv-fs/src/lib.rs)
uses Unix permission modes and symlinks, the [daemon](../crates/daemon/Cargo.toml)
pulls in `command-fds` for Unix descriptor passing, and
[`pv-helper`](../crates/privileged-helper/src/main.rs) has no Windows entry
point. More errors may surface once these compile.

### Atomic file replacement

We ran [`replace_atomically`](../crates/pv-fs/src/lib.rs#L180-L216) in an
isolated Rust program. A simulated failure while writing the temporary
file left the original contents intact. When the write succeeded, PV
replaced the file and then failed to open the parent directory for
`sync_all`. The function returned Windows error 5 (access denied) even
though the destination contained the **new** contents.

Verify both sides of the replacement. A failed write before publication
must leave the previous contents intact. If a later step fails, recovery
must check which version is visible before retrying or rolling back.
Check [resource installation](../crates/resources/src/install.rs) too,
since it also syncs directories after changing the active release.

### HTTPS from PHP and Composer

We ran the official Windows x64 thread-safe PHP 8.5.7 build with a clean
configuration and [Composer 2.11.4](../release/artifacts/recipes/composer/composer.toml).
PHP streams and Composer's HTTP client verified Packagist. PHP's cURL
extension (libcurl 8.20.0 with OpenSSL 3.5.6) returned certificate error 60.
Setting [`CURLSSLOPT_NATIVE_CA`](https://curl.se/libcurl/c/CURLOPT_SSL_OPTIONS.html)
on that request worked. Applications need to work without setting it.

We served HTTPS on loopback with a temporary root outside Windows trust.
All three clients rejected it. We then added the root to a temporary copy
of Composer's public CA bundle.

- `curl.cainfo` alone let cURL verify the local site. Setting
  [`COMPOSER_CAFILE`](https://getcomposer.org/doc/03-cli.md#composer-cafile)
  as well let Composer verify it. PHP streams still rejected it.
- `openssl.cafile` alone let all three verify both the local site and
  Packagist. After we removed the root from the bundle, fresh processes
  rejected the local site again.

The experiment left Windows trust unchanged. Repeat with the Local Machine
store and PV's own CLI and FrankenPHP builds on all three tracks.

### Project paths on NTFS

In a temporary NTFS directory, Rust's `std::fs::canonicalize` returned the
same path for `Client Café`, `client café` and a junction to that directory.
An ordinary `public` directory resolved inside the Project. A nested junction
to a sibling directory resolved outside it. Windows PHP read a file through
the first junction and returned the same `realpath` as for the direct path.
Repeat with `pv link`, worktree discovery and file watching on NTFS and ReFS.

### Switching the active PV release

On Windows 11 with NTFS we compiled three small stand-in executables with
the repository's Rust 1.100.1 toolchain. We ran them without elevation under
a temporary `.pv\bin` path containing spaces and non-ASCII characters.

- Creating a symbolic link failed with Windows error 1314. Creating a
  [hard link](https://learn.microsoft.com/en-us/windows/win32/fileio/hard-links-and-junctions)
  to a versioned executable and [renaming it](https://doc.rust-lang.org/std/fs/fn.rename.html)
  over `pv.exe` worked. We switched forward and back while processes from
  both releases were running. Each process finished on its original version.
- In a separate run, one thread switched versions 100 times while another
  launched 100 commands. Both completed without errors. Windows denied
  deletion of an obsolete executable while a process was running it.
  Deletion succeeded after that process exited.

We then compared ways to switch the release from a running stand-in while
a second process kept the old executable open.

- Overwriting `pv.exe` in place failed with Windows error 32. Renaming a
  staged copy over the running executable failed with error 5. Switching
  a hard link worked again.
- Switching a [directory junction](https://learn.microsoft.com/en-us/windows/win32/fileio/hard-links-and-junctions)
  worked in both directions. We created the next junction beside `current`
  and used `std::fs::rename` to replace it. In a separate run, 100 switches,
  100 command launches and 10,000 reads of the junction target all succeeded.
  A process started before the switches finished on its original version.
- With `.pv\bin\current` on the session `PATH`, open Windows PowerShell 5.1,
  PowerShell 7 and Git Bash sessions picked up the new `pv.exe`, `php.exe`
  and `composer.exe` stand-ins and the previous versions after rollback.
- In a separate trial, fresh sessions of all three shells loaded sample
  settings through the junction before an update, after it and after rollback.
  Loading each script twice left one launcher directory first on `PATH`.
  Python's `os.replace` failed to replace the existing junction with error 5.
  Rust's `std::fs::rename` succeeded. The trial used temporary scripts and
  left the user's profiles untouched.

PV's actual updater, daemon health checks and helper service still need an
end-to-end rollback test. Repeat on Windows 10 and Windows Server.

### Caddy on ports 80 and 443

We checked the [Windows x64 Caddy 2.11.4 ZIP](https://github.com/caddyserver/caddy/releases/expanded_assets/v2.11.4)
against its published SHA-256. Running as a regular user, Caddy listened
only on TCP `127.0.0.1:80` and `127.0.0.1:443`. Holding either port with
an exclusive listener made Caddy exit with code 1 and name the occupied
address. The original listener stayed open.

With both ports free, we tested a supplied certificate and then Caddy's
internal issuer with a temporary root. Both health routes returned
`pv-gateway-health-v2`. HTTP redirected to HTTPS with status 308 and
preserved the path and query. The client verified `acme.test` and all ten
requests to `api.acme.test` against the temporary root. We connected directly
to loopback, used a static response and disabled the admin endpoint. This
test did not exercise system DNS, machine trust or PV's monitor.

### Caddy reloads

We ran the Windows x64 build of [Caddy 2.11.4](../release/artifacts/recipes/caddy/recipe.toml)
with `persist_config off` and a Unix-domain admin socket under a temporary
`PV User/.pv/run/` directory. Caddy served HTTP on a high loopback port.
An invalid Caddyfile returned HTTP 400 and the site kept serving its previous
response. We changed the response body on every valid reload and checked it
through the site.

- With Windows curl, 10 of 20 consecutive `POST /load` requests got an empty
  reply. The previous response remained active each time. Polling `GET /config/`
  before each load let all 20 updates through.
- With a direct Winsock client, an immediate site request after an accepted
  reload sometimes disconnected. In one run, the next four site requests
  each timed out after three seconds.
- In two further Winsock runs we polled `GET /config/` **after** each accepted
  load, then requested the site. The first admin read got no response each
  time. A second read 50 ms later succeeded. All 20 site checks returned the
  new response, with the same Caddy process throughout each run.

[PV checks admin readiness at startup](../crates/daemon/src/gateway.rs).
Try the [same bounded read](../crates/daemon/src/caddy_admin.rs) after an
accepted Windows reload, before checking the site. Preserve the
[unknown-outcome rule](../DESIGN.md#gateway-and-worker-reload-contract)
if the load itself gets no reply. Never resend a possibly accepted load.
The cause of the disconnects and behavior under concurrent traffic remain open.

[#609's forced reload](https://github.com/prvious/pv/blob/cd2db0e90ba3a4a48bb52bb5c4a405b043649530/crates/daemon/src/gateway.rs#L2397-L2479)
is a separate startup case. A newly started Gateway may retry issuance of
its health certificate once on the same process. Require the expected TLS
alert, a matching fresh Caddy log event, verified ownership and unchanged
configuration. On Windows, test delayed admin readiness and log rotation.
Skip the forced reload if Caddy's scheduled retry leaves time to issue the
certificate and verify HTTPS before the service deadline, or if the log
evidence is ambiguous. This does not apply to FrankenPHP workers or to a
lost response from `POST /load`.

### FrankenPHP behind the HTTPS Gateway

We ran Caddy 2.11.4 and FrankenPHP as separate Windows processes on high
loopback ports, each with its own admin socket. The test client connected
directly to loopback, verified a temporary certificate and requested
`acme.test` and `api.acme.test` over HTTPS. This bypassed system DNS and
machine trust. We used the [PV routing rules](../crates/daemon/src/gateway_config.rs)
with direct TCP binds and a test certificate.

The upstream [FrankenPHP 1.13.3 Windows archive](https://github.com/php/frankenphp/releases/expanded_assets/v1.13.3)
included PHP 8.5.12. The [1.14.1 archive](https://github.com/php/frankenphp/releases/expanded_assets/v1.14.1)
included PHP 8.6.0. Each archive's CLI and web request reported the same
PHP patch and the same loaded extensions apart from the server's own
`frankenphp` module. Neither archive matches PV's pinned PHP 8.5.7 and
FrankenPHP 1.14.1 pair. PHP 8.6 was a comparison only.

- **Valid changes.** Switching document roots between two sites worked.
  During repeated reloads, concurrent requests sometimes returned HTTP 500
  during worker changes or disconnected during Gateway changes. Checks
  after the accepted loads passed.
- **Syntax errors.** Both servers rejected an unknown directive with HTTP
  400 and kept serving the previous site.
- **Failure during activation.** We deliberately added a worker listener on
  a busy loopback port. `frankenphp validate` passed and `POST /load` returned
  HTTP 400. On both builds, repeated rejections eventually left the
  [static health route](../crates/daemon/src/gateway_config.rs#L104-L125)
  answering successfully while the Project and a separate PV-owned PHP
  script returned HTTP 500. Restarting only the worker with the previous
  configuration restored both PHP responses. The Gateway PID stayed the same.

The extra listener was a test case. We have yet to reproduce this failure
with a configuration generated by PV during normal Project changes.
[PR #591](https://github.com/prvious/pv/pull/591) already upgraded FrankenPHP
to 1.14.1 and made the Gateway close idle upstream connections on reload.
Repeat the test with PV's own builds and send the PHP request directly to
the worker as well as through the Gateway to isolate forwarding failures.

### Real database experiments

Temporary programs simulated the monitor and daemon. Each SQL test used a
private data directory, a committed row and a second connection holding an
uncommitted insert. After each restart we checked which rows survived and
verified that a new write succeeded. These tests covered process loss with
the OS still running. They do not establish power-loss durability.

**Native Windows, PostgreSQL 18.7 and MySQL 8.4.13 (InnoDB).** PostgreSQL's
client backend was in the job. MySQL started two `mysqld.exe` processes and
the server PID differed from the launcher PID.

| Job ownership at monitor death | Result |
| --- | --- |
| Monitor alone, three crashes per engine | Every observed job process exited. Both launchers reported exit code 0. Both databases logged recovery on restart. PostgreSQL's control file still said `in production`. Only committed rows survived. |
| Monitor and simulated daemon, one run per engine | The live transaction and server survived monitor death. The daemon could query the server and use `pg_ctl stop -m fast -w` or `mysqladmin shutdown`. Both jobs emptied. PostgreSQL recorded `shut down`. Both restarted without crash recovery and only committed rows survived. |

The Windows tests used `synchronous_commit=on` and
`innodb_flush_log_at_trx_commit=1`. Repeat with PV's defaults for
[PostgreSQL](../crates/daemon/src/managed_resources/postgres.rs) and
[MySQL](../crates/daemon/src/managed_resources/mysql.rs). With PostgreSQL's
[asynchronous commits](https://www.postgresql.org/docs/18/wal-async-commit.html),
a crash can lose recently acknowledged writes.

**Linux comparison, Ubuntu 22.04 under WSL.** No macOS runtime or Windows
Redis build was tested. Each server survived loss of its monitor. The
replacement process got `ECHILD` from `waitpid` for all three.

- **PostgreSQL 18.7.** Fast shutdown worked with a live transaction. With
  a deliberately paused backend, the [usual escalation](../crates/daemon/src/supervisor.rs)
  after 60 seconds let the postmaster terminate the backend within the next
  10 seconds. Restart required WAL replay. In a separate run, `pg_ctl -m fast -w`
  reported success even though a concurrent immediate shutdown caused recovery.
  Killing the postmaster directly in another run left the paused backend alive
  outside the empty group until we resumed it.
- **MySQL 8.4.13.** The connection was a thread in `mysqld`. After `SIGTERM`
  and restart, only the committed row remained.
- **Redis 8.8.0.** A `BGSAVE` child shared the server's process group. Both
  exited after `SIGTERM` to the server. With append-only persistence and
  `appendfsync always`, the test values survived restart.

### Mailpit and RustFS

We checked the SHA-256 digests of the upstream Windows x64 archives and ran
both services on loopback with temporary data. We repeated the restart
checks under a profile path containing spaces and non-ASCII characters.

- [Mailpit 1.35.0](https://github.com/axllent/mailpit/releases/expanded_assets/v1.35.0)
  accepted [PV's launch arguments](../crates/daemon/src/managed_resources/mailpit.rs).
  The dashboard responded and a message sent to the local SMTP listener
  appeared in the API before and after restart.
- [RustFS 1.0.0-beta.9](https://github.com/rustfs/rustfs/releases/expanded_assets/1.0.0-beta.9)
  treated spaces in the [absolute data path](../crates/daemon/src/managed_resources/rustfs.rs)
  as separators between storage locations and refused to start. Launching
  from the track directory with `data` as the relative argument worked.
  We created a bucket, wrote an object, listed and read it before and after
  restart, then deleted both. Investigate the `Metacache listing quorum failed`
  log entry for `config/iam/` that appeared on each start.
- Both services exited with code 0 on Ctrl+C in an isolated console.
  Ctrl+Break worked for Mailpit but RustFS exited with `0xC000013A`.
  Verify shutdown through PV's monitor before relying on either signal.

## Project hooks

In both `prepare` and `setup`, a plain string runs on every platform. An
entry with `os` and `run` runs only on the listed platforms. The
[parser](../crates/config/src/parser.rs) preserves all entries when PV rewrites the file.

```yaml
hooks:
  prepare:
    - os: linux
      run: ./scripts/prepare-linux.sh

  setup:
    - composer install
    - os: windows
      run: |
        $env:APP_ENV = 'testing'
        php artisan migrate
    - os: [macos, linux]
      run: APP_ENV=testing php artisan migrate
```

- Validate the whole file. Require both `os` and `run` in a mapping. Accept
  `windows`, `macos` and `linux` as a single name or a nonempty list. Require
  a nonempty command. Reject unknown OS names and extra keys, including
  `shell`, even on steps that will be skipped.
- Filter each phase by the host OS before checking [hook approvals](../DESIGN.md#approving-hook-commands).
  Preserve list order. Require approval for every matching command across
  both phases before running any. Show the shell and exact command during
  review and require fresh approval if either changes.
- Use Windows PowerShell 5.1 on Windows and [`/bin/sh`](../DESIGN.md#running-a-hook-list)
  on macOS and Linux. Use the same interpreter for the CLI and daemon regardless
  of the interactive shell. Keep PV's PHP and Composer first on the hook `PATH`.
- Each list item runs in a fresh process. A multiline `run` block is one
  item. We verified with Windows PHP 8.3.9 that the PowerShell assignment
  above reached PHP in the same block and stayed out of the next process
  on PowerShell 5.1 and 7.

Teams with POSIX-specific commands should limit them to the relevant systems
and supply a Windows equivalent where needed. A command can invoke another
interpreter explicitly, for example `pwsh -File scripts/setup.ps1`.

### Hook environment

After approval, load the shell selected during setup, enter the Project
directory and capture its environment once per run. This includes profile
startup for automatic worktree hooks. A [terminal `pv link`](../crates/cli/src/commands/project_hooks.rs)
shares one capture across `prepare` and `setup`. The [daemon](../crates/daemon/src/hooks.rs)
captures once for each approved run. Skipped hooks and `pv hooks:trust`
never start the shell.

Run each step in a fresh Windows PowerShell 5.1 process with `-NoProfile`.
For example, a directory added to `PATH` by the PowerShell 7 profile is
available to every step. Shell aliases and functions stay in the capture
process. Apply [PV's usual environment precedence](../DESIGN.md#running-a-hook-list)
so PV's PHP and Composer win. Follow the [existing capture rules](../DESIGN.md#capturing-the-login-shell-environment)
for timeouts and errors. A failed capture stops the run before the first
command. Keep captured values in memory and out of logs, job records and
diagnostics.

## Updates without Developer Mode

**Current macOS and Linux behavior.** When the app changes, `pv update`
[switches the active symlink](../crates/state/src/app_release.rs) and restarts
the daemon. PHP workers and databases keep running. Linux can adopt the
running Gateway. [macOS restarts it](../crates/cli/src/commands/daemon.rs#L124-L128)
so launchd can reopen ports 80 and 443. This briefly interrupts `.test`
requests. The [current updater](../crates/cli/src/commands/update.rs#L709-L758)
also tries to restore a replaced helper when it rolls back the app.

**Windows behavior.** Install and update PV without enabling
[Developer Mode for symbolic links](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-createsymboliclinkw).
Use the [tested directory junction](#switching-the-active-pv-release) for
both the app and each Managed Resource track. With shell integration enabled,
put `%USERPROFILE%\.pv\bin\current` on the user `PATH`. Point it at
`%USERPROFILE%\.pv\bin\releases\<version>\bin` so `pv.exe`
and the project-aware PHP and Composer launchers switch together. Keep
the helper candidate outside that command directory. Each resource's
existing [`current` pointer](../crates/resources/src/install.rs) uses
the same mechanism to select its own release directory.

Validate that each junction targets the expected release under PV's own
release directory before updating. Leave an already correct junction in place.
If the new daemon fails its health check, switch the junction back to
restore the previous app and its shell settings.
Follow [simplification decision 5](simplification-plan.md#6-decisions) for
the helper. Keep the newer helper and report any mismatch after rollback.

Keep monitors and their runtimes running through the app switch. Retain
the active and previous releases. If an older release is still in use,
retry cleanup on a later update. A Managed Resource update can still
restart the service being upgraded.

Test interrupted updates, invalid junction targets, rollback, removal of
old releases and concurrent commands on each supported Windows version.

## Implementation proposals and remaining checks

### Startup and permissions

Try Task Scheduler for sign-in and crash restart. Check battery operation and
the [default 72-hour execution limit](https://learn.microsoft.com/en-us/windows/win32/taskschd/tasksettings-executiontimelimit).
Verify that restarting the task leaves existing monitors alive.

Test setup as a standard user with a different administrator approving
elevation. Verify that a second account cannot use or replace the helper,
then confirm it can complete setup after the original owner uninstalls.

For [#609's reuse of unchanged private files](https://github.com/prvious/pv/blob/cd2db0e90ba3a4a48bb52bb5c4a405b043649530/crates/state/src/fs.rs#L78-L120),
verify the file and its parent have the expected owner and Windows access
permissions. Test a file with identical bytes but broader permissions, a
hard link and a redirected path. None should qualify for reuse.

### Gateway port policy

Use [PV's standard ports](../DESIGN.md#low-ports) exclusively for the Gateway.
Never fall back to an alternate port when either one is occupied.
On macOS and Linux the daemon [passes open listeners to Caddy](adr/0015-launchd-and-kernel-opened-low-ports.md).
On Windows let the monitored Caddy process [bind directly to IPv4 loopback](https://caddyserver.com/docs/caddyfile/directives/bind).
Keep the explicit HTTP redirect and [disable Caddy's automatic redirects](https://caddyserver.com/docs/caddyfile/options#auto-https).

If another program holds port 80 or 443, stop first-time setup before daemon
registration. Report the port and, when available, the owning program and PID.
Leave the other program alone. If a conflict develops after setup, keep
workers and backing services running, report the Gateway failure in
`pv doctor` and retry automatically when the ports are free. Test wildcard
listeners, conflicts during startup and recovery after the listener exits.

### DNS and HTTPS

- Prefer `127.0.0.2:53` for the resolver. [NRPT nameservers](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gpnrpt/06088ca3-4cf1-48fa-8837-ca8d853ee1e8)
  take addresses or names. If port 53 is occupied on that address, try another
  loopback address and update only PV's rule. Keep Gateway traffic on `127.0.0.1`.
- Check the effective policy and a fresh lookup. [Domain Group Policy can override
  local rules](https://learn.microsoft.com/en-us/windows-server/networking/dns/name-resolution-policy-table).
  Fail setup with repair guidance when `.test` cannot resolve. Preserve foreign
  rules and repair only PV's settings. Test with a VPN, across reboot and after
  uninstall. [Microsoft's NRPT specification](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gpnrpt/dc820b87-120d-48c4-8fc4-66966b463d2f)
  lists Windows 11 without an edition restriction. Verify Home and Pro directly.
- The [Local Machine store](https://learn.microsoft.com/en-us/windows-hardware/drivers/install/local-machine-and-current-user-certificate-stores)
  extends trust beyond the installing account. [PV's CA](../crates/platform/src/ca.rs)
  has no DNS name constraint limiting it to `.test`. Protect the key with Windows
  file permissions. Verify the CA by fingerprint and remove PV's trust on
  `pv ca:untrust` and uninstall. Test browsers, PHP streams, cURL and Composer
  against both Project and public HTTPS endpoints.

### HTTPS trust for managed PHP

Public HTTPS must work by default in PV-managed PHP and Composer. PV sites
must also work while PV's CA is trusted. Check both PHP streams and cURL
in the CLI and FrankenPHP workers. As on [macOS](user/README.md#https-certificate-trust),
developers configure extra roots for corporate proxies or internal sites
when needed. PV does not have to copy private roots from Windows.

Keep [PHP streams on Windows trust](https://github.com/php/php-src/blob/php-8.5.7/ext/openssl/xp_ssl.c#L820-L853).
For [cURL and Composer](#https-from-php-and-composer), use public roots
plus PV's public CA only while it is trusted. Respect explicit CA settings
and scope defaults to PV's managed processes. Test a user-supplied private
root. After `pv ca:untrust` or uninstall, verify that PV's CA is gone from
the managed defaults and fresh clients reject the local certificate.

### PHP versions for the first Windows release

Prove the full `pv link` flow with PHP 8.5 first. The first Windows release
must support all [three tracks](../release/artifacts/recipes/php/tracks.toml)
alongside one another. Check that Projects selecting 8.3, 8.4 or 8.5 in
`pv.yml` get the requested version in the terminal and browser.

[FrankenPHP runs natively on Windows](https://github.com/php/frankenphp/blob/main/docs/production.md#deploying-on-windows).
Its [Windows build](https://github.com/php/frankenphp/blob/v1.14.1/.github/workflows/windows.yaml#L111-L134)
selects the newest PHP package. For PV, pin each track's Windows x64
thread-safe PHP archive and matching development pack. Use the archive's
`php.exe` for the CLI and build FrankenPHP against that same release.

We inspected the [official ZIP listings](https://downloads.php.net/~windows/releases/archives/)
for the recipe's PHP 8.3.31, 8.4.22 and 8.5.7. All three contained `php.exe`,
`php8ts.dll` and `php8embed.lib`. Each development pack included `php_embed.h`
and `php8ts.lib`. The builds remain unverified. Run one linked Project per
track simultaneously and compare `PHP_VERSION` and loaded extensions in
the CLI and a real web request for each Project.

### Managed Resources for the first Windows release

Follow [the existing setup defaults](../DESIGN.md#setup). On a fresh machine
install Caddy 2, Composer 2, PHP and FrankenPHP 8.5, MySQL 8.4, PostgreSQL 18,
Redis 8.8, Mailpit 1 and RustFS 1. Start backing services only when a Project
needs them. Repeat setup respects prior uninstalls and existing track choices.
The choice of native Windows distribution for Redis 8.8 remains open.

Offer PHP 8.3 and 8.4, MySQL 8.0 and [9.7](https://dev.mysql.com/doc/refman/9.7/en/windows-installation.html)
and [PostgreSQL 17](https://www.postgresql.org/download/windows/) on demand.
MySQL 8.0 is a compatibility track under
[revised decision 10](https://github.com/prvious/pv/blob/f11410674ef44fdbf4bee19b2c73fb325636b79d/docs/simplification-plan.md#L641).
Include [pgvector](https://github.com/pgvector/pgvector#windows) with both
PostgreSQL tracks and test `CREATE EXTENSION vector` on each.

### Recovery after a rejected PHP worker reload

**Decision.** Preserve the [existing reload contract](../DESIGN.md#gateway-and-worker-reload-contract)
on Windows. After a definite rejection, restore the previous files, report
the error and keep the worker running. Keep the separate validation step.
This investigation does not block Windows support.

[PR #599](https://github.com/prvious/pv/pull/599) handles failed upgrades.
When an updated worker cannot be configured, validated or started, the
[update job](https://github.com/prvious/pv/blob/f11410674ef44fdbf4bee19b2c73fb325636b79d/crates/daemon/src/jobs.rs#L1236-L1286)
restores the previous PHP and FrankenPHP pair unless either release was
revoked. Caddy can roll back independently. Leave those decisions with the
update job.

The [Windows experiment](#frankenphp-behind-the-https-gateway) exposed a
[different failure](simplification-plan.md#34-gateway-reloads). An existing
worker can reject a configuration change and still answer its static health
check while PHP returns HTTP 500. No release changed. First try to reproduce
this with PV's own builds on macOS and Linux and a PV-generated configuration
on Windows. Confirm that PHP works before the reload and fails consistently
afterwards, even when contacted directly. If the probe cannot distinguish
broken PHP from a busy worker or a custom `php.ini`, keep the current policy.

#### Conditional proposal for the shared daemon

Only consider automatic replacement once those checks establish a reliable
way to detect failure. Changing the guarantee that rejection preserves the
worker PID would require updating the shared reload contract.

Keep the static `/__pv/health` check for routine use. In the
[worker Caddyfile](../crates/daemon/src/gateway_config.rs), add one exact route
for `/__pv/check.php` on the existing `pv-worker.localhost` site. Point it
at a PV-owned directory containing a script that only runs
`<?php echo 'pv-php-ok';`. Connect directly to the worker's loopback port
with that Host header. No Project route, application bootstrap or new port
is needed.

1. In [the reload transaction](../crates/daemon/src/gateway.rs), handle a
   definite worker rejection separately from an unsent request or an unknown
   outcome. Restore the previous Caddyfile and site fragments. Keep the
   replacement marker set while checking PHP.
2. Reuse [the readiness checks](../crates/daemon/src/supervisor.rs) and the
   existing five-second reload budget. Verify ownership before each attempt.
   A successful response must contain exactly `pv-php-ok`. If it arrives,
   keep the worker and record the previous configuration as applied.
3. A timeout, disconnect or probe blocked by `php.ini` is inconclusive.
   Report it and follow the existing rejection path, which preserves the
   worker and restores the previous applied fingerprint. Only consider
   replacement if a previously working PHP probe consistently fails after
   rejection. Verify the same monitor owns the worker and the
   restored files match the previously applied fingerprint. If either
   check fails, report the failure and leave recovery pending. Otherwise,
   use the existing monitored stop and start path once for that runtime
   key, on its original port. Verify admin readiness and both health checks
   before declaring recovery. Projects sharing the worker may briefly lose
   requests.
4. On either successful path, use [`ConfigUpdate::Restored`](../crates/daemon/src/supervisor.rs)
   to record the old configuration as applied and keep the rejected one as
   desired. Report the original rejection even after recovery. If recovery
   fails, report both errors and never mark an unverified worker healthy.

Leave Gateway rejections and unknown load outcomes on their existing paths.
Never submit a second load to a worker whose first load might still complete.
Extend the [reconciliation tests](../crates/daemon/tests/it/gateway_reconciliation.rs)
with a healthy rejection, a transient disconnect, a persistent PHP failure
and loss of ownership. Check the affected PID, unrelated PIDs, restored
routes and retry state. Test busy workers and custom `php.ini` settings
that can block the probe before enabling automatic recovery.

### Gateway, PHP and distribution

- Keep the standalone Caddy Gateway and FrankenPHP workers. Preserve the
  private admin endpoints. Repeat the [reload tests](#frankenphp-behind-the-https-gateway)
  with PV's own builds on all three tracks. Investigate failed requests
  during successful reloads. Verify that [Windows socket permissions](https://devblogs.microsoft.com/commandline/af_unix-comes-to-windows/)
  exclude a second account both at startup and after reloads.
- Adapt the [extension catalog and configuration paths](../crates/resources/src/php_extensions.rs)
  so requests for unavailable extensions such as `pcntl` and `posix` produce
  PV's usual warning. Keep CLI and browser extensions aligned for served Projects.
- Evaluate owner-restricted Windows named pipes for the CLI, daemon and monitors.
  Verify Windows artifact packaging and installation for each track.

## Earlier research

The July [portable platform design](https://github.com/prvious/pv/blob/bd463a3333eb0a012e8f045a05e43a98e01f65e5/docs/superpowers/specs/2026-07-19-portable-platform-architecture-design.md)
and [implementation plan](https://github.com/prvious/pv/blob/bd463a3333eb0a012e8f045a05e43a98e01f65e5/docs/superpowers/plans/2026-07-19-portable-runtime-compile-foundation.md)
covered compilation and explicit unsupported operations. [Commit 76412873](https://github.com/prvious/pv/commit/76412873d471b92ed2a3b6b5d8ff119e6c78ff8b)
removed those stubs. The August [Windows Gateway and parking research](https://github.com/prvious/pv/blob/bd463a3333eb0a012e8f045a05e43a98e01f65e5/docs/2026-08-13-windows-gateway-parking-research.md)
anticipated the Caddy admin API. PV later [replaced TCP admin ports with private sockets](https://github.com/prvious/pv/commit/14b111869a3b9635e66214295c21d5a7c6eedbd1).
Automatic directory parking is a separate feature.
