# SQLite and shim benchmarks

This workspace package measures PV's SQLite access and real shim dispatch. It depends on the read-only admission and persistent-WAL behavior introduced by [PR #522](https://github.com/prvious/pv/pull/522). All resolver alternatives live inside this package; they do not change PV's production behavior.

These definitions are proposed experiments. Correctness smoke runs are not performance baselines, and this change makes no measured speedup claim. Collect comparable runs before setting regression thresholds or adopting an alternative resolver.

## What each experiment measures

| Experiment | Boundary and state | Cases |
| --- | --- | --- |
| Native database opening | Warm filesystem; separate open/close or explicit open-only interval | Production checked-RO/fallback, writable, raw RO, checked RO |
| Native database closing | Open/write setup excluded; one connection per sample | Clean writable close and dirty-WAL writable close |
| Native resolution | Complete project projection; setup/parity checks excluded | Open/resolve/close, preopened production scan, transactional ancestor lookup, JSON read/parse, preloaded map |
| Fresh process, warm filesystem | Spawn, new session, exec, target exit, pipe collection and wait | Native target, actual PHP/Composer shim dispatch, installed shell wrappers, each state backend |
| First use | Fresh disposable PV home before each sample; OS cache warm | `pv list --json` including layout and migrations |
| First extension overlay | Matching overlay removed before each sample; OS cache warm | Real PHP shim with persisted redis runtime |
| Concurrent access | Independent fresh workers; barrier starts each burst | 1/4/16 readers, 0/1 writer; 50 requests per participant by default |
| Optional kernel-cache cold | Linux `sync` and `drop_caches=3` outside every sample | Direct PHP target, shim dispatch, wrapper, production state, frozen JSON |

Native benchmarks default to 32 projects. `PV_PERF_FULL=1` selects 1, 32, and 256 projects. There are 12 functions, or 36 cases at full scale. Each uses Divan with `sample_size = 1`, `sample_count = 30`, `min_time = 0.1s`, and `max_time = 2s`. Setup creates the real schema/records and checks alternatives against the production projection before timing.

Divan drops returned values after timing: open-only returns its `Database`. Close-only generates inputs before timing and calls `drop` inside the measured function. One iteration per sample prevents batching from retaining multiple connections and changing last-connection/checkpoint behavior. Dirty close excludes the preceding commit's cost. Preopened queries share a connection's SQLite page cache; separate CLI invocations do not.

On Unix, a successful real shim calls `exec` with its database still in scope. Rust destructors do not run on that path. Treat open/drop microbenchmarks as diagnostic components, not numbers to add together to reconstruct shim latency. Real wrapper and direct-dispatch cases cover the actual process path.

## Run locally

Use Rust 1.100.1 and Python 3.10 or newer on Linux or macOS. This package uses the root workspace and lockfile, including the existing CodSpeed Divan 4.7 dependency. No extra registry dependency versions or separate lockfile are needed.

From the repository root:

```sh
cargo +1.100.1 build --locked --release -p pv -p pv-perf --bins
cargo +1.100.1 test --locked --release -p pv-perf
python3 -m unittest discover -s tools/pv-perf -p 'test_*.py'
PV_PERF_FULL=1 cargo +1.100.1 bench --locked -p pv-perf --bench state -- --test
```

The last command executes every native case for correctness, without publishing a timing baseline. Remove `-- --test` to measure native durations locally.

Create a fresh fixture for a process run. All paths passed to the worker are absolute. `seed` refuses an existing database. The generated child environment selects a fixture-only `HOME`; it does not change the caller's home.

```sh
pv_perf_root="$(mktemp -d)"
python3 tools/pv-perf/make_plan.py \
  --worker "$PWD/target/release/pv-perf" \
  --pv "$PWD/target/release/pv" \
  --fixture "$pv_perf_root/process" \
  --output "$pv_perf_root/plan.json" --redis
python3 tools/pv-perf/bench_process.py \
  --plan "$pv_perf_root/plan.json" \
  --output "$pv_perf_root/process-results" --samples 300 --warmups 20
python3 tools/pv-perf/bench_process.py \
  --plan "$pv_perf_root/process/overlay-first-use-plan.json" \
  --output "$pv_perf_root/overlay-first-use" --samples 30 --warmups 1
python3 tools/pv-perf/bench_concurrent.py \
  --worker "$PWD/target/release/pv-perf" \
  --fixture "$pv_perf_root/process/fixture.json" \
  --readers 1,4,16 --requests 50 --output "$pv_perf_root/concurrency"
```

For quick correctness checks, add `--smoke` to `make_plan.py`. It sets every case, including first use and the separate overlay plan, to two samples and one warmup, labeled `correctness_smoke`. Use `--readers 1,4 --requests 2` for a concurrency smoke run. Per-case counts in the plan take precedence over process-runner command-line defaults.

The native target stands in for installed PHP and verifies the target path, arguments, environment, current directory and exit propagation during setup. Composer dispatch and wrapper parity are checked too. It does not execute PHP, run Composer, or load the dummy redis library. A separately pinned real-PHP experiment is needed to measure runtime initialization.

## Read-only and WAL correctness

`production` mirrors the CLI's checked read-only opener: reuse a current read-only database; fall back to writable opening only for the same missing/outdated-schema and write-denied cases; propagate other errors. `ro` uses the lower-level read-only API without the current-schema gate and is admitted only on this already-migrated fixture.

Run the WAL probe on its own fixture. It mutates timestamps, so using an already prepared frozen process fixture would invalidate exact JSON parity.

