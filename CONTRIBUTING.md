# Contributing

## Error Handling

Use both `thiserror` and `anyhow`, with clear boundaries.

Use `thiserror` for domain and library crate errors. Crates such as `state`, `config`, `resources`, `macos`, and daemon internals should expose typed errors so callers can make decisions from variants instead of parsing strings.

Use `anyhow` only at application and orchestration boundaries, such as CLI command handlers, daemon job entrypoints, setup/update orchestration, release tooling, and tests. Add context there before converting errors into user-facing reports.

Domain crates should not expose `anyhow::Result` from public APIs. Prefer `Result<T, CrateError>` where `CrateError` is a `thiserror` enum.

Use typed error variants when PV needs different behavior for different failures, such as invalid Project config, daemon unavailable, protocol mismatch, checksum mismatch, manifest incompatibility, port conflict, non-PV-owned system config, migration failure, or Resource allocation failure.

Tests should prefer asserting typed error variants over substring assertions when the error comes from a domain crate.

In production, propagate or handle errors explicitly. Use `.expect("why this cannot fail")` only for real invariants. Tests may freely use `panic!`, `unreachable!`, `.unwrap()`, and `.expect()`.

## Testing

For running tests, we recommend [nextest](https://nexte.st/).

Some tests require `python3` on `PATH`: a hook cleanup test in `platform`, and `pv-release`'s installer and smoke tests. They use only Python's standard library; no Python packages or virtual environment is required.

The `pv-release` workflow readback test also requires `jq` on `PATH`; it executes
the workflow's metadata comparison and success-summary script locally.

To run a specific test by name:

```shell
cargo nextest run -E 'test(test_name)'
```

To run all tests and accept snapshot changes:

```shell
cargo insta test --accept --test-runner nextest
```

To update snapshots for a specific test:

```shell
cargo insta test --accept --test-runner nextest -- <test_name>
```

On macOS, `scripts/test.sh` runs `cargo nextest run` several times faster by keeping the
tests' temporary files on a RAM disk. It passes its arguments to nextest:

```shell
scripts/test.sh --workspace --all-features
```

PV syncs every file it writes to the drive. A Mac's drive completes a few hundred of those
syncs a second however many tests are waiting, so the tests queue for it. The RAM disk holds
up to 4 GB and is ejected when the run ends. On other systems the script runs nextest
unchanged.

On the RAM disk a test spends about half its time waiting for a process or a file event, so
the script runs twice as many tests at once as the machine has cores. `--test-threads`
overrides that.

The script moves the temporary directory, so its path changes length. A snapshot of wrapped
terminal output must not depend on that length: give the test a terminal width that wraps the
path however short it is.

## Fixture Lifecycle

Tests that start long-running Managed Resource or Gateway runtimes run them
under the test monitor. Fixture setup calls `pv_fake::install_monitor(paths)`.
That links the daemon's `pv-monitor` example into the test's PV home as its
`pv` binary and gives the monitors the test process's lifeline. Capture
assertions while the runtime is live, then use explicit cleanup where the guard
exposes it so cleanup failures fail the test. If an operation has already
failed, preserve that primary failure while also reporting cleanup failures.
Cleanup goes through `stop_recorded_runtimes` or
`supervisor::stop_subject`. The runtime's monitor stops its whole
process group and waits for the members to exit. PV removes the records only
after that verified stop.

Fixture guards also clean up from `Drop` where they can, so normal return,
early return, panic unwind, and cancellation cannot bypass teardown. The
fallback uses an independent cleanup runtime and reports failures, because
`Drop` cannot return them to the test. Whenever the test process exits, even by
SIGKILL, its lifeline closes and every monitor it started stops its runtime's
process group and exits. If a monitor can't prove the group is gone, it keeps its
records for recovery, so check for leftover processes after an unexplained
failure.

Long-running fixtures that stand in for a runtime use `pv-fake`, not a script.
`pv_fake::install(executable, persona)` places a native fake at the
runtime's executable path. The fake exits when the test process that installed
it dies, SIGKILL included, so it needs no parent watcher. It records its
lifecycle in `<executable>.pv-fake.events.jsonl`. `cargo nextest run` builds it
as the daemon's `pv-fake` example, but runs narrowed with `--lib` or
`--test <name>` do not; filter with `-E` instead. A fake from an older build
refuses to start and says how to rebuild. Explicit cleanup still applies. To stop a fake at a known point, pass `FakeSettings` to
`pv_fake::install_with_settings` and wait on its events, such as `held` and
`descendant_spawned`, instead of marker files. Steer a running Gateway fake
with `pv_fake::write_gateway_control`, which rejects unknown keys.

Pass `RuntimeCatalog::without_adapters()` to `RunningDaemon::start_with_catalog`
to make manifest fetches fail immediately on a closed loopback port. Use
`RuntimeCatalog::new` with a scripted client to supply a manifest.

Test daemons use `HostIntegration::isolated(pv_fake::ports()?)` to bind the
Gateway to two test ports and leave system DNS and certificate trust alone.
Only `pv daemon:run` passes `HostIntegration::production()`, because launchd's
sockets, ports 80 and 443, and the privileged helper that repairs DNS belong to
the machine's own PV. A fake's `started` event lists the sockets it
inherited, so a test can check that only the Gateway gets the listeners.

Every daemon an integration test starts is started right after
`file_events::wait_for_file_events_before_now()`. FSEvents numbers a write
some milliseconds after it happens, and a new stream receives the events
numbered after it starts, so without the wait the daemon's watcher can receive
the test's own setup writes, such as a `pv.yml`, and request a reconciliation
the test didn't expect. The watcher's unit tests wait the same way before
starting a watcher.

A port a test hands to a fake, a runtime, or `pv.db` comes from
`pv_fake::port()` (or `pv_fake::ports::<N>()` for several), never from binding
port 0 and closing the listener, which lets another test take the port before it
is used. The pool's ports are below every OS's outgoing-connection range and
away from PV's own ports, and each block is held under a file lock, so
concurrent test runs, including runs in other worktrees, never get the same
port. A test that starts a daemon first calls `pv_fake::seed_dns_port(paths)`: a
restart rebinds the saved DNS port without retrying, and a first start gives up
after 10 tries when many tests start daemons at once.

Shell scripts remain only where a test needs what the fake doesn't do: the
process-group tests, which need a child that outlives its parent or ignores
SIGTERM. A script that stays alive must give up on its own, so a test that dies
before stopping it leaves nothing running for long, but not before the CI
profile's 120-second test limit, so a stalled test can't pass because its
fixture already exited; the supervisor tests' `IDLE_SHELL_LOOP` gives up after
150 seconds. When a test reads a PID a script reports, make sure it can't read
it half written: have the script write it to a temporary file and rename it
into place, or wait for a later signal, such as the complete line or a ready
file written afterwards.

Use the CI nextest profile for CI runs (`cargo nextest run --profile ci`). It
warns after 60 seconds, terminates a wedged test after 120 seconds, and allows
10 seconds for graceful exit. The default profile remains available for tests
with intentionally longer limits.

CI records each test run and uploads it as a `nextest-run-<runner>` artifact
holding every test's duration and output. Native Linux daemon registration
tests have a separate `nextest-system-run-<runner>` artifact. CI pins nextest
0.9.146 because the recording format is experimental, so use the same version
locally. To see where time goes, download a recording and open its trace in
[Perfetto](https://ui.perfetto.dev):

```shell
gh run download <run-id> -n nextest-run-macos-15-intel
cargo nextest store export-chrome-trace nextest-run.zip -o trace.json
```

`NEXTEST_EXPERIMENTAL_RECORD=1 cargo nextest replay -R nextest-run.zip` replays
the run in the terminal.

Runtime cleanup must never discover ownership through process-name scans or
signal a PID found only in a record. A runtime is stopped through its monitor.
If the monitor has died, recovery signals the runtime's process group only
while the runtime identity and boot session in the monitor's record still
match. A test may signal and reap a child it directly spawned and still owns. These
guarantees do not cover machine or kernel failure, a test process that is
stopped rather than killed (its fakes keep running), or descendants that
deliberately escape their owned process group.

## Time in Tests

PV reads the time and waits only through `platform::clock`: every limit it
gives up after, every schedule, every poll. Clippy rejects
`std::thread::sleep`, `Instant::now`, `Instant::elapsed` and Tokio's timers
everywhere else, tests included.

A test never waits out or shortens a limit PV owns. It makes the failure happen,
and how depends on the kind of failure:

1. **A crash, or an error PV gives up on at once.** Make pv-fake fail
   immediately, for example with `validate_exit_code` or a Gateway control
   response. No limit is involved.
2. **A freeze, or a failure PV retries until a limit passes.** Hold pv-fake
   (`start_hold_until`, a load gate, `TcpHolder`) and move PV's clock past the
   limit.

To move the clock, call `platform::clock::install_fake_for_test()`, then
`advance_when_waiting(&LIMIT)`. It waits until PV waits on that named limit and
moves time to the moment the limit passes. When PV waits on the test's own
thread or on a blocking thread, use `advance_when_waiting_in_background`
instead. `is_waiting(&LIMIT)` says whether PV waits on a limit now, without
moving time. The fake covers the whole test process, which nextest's
process-per-test model keeps safe.

Before a test waits on anything, ask:

| Question | Then |
|---|---|
| Is it a limit or schedule PV owns? | Install the fake clock and `advance_when_waiting` past it. |
| Is it another process or task reaching a point? | Wait on a handshake: a pv-fake event, a gate file, a channel. |
| Does it prove that something doesn't happen? | Advance the clock past the moment it would, then assert, or check `is_waiting`. |
| Is it a peer that never answers? | Use `std::future::pending()` or a held pv-fake. |

What remains is a real wait. Ticks of 100 ms or less between checks go through
`clock::poll` or `clock::poll_blocking`. Guards against a hung process,
deadlines for an event, and the rare wait nothing can signal go through the
test-only `clock::real` (`now`, `elapsed`, `timeout`, `sleep_blocking`), so
each one is named.

## Formatting

```shell
# Rust
cargo fmt --all
```

## Linting

Linting requires [shellcheck](https://github.com/koalaman/shellcheck) and
[cargo-shear](https://github.com/Boshen/cargo-shear) to be installed separately.

```shell
# Rust
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

# Shell scripts
shellcheck <script>

# Unused Rust dependencies
cargo shear
```

Clippy reports warnings in local runs by default. CI passes `-D warnings` to make them errors.

The root `clippy.toml` restricts raw filesystem methods, process spawning, environment access, timers (see [Time in Tests](#time-in-tests)), and unsafe zero-initialization. The workspace also checks direct printing and `dbg!` in production and requires `SAFETY` comments for unsafe blocks. Tests may print and use `dbg!`.

Use PV helpers for permissions, atomic writes, injected test homes, structured output, and diagnostics.

Any runtime that outlives the command that starts it goes through the supervisor.
One-shot commands can use `Command::status` or `Command::output`. Clippy checks
`Command::spawn` so the code that owns a child also accounts for its cleanup.
Tests that need to control a direct child use `pv_fake::ChildGuard::spawn`.

The Cargo workspace enables these lints through `[workspace.lints.clippy]`. Every workspace package should opt in with `[lints] workspace = true`.

If a lint must be silenced, prefer `#[expect(...)]` over `#[allow(...)]`, and keep the reason local and specific.

For example, a filesystem helper that intentionally wraps direct `std::fs` calls should use a narrow expectation on the smallest possible item:

```rust
#[expect(
    clippy::disallowed_methods,
    reason = "PV filesystem helper owns direct filesystem access"
)]
fn write_atomically(...) {
    // ...
}
```

Do not add broad Clippy ignores for convenience.

## Windows development

Use an x64 MSVC Rust toolchain and a non-elevated PowerShell session on
a local drive. The Unix fixture binary `pv-fake` is excluded on Windows.

```powershell
cargo check --locked --workspace --exclude pv-fake
cargo build --locked -p pv -p pv-privileged-helper
cargo build --locked -p daemon --example pv-monitor
cargo test --locked -p pv-fs
cargo test --locked -p platform -p config -p state -p daemon -p resources -p pv --test windows
```

The manual [Windows resource workflow](.github/workflows/windows-artifacts.yml)
builds candidate archives and runs the real database and Project probes.
To repeat the Project probe locally, put all the trusted candidate archives
in `target/windows-artifacts`, including Composer. It runs the binaries
in a temporary PV home with isolated ports.

```powershell
$env:PV_WINDOWS_ARCHIVES = (Resolve-Path target/windows-artifacts).Path
cargo test --locked -p resources --test windows -- install_native_archives --ignored
cargo test --locked -p pv --test windows -- link_native_project --ignored
```

The machine lifecycle probe changes DNS, certificate trust and services.
It runs only on a disposable GitHub-hosted runner. See the
[Windows journal](docs/windows-journal.md) for the limits of these probes.

## Linux development

Build the pinned Ubuntu 22.04 builder on the host's native architecture:

```shell
docker build -f scripts/linux/builder.Dockerfile -t pv-linux-builder .
docker run --rm --init --volume "$PWD:/src:ro" \
  --mount type=volume,src=pv-linux-target,dst=/target \
  --env CARGO_TARGET_DIR=/target --workdir /src pv-linux-builder \
  cargo nextest run --profile ci --workspace --all-features --locked
```

The builder includes Rust, nextest 0.9.146 and native build tools. It runs as
an ordinary user and provides the glibc 2.35 baseline. Apple Silicon runs ARM64
locally; amd64 uses native CI.

Use a disposable systemd container for system integration:

```shell
docker build -f scripts/linux/test.Dockerfile --build-arg BASE=ubuntu:22.04 \
  -t pv-linux-test:ubuntu-22.04 .
bash scripts/linux/container.sh up ubuntu-22.04
bash scripts/linux/container.sh exec ubuntu-22.04 bash -c 'id; systemctl --user status'
bash scripts/linux/container.sh down ubuntu-22.04
```

Containers mount the source read-only. Test-only linger applies to their user.
Run `shellcheck scripts/linux/*.sh` when changing the scripts.

For Linux acceptance, dispatch `artifact-recipes.yml` on the branch with
`resource=all`, `track=all` and `platform=all-linux`. That run builds every
Linux resource and Composer, then runs every resource track through install,
setup and uninstall on Ubuntu 22.04/24.04/26.04, Debian 12/13 and Fedora 43/44
for both CPUs, uploading each pair's step logs. To re-test acceptance changes
without rebuilding, dispatch it again with `acceptance_run_id` set to that
run. These workflows build and test; publishing stays a separate owner action.

To test another distribution/CPU pair, add it to the acceptance matrix, then
list it in DESIGN.md once acceptance passes on it.

The daemon-registration system test requires a disposable user's real user
manager and refuses an existing PV home, unit file, or loaded service. Build PV
and the daemon examples first, then run as that user with its session-bus
environment intact:

```shell
cargo build --locked -p pv -p daemon --examples --bins
PV_LINUX_SYSTEM_TESTS=1 PV_LINUX_SYSTEM_PV="$PWD/target/debug/pv" \
  cargo nextest run --profile ci --locked -p cli -p daemon --run-ignored only \
  -E 'test(/^linux_daemon_registration_system::/)'
```

The helper lifecycle test needs a fresh disposable systemd machine and a
non-root account with passwordless sudo. Build `pv-helper`, then run:

```shell
PV_LINUX_SYSTEM_TESTS=1 PV_LINUX_SYSTEM_HELPER="$PWD/target/debug/pv-helper" \
  cargo nextest run --profile ci --locked -p cli --run-ignored only -E 'test(/^linux_helper_system::/)'
```

The same binary's kernel port-setting test needs the machine's
`net.ipv4.ip_unprivileged_port_start` at the kernel default, 1024, and no
`/etc/sysctl.d/99-pv-ports.conf`; it puts both back when it finishes. Nextest
serializes all tests in this helper-system binary; separate invocations must also
remain serial.

## Crate structure

Rust does not allow circular dependencies between crates. To visualize the crate hierarchy, install
[cargo-depgraph](https://github.com/jplatte/cargo-depgraph) and graphviz, then run:

```shell
cargo depgraph --dedup-transitive-deps --workspace-only | dot -Tpng > graph.png
```