```sh
"$PWD/target/release/pv-perf" seed "$pv_perf_root/wal" 4 \
  > "$pv_perf_root/wal-fixture.json"
python3 tools/pv-perf/wal_probe.py \
  --worker "$PWD/target/release/pv-perf" \
  --fixture "$pv_perf_root/wal-fixture.json" \
  --output "$pv_perf_root/wal.json" --expect-persistent-wal
```

Writable opens, writes and drops all use the real Rust worker. Python's SQLite is only an explicitly read-only observer; its version is recorded separately from PV's bundled SQLite. The probe checks persistent sidecars and an empty WAL after a quiescent writable drop, an idle read-only connection that does not pin a snapshot, and `BEGIN` plus `SELECT` that does. A pinned reader must retain old state while a fresh worker sees the committed update. After releasing that snapshot, a later writable open/drop must truncate the WAL.

File sizes describe sidecar state, not disk-I/O counters. Probe durations are diagnostics, not latency results. An idle connection is deliberately a separate control from an active read transaction.

## Alternative resolvers and correctness limits

The projection includes project ID, slug, mode, canonical/original paths, hostname, config path, desired PHP track, persisted runtime track, requested/loaded/ignored extensions, and timestamps. Frozen comparisons require exact equality. Rust integration tests cover nested projects, component-prefix misses, resource-only records, full extension metadata, committed updates, selected corrupt metadata, missing state and corrupt state.

`ancestors` performs indexed exact-path lookups from the query's nearest ancestor upward in one read transaction using the existing state transaction helper. It preserves longest component-aware ancestor selection on the current healthy schema. Adoption should reuse production mapping and validation. An unrelated corrupt row encountered by the current all-project scan might never be read by this candidate. Migration, symlink/worktree, invalid-config, default/artifact-change and crash-recovery cases remain necessary before production adoption.

`json` reads, validates and searches a frozen snapshot. The preloaded map is a lower bound excluding loading and invalidation. Both use the same full projection on the same immutable fixture. Neither participates in the concurrent writer experiment. A TTL, main-database mtime, or `PRAGMA data_version` from separate connections is not a live freshness contract. A production file/cache alternative needs atomic publication, invalidation for every relevant input, crash recovery and corresponding correctness coverage before comparison.

During mutation, readers may observe either committed track and must match one full permitted projection, excluding only `updated_at`, which production legitimately changes. Every writer acknowledgement is checked against its requested track and full semantic projection. A fresh read after writers finish must match the final acknowledged state. Cleanup restores track 8.4 and refreshes the snapshot after writers stop; this is not cache invalidation. Changing the desired track clears persisted extension decisions, so run all shim, overlay, frozen-snapshot and optional cold cases before concurrency.

## Reproducibility and interpretation

Process cases are interleaved in deterministic shuffled blocks (default seed 20261201). The timer includes parent-side startup, a new session, execution, pipe collection and wait; direct-target baselines use the same boundary. Output assertions happen after timing. Timeouts terminate only the session/process group owned by that invocation. Supplied targets are short-lived and do not detach from that group.

Artifacts retain the exact plan, raw samples, errors/timeouts, binary hashes, snapshot hash, SQLite inspection, machine and clock metadata. Concurrent results record reader/writer process intervals: overlapping intervals do not prove overlapping SQLite transactions. Failed samples remain in diagnostics and make a cell ineligible for comparison. Summaries report median and p95 only for successful cells, and suppress p99 below 1,000 requests.

Compare the same architecture, runner, compiler, lockfile, binary profile, project count, extension set, query shape and cache protocol. Fixture paths/counts are controlled, but production-generated IDs/timestamps are not byte-identical across independent seeds; alternatives compare within one fixture. Keep Mac, Linux x64, Linux arm64 and cache protocols in separate series. Report uncertainty across repeated paired runs before treating small differences as regressions.

Warmup warms the filesystem/fixture, not the next process's address space. A new PV home measures first-use creation, not cold storage. The optional `make_cold_plan.py`/`evict_linux_caches.py` path requires an explicitly disposable, dedicated Linux runner and privileges. Eviction occurs before every timed child; it does not flush device/controller caches, and Python warms some of its own pages. Label results `kernel-cache-eviction-requested`; never silently substitute a warm run.

## CI and Hobby allocation

The existing `.github/workflows/codspeed.yml` keeps config CPU simulation. A normal Ubuntu job runs Rust/Python correctness gates and real-shim smoke tests on pull requests, pushes, manual dispatches and the weekly schedule, without allocating a Macro Runner. New native jobs pin Rust 1.100.1; both CodSpeed lanes use cargo-codspeed 4.7.0 and action v4.

One serialized Gen1 arm64 Macro job runs weekly or when manual dispatch sets `walltime: true`. Ordinary manual/backtest dispatches default to false. It depends on correctness and has a 30-minute timeout including setup, compilation, measurement and upload. Optional kernel eviction also requires `kernel_cache_cold: true`, off by default. Native Divan metrics go to CodSpeed. External process/concurrency distributions remain raw artifacts. Artifacts are retained for 90 days (14 for correctness diagnostics).

[CodSpeed's public Hobby plan](https://codspeed.io/pricing) provides $50 in monthly credits shared with its agent. The [Gen1 arm64 Macro Runner](https://codspeed.io/docs/features/macro-runners) is listed at $0.032/minute. A proposed envelope of five weekly runs plus eight manual runs at the full 30-minute cap is 390 minutes, or $12.48. This is a planning estimate, not an observed bill or enforced monthly limit. Retries, extra manual runs, agent usage and other repositories share the allowance; GitHub usage is separate. Check the remaining balance before extra runs. This PR does not change billing settings or start a paid benchmark run.

Keep performance informational until stable comparable baselines exist. A skipped or credit-blocked run means **not measured**, not **no regression**.
