# Where PV gets faster

PV sped up most when it could stop repeating the same work. Ten Projects sharing Mailpit and Redis went from **220 ms to 14.7 ms** for a warm system job. With PHP, MySQL, PostgreSQL and RustFS also active, the same job went from **780 ms to 172 ms**. Starting those services with empty data still takes seconds.

On this Mac, a fresh start for ten full-stack Projects went from **4.95 s to 3.50 s**. The first two passes saved less than a millisecond when listing one Project. The later Apple silicon build also reduced executable startup time. With 1,000 Projects and a long history of successful jobs, `pv status --json` fell from 36.3 to 6.7 ms. The size of the workload matters.

The roughly 300 ms figure measures a [hostname change](#where-the-315-ms-went). A [regular HTTPS request](#ordinary-page-requests) to a tiny PHP page over an open connection took 0.25 ms.

**Startup reliability.** Parallel startup exposed an existing lock race. Faster RustFS retries introduced a second failure. Both fixes passed stress tests. The [original Gateway timeout](#why-a-failed-certificate-write-can-outlast-gateway-readiness) remains unexplained. After the [deadline check](#when-pv-can-safely-retry) was added, 37 of 38 temporary write failures recovered in real Caddy. One retry started too close to the deadline to finish. None of 12 ordinary or deliberately slow starts forced a reload. The [failure analysis](#why-an-apparently-successful-start-left-services-unready) distinguishes what we reproduced from what we still don’t know.

**Opening a terminal.** With the new [shell integration](#opening-a-terminal-without-launching-pv), clean zsh on this Mac went from 7.00 to 2.20 ms. Bare zsh took 2.07 ms. The [Apple silicon release build](#starting-the-apple-silicon-executable) also cut about two milliseconds from common commands.

The review covered all 12 workspace packages and nine workflows. The tables use **original → first pass → latest** for revision `f11410674`, the first round of changes and the second round. Later sections give separate comparisons for certificate recovery, the `pv env` command, the Apple silicon build and shell integration. Times are elapsed milliseconds unless otherwise stated. The service tests used temporary homes, independent ports and copied releases on an Apple M4 Pro. Linux command runs used an ARM64 container.

## Why some jobs crossed 10×

A repeated system job checks that PV’s services and the files they use still match the Project settings. In the Mailpit and Redis case, the daemon kept writing the same files and waiting for the drive to finish. One small durable write cost about 9 ms. PV now verifies that the file is private, safe to reuse and byte-for-byte identical. It still repairs a mismatch. PostgreSQL had a different cost. A 30-database job authenticated 71 times. Reusing the connection that had just passed its check reduced that to 11 on the measured PostgreSQL 17 server.

| Warm job, 10 Projects | Original | First pass | Latest | Overall speedup |
| --- | ---: | ---: | ---: | ---: |
| Mailpit and Redis, system job | 219.62 | 13.92 | 14.68 | 14.96× |
| Redis, resource job | 206.86 | 10.82 | 10.70 | 19.34× |
| Full stack, system job | 779.99 | 156.17 | 172.24 | 4.53× |
| MySQL, 30 databases | 330.59 | 108.44 | 113.94 | 2.90× |
| PostgreSQL 18, 30 databases | 934.57 | 179.96 | 169.97 | 5.50× |

Each entry is the median of three independent trial medians of nine completed jobs. We ran all three builds in rotating order. Each had its own matching libraries and monitor, a fresh temporary home and already running services for the timed jobs. Measurement paused during round two. The interrupted sample was discarded and the entire affected trial reran in a new home. The timer includes daemon communication, the work and completion. Each trial verified allocations and health, checked PHP responses for served Projects and tested PostgreSQL restarts where applicable.

A separate run across more scopes on the latest build measured 16.3 ms for the Mailpit and Redis job and 174 ms for the full stack. The first-pass tables below used shared libraries to isolate daemon changes. Small differences vary between runs.

## Where the 315 ms went

The earlier measurement timed one **hostname change among 100 PHP Projects**. PV already had the desired hostname in SQLite. The timer ran from submitting a reconciliation over the daemon socket until it completed. An HTTPS request checked the result afterward. Visiting a page uses the active routing configuration and performs no reload.

In the initial detailed trace, Caddy took 25.7 ms out of 313.2 ms and FrankenPHP took 47.9 ms. In the repeated comparison below, the first-pass job took 313.7 ms. Caddy’s standalone `POST /load` accounted for **8%**. FrankenPHP has its own admin endpoint. Together the two reloads used **23%**. The validation processes run separately, before PV makes either config active.

| Work for one changed hostname | Original | First pass | Latest |
| --- | ---: | ---: | ---: |
| Caddy admin reload | 26.6 | 25.1 | 24.3 |
| FrankenPHP admin reload | 48.5 | 46.6 | 49.2 |
| Validate both configs | 133.6 | 106.5 | 105.1 |
| Write per-Project files | 1,679.6 | 36.2 | 26.4 |
| Write root configs and recovery records | 66.5 | 64.9 | 50.1 |
| Planning, checks, IPC and remaining work | 37.3 | 34.5 | 34.7 |
| **Whole daemon job** | 1,992.1 | 313.7 | 289.7 |

Each column is one measured run, the middle of three trial medians. Each trial alternated one Project between two hostnames seven times. The components partition that same job, with rounding. All three versions validated both candidate configs, kept rollback protection and checked readiness. PV originally issued a full drive flush for each of roughly 200 Project files. Now it syncs the individual files and flushes each private tree once. The latest change avoids a durable write for a validation-only root that gets replaced before activation. PV still makes the published root durable.

### What someone running `pv link` sees

In a separate run with no hooks, the CLI returned after the daemon accepted its request. These are **cumulative** medians from launching the command, over nine new hostnames per size. The last column includes starting a separate `curl` process, checking the temporary CA and verifying the PHP body. Polling SQLite for completion adds roughly a millisecond of resolution.

| Linked Projects | Command returns | Job finishes | Page verified |
| ---: | ---: | ---: | ---: |
| 1 | 10.0 | 196.2 | 207.0 |
| 10 | 10.0 | 208.5 | 218.7 |
| 100 | 11.4 | 336.2 | 346.7 |

### Ordinary page requests

With ten linked Projects, a tiny PHP response took **1.609 ms** on a fresh HTTPS connection and **0.249 ms** on a reused connection. Direct loopback DNS took 49 µs over UDP and 64 µs over a fresh TCP connection. Each of three trials checked a first request, 160 more requests and 400 A queries per transport. HTTPS used a fixed loopback address and verified the certificate. A real application adds its own server work, assets and browser rendering.

## Three ways to start PV

“Fresh” starts with empty service data. “Stopped” restarts services that already have data. “Running” starts only the daemon, which verifies and reconnects to existing processes. Time runs from starting the daemon within a release-mode harness until **exactly one successful startup job** finishes. The harness checks allocation state, runtime health and served PHP responses afterward. The earlier startup timer also requested a foreground system job and could include a second reconciliation. These results supersede that timer.

| Workload | Fresh | Stopped | Running |
| --- | ---: | ---: | ---: |
| Full stack, 1 Project | 3,241 → 3,207 → 2,735 | 775 → 726 → 687 | 84.7 → 27.1 → 25.4 |
| Full stack, 10 Projects | 4,948 → 4,031 → 3,497 | 1,626 → 878 → 852 | 754 → 179 → 187 |
| PHP, 1 Project | 598 → 595 → 579 | 311 → 308 → 243 | 9.85 → 9.21 → 9.22 |
| PHP, 10 Projects | 1,024 → 876 → 856 | 472 → 317 → 258 | 13.3 → 13.6 → 13.3 |
| Mailpit and Redis | 393 → 394 → 401 | 269 → 257 → 203 | 25.9 → 8.78 → 8.23 |
| MySQL | 2,207 → 2,180 → 2,179 | 563 → 547 → 501 | 32.2 → 12.4 → 13.7 |
| PostgreSQL | 1,158 → 1,165 → 1,119 | 287 → 260 → 213 | 35.1 → 22.4 → 21.7 |
| RustFS | 435 → 437 → 434 | 247 → 240 → 226 | 17.3 → 9.06 → 9.52 |
| Gateway only | 258 → 255 → 268 | 149 → 155 → 117 | 6.17 → 6.48 → 6.43 |

Each value is the median of five instances. All include the Gateway. The full stack also includes FrankenPHP, MySQL, PostgreSQL, Mailpit, Redis and RustFS. The harness uses isolated host integration, one PHP version, a seeded local CA and matching support libraries and monitor for each revision. The order of the three revisions rotates across trials. Installation, downloads, OS registration and trust prompts are outside these timings. For one fresh full-stack Project, the latest runs ranged from 2.63 to 2.75 s.

- **Fresh databases.** PV previously waited for one initializer to finish before starting the next. It now overlaps independent preparation and launches within the existing four-slot limit. SQLite updates, port reservations and ownership checks stay ordered. In the median fresh run, MySQL initialization started at 44 ms and took 1525 ms. PostgreSQL started at 48 ms and took 928 ms. These overlap. The resources phase within Project Apply took 2106 ms and the web phase took 601 ms. MySQL initialization alone exceeds a tenfold target of 324 ms.
- **Readiness.** The first retry is earlier, then waits grow to the old polling interval. PV still requires the same probes and deadlines. RustFS sometimes returned 503 for the first bucket operation just after its HTTP health check passed. In ten reproductions the next operation succeeded within 14–29 ms. A one-second initial retry window could make a restart slower. Only bucket creation now starts with a 25 ms window and retains about three seconds of total exponential backoff.
- **A hostname can lag the health route.** Caddy issues certificates for individual Project names. Its own HTTPS health check can already pass when a request for a different name still fails its TLS handshake. The measurement probe retries handshake failures and verifies the PHP response. Users may see a failed first connection. PV did not change its certificate or routing policy.

We requested the first and last Project in order after each of three cold starts with 100 Projects. The second name has more time to become ready. In a separate test we changed one hostname at a time on an already running Gateway, 21 times at each of three sizes. A check counts once if it needed any retries. The longest time includes the successful request and any wait between attempts, starting after the job.

| Version | Cold checks needing retries | Longest cold check | Changes needing retries |
| --- | ---: | ---: | ---: |
| Original | 4 of 6 | 1,050.3 ms | 0 of 63 |
| First pass | 1 of 6 | 105.7 ms | 1 of 63 |
| Latest | 1 of 6 | 314.0 ms | 0 of 63 |

Every check eventually returned the correct page. The samples are too small to compare failure rates. This delay also occurred on the original build and is separate from the two resource problems below.

### Why an apparently successful start left services unready

One fresh ten-Project run finished its system job with Redis and RustFS allocations still marked desired. PV can serve a Project in a degraded state when a dependency fails. The benchmark rejects such a run. It checks individual allocations and live services after the job, and checks the actual PHP response for served Projects.

**The optimization introduced a new trigger for an existing lock race.** PV briefly takes an exclusive file lock to check that an old service has stopped. It needs that lock again when it launches the new monitor. On macOS an unrelated process starting on another thread can briefly inherit the file. Closing PV’s copy then leaves the lock held until the other process finishes launching. PV mistakes its own lock for another monitor.

The paused trace had 99 µs and 86 µs launches for Redis and RustFS while the database tools were starting. Neither wrote a runtime record. The trace did not keep the original exception. Later trials captured the matching reservation error for both services on both the original and optimized daemon. The old schedule ran these database initializers one at a time, so it lacked this particular overlap.

The fix explicitly unlocks completed checks. A real monitor still holds its reservation for its full lifetime. A separate stress experiment on the original daemon showed a Redis monitor inheriting an unrelated command’s output pipe. PV now issues these launches on the same async task, then waits for the database tools concurrently. That keeps the slow work parallel without creating pipes on competing launch threads.

**The shorter RustFS retry interval introduced another problem.** RustFS can answer its health check before the first bucket is available. Rapid retries sometimes exhausted the S3 library’s shared allowance in a long-running daemon. Bucket creation now has its own bounded allowance. PV still has to verify that it can access the bucket. Invalid credentials continue to fail.

| Diagnostic on macOS | Before the relevant fix | With the fix |
| --- | ---: | ---: |
| False conflicts in 60,000 checks during unrelated launches | 1,003 original, 925 parallel | 0 |
| Monitor conflicts in real Mailpit, Redis and RustFS starts under process load | 4 of 52 original, 8 of 52 parallel | 0 of 75 |
| Bucket failures across 120 new RustFS instances in one process | 57 with HTTP 503 | 0 |
| Failed operations in 120 scripted sequences of two 503s followed by success | 66 | 0 |

The lock control without unrelated launches saw zero conflicts. Each loaded launch trial ran two threads starting a no-op command for 155 ms. These counts expose timing bugs and do not estimate a normal user’s failure rate. All 75 final mixed-service starts, 120 final RustFS starts and 24 additional ten-Project starts with all five backing services passed their independent checks. The timing tables use separate runs without the synthetic process load.

### Why a failed certificate write can outlast Gateway readiness

In the fifth timing round of the second pass, Mailpit and Redis both finished starting. Caddy served HTTP but returned a TLS internal error at the final HTTPS health check after 60 seconds. This time the job failed explicitly. The fixture kept the daemon’s error and timing trace, but removed Caddy’s log when it cleaned up. The failed attempt is in the evidence bundle. We repeated the interrupted round for the latency table, which describes successful starts.

Additional tests used fresh data for each start. We captured Caddy diagnostics if a job ran longer than two seconds.

| Check | Successful starts |
| --- | ---: |
| Original build, Gateway alone or with Mailpit and Redis | 360 / 360 |
| Latest build, same two cases | 360 / 360 |
| Caddy 2.11.4 directly with the generated Gateway configuration | 1,200 / 1,200 |

The direct test validated the configuration, used new temporary storage with a test CA and verified the HTTPS health response within three seconds. It allowed retries while Caddy issued the certificate. The timeout did not recur in these ordinary launches.

**Controlled reproduction.** We temporarily denied writes to the directory for new site certificates in a disposable fixture. We restored write access as soon as Caddy reported the first failure. Neither the CA nor any installed certificates were changed. In a direct Caddy trial with no interruption, HTTPS was ready after 144 ms. In the two interrupted trials we restored access within 120 ms of launch. Caddy waited 60 seconds before retrying, and the first verified page arrived at 60.15 s both times.

We repeated the interruption with PV running. Both versions logged the 60-second certificate retry interval and failed the Gateway check with the same TLS alert. The original build took 60.004 s to time out, the second pass took 60.012 s. The [retry schedule in CertMagic v0.25.3](https://github.com/caddyserver/certmagic/blob/v0.25.3/async.go#L144-L162) starts at one minute. PV gives its service check one minute from the end of its admin check. The timers start at slightly different times, so there is no reliable margin for the second attempt.

This failure mode predates the changes. We cannot identify the cause of the original timeout because the fixture removed Caddy’s log. The diagnostic probe now retains Caddy’s log and a listing of certificate paths during slow starts.

### How cleanup can interrupt the first write

We reproduced a failure with normal permissions on macOS ARM64. In one of 1,600 fresh Caddy 2.11.4 starts, [cleanup](https://github.com/caddyserver/certmagic/blob/v0.25.3/maintain.go#L845-L857) deleted the health certificate directory 4.5 ms after issuance began. The [writer](https://github.com/caddyserver/certmagic/blob/v0.25.3/filestorage.go#L80-L114) reported a missing path when renaming the key at 31.4 ms. Caddy scheduled a retry for one minute later.

An empty site directory makes this race easier to trigger. In an interleaved comparison with an empty directory, the shipped Caddy hit the race in 12 of 400 launches. A local build of Caddy 2.11.4 with [CertMagic’s upstream fix](https://github.com/caddyserver/certmagic/pull/430) had no failures in 400 launches. The builds and timing differ. To isolate the behavior, we saved a file between the cleaner’s last empty listing and its attempt to delete the directory. CertMagic v0.25.3 deleted that file in 20 of 20 trials. The fixed version preserved it in all 20. [PV issue #610](https://github.com/prvious/pv/issues/610) tracks the upgrade and the separate question of retry timing.

### Recovery on the same Gateway

The first recovery experiment used the worktree immediately before recovery as its control. The fixture made only the health certificate’s directory unwritable. Project certificates and the test CA were left alone. The fixture checked Caddy’s log every 3 ms and restored writes when it saw the first retry for the health hostname. The old daemon still hit its 60-second service deadline in all three cases. The following measurements used the first recovery implementation, before we strengthened the rule for when to retry.

| Fresh installation | Before recovery, one trial each | With recovery, median | Successful recoveries |
| --- | ---: | ---: | ---: |
| No Projects | Timed out at 60.40 s | 1.31 s | 10/10 |
| Mailpit and Redis | Timed out at 60.55 s | 1.45 s | 10/10 |
| One PHP Project | Timed out at 60.72 s | 1.63 s | 10/10 |
| 10 PHP Projects | — | 1.95 s | 3/3 |
| 100 PHP Projects | — | 4.72 s | 3/3 |
| 500 PHP Projects | — | 17.42 s | 1/1 |

Each time spans the start of the local daemon through its initial system job, including configuration validation and other services. The three baseline jobs ran concurrently in isolated homes. The updated jobs ran one at a time. All 37 successful recoveries used one reload and passed a separate health scan. PHP cases also requested the first and last site. The old jobs failed, so these results cannot be expressed as a speedup ratio.

**What lets PV retry sooner.** Direct tests with Caddy 2.11.4 showed that on-demand TLS still waited about a minute. An ordinary reload of the same configuration did nothing. [Caddy’s admin API](https://caddyserver.com/docs/api#post-load) can force a reload of identical bytes, and [CertMagic allows a new certificate request during a reload](https://github.com/caddyserver/certmagic/blob/v0.25.3/config.go#L413-L426). With that header, the direct test recovered in 0.54 s, including a deliberate pause before the request.

The first implementation waited for the Gateway to answer HTTP and repeatedly send an internal TLS alert. It also waited for a quiet second in the error log. It recovered temporary failures in the table above and failed both persistent ones after about 6.28 s. In a 500-Project start a sampled page took up to 1.70 s after the Gateway itself was ready. The health certificate can be ready before every Project certificate is available.

### When PV can safely retry

**Silence was misleading.** We held the [CertMagic issuance lock](https://github.com/caddyserver/certmagic/blob/v0.25.3/config.go#L531-L542) for the health hostname for about 1.62 s in a disposable home. A lock wait is normal. The first implementation forced a reload in **8 of 8** delayed starts even though Caddy had reported no issuance failure in those starts.

PV now requires a new, complete Caddy event for `pv-gateway.localhost`. The event must come from `tls.obtain`, describe a failed first attempt and explicitly schedule its retry for 60 s later. PV checks the event’s timestamp and its position in the log. A copied older error, a different hostname, a renewal, a partial event or a later successful issuance cannot authorize the reload. A quiet log gives other sites a chance to finish issuing. The HTTP and TLS checks still have to match the failure. If Caddy changes its log format or the evidence is missing, PV keeps the normal readiness deadline.

PV verifies process ownership and the promoted configuration again before asking the same process to reload the same configuration once. PV still checks the CA, the hostname and both health responses. A definite failure during the retry now follows fresh-start cleanup. An uncertain load outcome keeps the pending configuration. Workers and ordinary configuration changes use their existing paths.

The series before the deadline check used real Caddy 2.11.4, an instrumented daemon and the optimized PV binary as the process monitor. All 124 trials ran in isolated homes. The fixture checked the health endpoint, actual page responses for web Projects, reload count, configuration state and shutdown.

| Scenario | Starts | Forced reloads | Result |
| --- | ---: | ---: | --- |
| Normal startup | 40 | 0 | All ready |
| Slow issuance without failure | 40 | 0 | All ready |
| Temporary failure writing the health certificate | 40 | 40 | All ready, one reload each |
| Write access remained blocked | 4 | 4 | All four stayed unready |

The slow cases include 12 starts with a pre-existing retry event and 12 with an old event appended after launch. An earlier version of the fixture interleaved fragments of a simulated event with Caddy’s own log and incorrectly reported an early lock release. We excluded that batch, changed the fixture to write each event in one call and check the exact hostname, then repeated the batch. We also repeated the temporary-failure batch because the fixture stopped looking for a write error after 15 s on a large run. It left the directory blocked, which PV correctly reported as unready. Extending the fixture’s observation window to 75 s fixed that test without changing PV’s deadline. These samples cannot establish a zero false-positive rate under every condition.

| PHP Projects | Temporary failures recovered | Median to first system job completion | Range |
| --- | ---: | ---: | ---: |
| 0 | 12 | 1.33 s | 1.30–2.00 s |
| 1 | 12 | 1.65 s | 1.62–2.06 s |
| 10 | 10 | 1.94 s | 1.88–1.99 s |
| 100 | 4 | 4.88 s | 4.66–5.03 s |
| 500 | 2 | 19.40 s | 19.34–19.47 s |

These are end-to-end startup times, including configuration and service work. The tests were run alongside other checks, so use this series for reliability. The controlled before-and-after timings above show the effect of retrying sooner. A failed initial write is one reproducible explanation for a one-minute delay. We cannot attribute the original spontaneous incident to it.

**Leaving time to finish the retry.** Caddy can start its timer before the admin API answers. Comparing the scheduled retry with PV’s service deadline prevented an unnecessary reload when admin readiness took 15 seconds. But only 37 of 38 temporary failures recovered in the next series. With about 5 ms left at the scheduled retry, Caddy needed another 26 ms to finish. The last HTTPS check had already failed.

PV now allows 100 ms for issuance and the next HTTPS probe when deciding whether to request a retry. This estimate includes the 25 ms polling interval. It adds no sleep and keeps the 60-second deadline. In isolated runs with real Caddy, we delayed the start of the readiness check to leave 5–8 ms for the retry. The previous code timed out after 60.31 s. All 21 updated runs recovered with one reload each, with a median of 1.60 s from daemon start to completion of the system job. With 251 ms left, Caddy completed its own retry and PV verified HTTPS without reloading.

In 200 starts through PV with an empty site directory and normal permissions, the race occurred twice. Both recovered with one reload each. The other 198 needed none. Across separate trials, all 35 temporary write failures recovered, neither persistent failure was marked ready, and none of 21 normal or deliberately slow launches triggered a reload. These are stress tests, so the counts do not predict how often users will hit the race.

**Checking a failed start.** With a real PHP Project and the health certificate directory kept unwritable, the failed Gateway still served the Project over HTTPS in all three trials before cleanup was fixed. After the fix, all four trials confirmed that the monitored process group had exited before the job reported failure. The Project no longer answered. All four temporary write failures in the same series recovered with one reload each.

**Separate shutdown finding.** In one earlier 500-Project trial, page and health checks passed, then PV could not prove shutdown within its limit while Caddy was issuing certificates. The process subsequently exited. Four repeats that waited for all 1,001 certificates and four repeats that stopped during issuance with the release monitor confirmed shutdown. We kept the existing shutdown deadlines and ownership checks.

## Everyday commands

These are complete fresh processes, including startup and exit. Three warmups preceded 41 measured trials per version on macOS and 51 on Linux, alternating invocation order. The macOS builds use the release deployment target of 13.0. Each fixture checks stdout, stderr and exit status before timing with output discarded. The diagnostic cases below have 100 successful jobs.

| Command | macOS | Linux |
| --- | ---: | ---: |
| `pv --version` | 5.75 → 5.75 → 5.41 | 0.85 → 0.82 → 0.81 |
| `pv env --shell zsh` | 5.93 → 5.91 → 5.54 | 0.81 → 0.81 → 0.80 |
| `pv init --print` | 5.78 → 5.93 → 5.44 | 0.89 → 0.89 → 0.87 |
| `pv jobs`, empty | 5.53 → 5.50 → 5.15 | 0.81 → 0.80 → 0.80 |
| `pv logs`, 25 KiB | 5.93 → 5.82 → 5.43 | 0.87 → 0.87 → 0.86 |
| `pv project:env`, 1 Project | 6.26 → 6.51 → 6.12 | 1.39 → 1.41 → 1.36 |
| `pv list --json`, 1 Project | 6.47 → 6.27 → 6.01 | 1.21 → 1.19 → 1.19 |
| `pv list --json`, 100 Projects | 11.31 → 11.13 → 8.53 | 3.26 → 3.27 → 2.29 |
| `pv list --json`, 1,000 Projects | 51.84 → 51.22 → 27.26 | 21.88 → 21.78 → 10.99 |
| `pv status --json`, 1,000 Projects | 36.32 → 7.02 → 6.66 | 32.17 → 2.82 → 2.73 |
| `pv doctor --json`, 1,000 Projects | 33.39 → 6.93 → 6.23 | 26.25 → 1.55 → 1.47 |
| `pv logs --all`, 174 MiB | 21.00 → 6.17 → 5.59 | 11.23 → 1.10 → 1.03 |

- **Process launch.** On macOS, loading AppKit just to open a browser added work to every command. PV now calls the system URL opener only when requested. Linux retains the existing browser library. These measurements did not open a browser. Across 39 fresh executable copies, the first `pv --version` took 12.32 → 12.47 ms from first pass to latest, versus 6.17 → 5.75 ms on the second launch. Copying was outside the timer. This exercises a new executable inode with OS caches present.
- **First command in a new home.** This comparison uses first pass → latest. The first `pv list --json` still creates and migrates the database. It took 10.41 → 9.94 ms on macOS. In an initialized empty home it took 6.33 → 6.00 ms.
- **Listings.** PV reuses the canonical Project root, caches the repeated hostname statement and buffers JSON. From 32 Projects, up to four readers including the caller read live files in batches of at most 256. SQLite stays on the caller. Slow, missing or invalid files keep their place. Median peak memory for 1,000 Projects went from 12.41 to 12.12 MiB. Tests also exercised changed configs, symlinks, the batch boundaries and process limits.
- **Larger config files.** At 1,000 Projects on macOS, first pass → latest took 19.88 → 12.80 ms without config files and 96.88 → 43.00 ms with 64 environment keys per Project. Holding several parsed files at once cost some memory on the heavier input. Peak usage went from 12.66 to 15.56 MiB.
- **With services running.** Comparing first pass → latest with one full-stack Project gave 13.14 → 13.14 ms for `status` and 12.18 → 11.72 ms for `doctor`. These timings include real host inspection. The deliberately unregistered, untrusted fixture reported integration problems and a healthy daemon socket. Real PHP and Composer version checks took 15.70 → 15.53 ms and 52.95 → 53.16 ms in separate isolated trials. The interpreters account for most of that time.
- **Shell profiles.** On each new shell, `pv env` tells the shell where to find PV and Composer executables and which directories Composer should use. A clean zsh process took 9.62 ms with the latest `pv env` hook and 3.21 ms in an experiment that put the same settings directly in the profile. That would save a few milliseconds per new shell but make future changes depend on rerunning setup. The existing setup keeps reading the installed version’s settings automatically. All shell experiments ran in disposable homes.

### Checks on the second pass

The all-feature CI profile passed 888 tests on macOS and 811 in an ARM64 Linux container, with 14 and 17 skipped respectively. Both passed strict Clippy and 206 output comparisons with the original release. The blocked-output append and rotation checks matched the expected bytes on the latest builds. The Linux process-limit checks verified the fallback when the OS cannot start reader threads. Formatting, dependency, workflow and shell checks passed. The real-service stress and latency measurements used macOS. No installed PV service, shell profile or trust setting was changed. No real browser was opened.

### How fast can `pv env` run?

Before the shell-file change, every new shell ran `pv env`. The common command forms now select the shell, use the existing script and write it in one call. They skip building the full command-line parser, checking terminal sizes and configuring colors. Clap still handles help, global options and invalid arguments. The command writes no files and needs no daemon.

| Warm filesystem, newly launched process except where noted | macOS before → after | Linux before → after |
| --- | ---: | ---: |
| Command body only, ns per call | 33,232 → 75 | 42,066 → 61 |
| First output from `pv env --shell zsh`, ms | 4.975 → 4.807 | 0.638 → 0.519 |
| Full `pv env --shell zsh`, ms | 5.434 → 5.252 | 0.756 → 0.615 |
| Full `pv env` with `SHELL=/bin/zsh`, ms | 5.248 → 5.086 | 0.732 → 0.600 |
| Full `pv env --shell=fish`, ms | 5.404 → 5.258 | 0.759 → 0.609 |
| Clean zsh including the dynamic hook, ms | 9.262 → 9.095 | — |
| Clean Bash including the dynamic hook, ms | 8.803 → 8.642 | 1.337 → 1.169 |

**How much time belongs to PV?** The command body got 443× faster on the Mac and 690× on Linux. Time to run the whole command fell by 3.3% and 18.7%. The remaining cost is largely launching, loading and exiting the executable. In a separate test, the current command and a control build with the full CLI linked but a fixed answer took 5.057 ms and 4.893 ms respectively on macOS and 0.599 ms and 0.589 ms on Linux. In three additional interleaved control runs on the Mac, the updated command took 4.904 ms and the fixed answer took 4.916 ms over 513 launches each. The gap changed direction across runs. On this Mac, small programs linked to CoreFoundation, Security or CoreServices individually loaded the same 547 shared images as PV. We kept the platform’s trust and file-watching behavior.

**Measurement method.** Each launch row uses 453 samples per build across three rounds, randomized within each pair or group, with seven warm-ups per round excluded. The parent launched a process through a temporary `pv` symlink, timed its first pipe read, then waited for exit. Shell rows include starting the shell, evaluating the hook, printing the resulting environment and exiting. The fixed-answer control used 211 samples per executable. The first row uses 63 batch averages per build, calling the release CLI in one process with a reusable output buffer. The benchmark uses 900 calls per old batch and 200,000 per updated batch. These are distinct measurements, so their medians do not add up.

At this stage all 424 argument and environment cases on each platform matched on exit status and both output streams. The following experiments start from this version and include the later fish status fix.

### Starting the Apple silicon executable

At this point the body of `pv env` was already cheap. The next improvement comes before PV executes the first statement in Rust. In the new Apple silicon release workflow, the [Apple linker](https://keith.github.io/xcode-man-pages/ld.1.html) asks the [Mac loader](https://developer.apple.com/documentation/xcode/reducing-your-app-s-launch-time) to delay initializing CoreFoundation, CoreServices and Security until use. A shell requesting environment settings needs none of them. The loader reported 408 initialization calls with ordinary linking and five with the new flags on this Mac.

We compared the preceding worktree with two builds of the same final code, one with ordinary linking and one with the release flags. Each number is the median of 453 launches with a warm filesystem cache on this Apple M4 Pro. We randomized the order within each group. Listing and job queries used an initialized, empty database.

| Elapsed ms | Previous build | New source, ordinary linking | Apple silicon release |
| --- | ---: | ---: | ---: |
| `pv env --shell zsh` | 4.70 | 4.72 | 2.79 |
| `pv --version` | 4.91 | 4.89 | 2.94 |
| `pv list --json` | 5.76 | 5.72 | 3.77 |
| `pv jobs` | 5.53 | 5.55 | 3.69 |

A separate build timestamps the first statement in `main`. The median from launch to that statement fell from **3.14 to 1.95 ms**. The timing build and the unmodified command trials ran separately. Absolute launch times varied across rounds, with faster and slower rounds for both versions. In a separate comparison, the first invocation of `pv env --shell zsh` from a fresh APFS clone took 9.72 ms before and 7.36 ms after, across 51 clones per build. The clones have distinct file identities. These trials leave the operating system’s file caches warm and exclude download, quarantine and first-boot costs.

**Who pays later?** A small Rust program using PV’s release dependencies ran 51 certificate checks, 10 file-watcher checks and 10 concurrent checks with each set of linker flags. All completed. First use absorbs the deferred work, so commands doing that work immediately can take slightly longer. The helper, Linux binaries, Intel binaries and normal local `cargo build` path keep their ordinary link behavior. On Ubuntu, a fresh `pv env --shell zsh` measured 0.61 ms before and 0.61 ms after.

**Platform limits.** The release deployment target stays at macOS 13.0. Apple’s linker warned that the target predates delayed initialization. On macOS 27.2.1 we confirmed all three hints in the built executable, verified its signature and observed the initializer count drop. A reader using the [older loader’s path offsets](https://github.com/apple-oss-distributions/dyld/blob/dyld-1122.1/common/MachOFile.cpp#L1141-L1157) found the same five dependencies and deployment target. Older systems are expected to initialize these frameworks at launch. macOS 14 and physical Intel hardware were unavailable. A separate CoreFoundation first-call test changed its floating-point result in 30 of 30 delayed Intel trials under Rosetta and 0 of 30 Apple silicon trials. That is why we scoped the option to the Apple silicon release.

### Opening a terminal without launching PV

A newly configured shell reads private settings written by `pv setup` under `~/.pv/bin`. These are the exact scripts emitted by the installed release’s `pv env`. If the file is missing, unreadable or a symlink, the profile calls the installed binary with the profile’s shell. With no executable installed, it does nothing. An existing profile keeps working until its owner accepts the usual repair during setup.

| Full shell launch in ms | Bare shell | Previous build and profile | New build, old profile | New profile | Missing file |
| --- | ---: | ---: | ---: | ---: | ---: |
| macOS zsh | 2.07 | 7.00 | 5.46 | 2.20 | 5.46 |
| macOS Bash | 1.26 | 7.18 | 5.14 | 1.42 | 5.13 |
| Ubuntu zsh | 0.56 | 1.44 | 1.41 | 0.65 | 1.42 |
| Ubuntu Bash | 0.40 | 1.20 | 1.19 | 0.47 | 1.19 |
| Ubuntu fish | 0.80 | 1.61 | 1.61 | 0.89 | 1.61 |

On this Mac, the estimated overhead of PV’s zsh integration fell from **4.93 to 0.14 ms** (97.3% less). These estimates subtract the bare shell’s median. They are noisier than timings for the complete shell. Each cell covers 453 new processes in three rounds, with seven warm-ups excluded per round. Every timed child had to exit successfully and produce the expected output. The tests used actual blocks and settings from setup fixtures and did not edit a login profile on this machine.

**Release changes.** Before the active executable changes, the updater removes the old generated files. Until the new binary rewrites them, a shell asks the active executable for settings. A successful rollback restores the old exports. A direct installation with `--no-setup` invalidates old settings and leaves the fallback in place. Updates leave the user’s profile alone. Setup handles any repair with confirmation and the existing backup behavior.

**Behavior checks.** The tests exercised repeated sourcing, missing files, links, unreadable files, a source error, rollback, uninstall, strict mode in Bash and zsh, and home paths with shell metacharacters. A recording executable verified no PV launch on a cache hit. Bash 3.2 needed `command .` to let the fallback run under `set -e`. Fish’s `set` preserves the previous status, so the old `contains ...; or set ...` returned failure after adding a missing path. An explicit conditional fixed the first load. Across 424 CLI cases per operating system, every exit status and stderr matched. Only the 35 successful fish outputs changed, with identical exported values.

The final all-feature CI profile passed 890 tests on macOS and 813 on Ubuntu, with 14 and 17 skipped respectively. The fish integration test also ran explicitly with fish 3.3.1 present. Both platforms passed strict Clippy. Formatting, workflow lint, installer ShellCheck and unused dependency checks passed.

## First-pass evidence

The remaining tables compare the original revision and the first pass. These separate runs explain the larger improvements and include controls that changed little. Use the follow-up above for startup, hostname changes and current CLI performance.

## Real services on macOS

These are elapsed milliseconds. Each warm number is the median of three independent trial medians, each with nine synchronous daemon jobs over the local socket. The startup comparison is above.

| Workload | Before | After | Speedup |
| --- | ---: | ---: | ---: |
| System, 10 Projects sharing Mailpit and Redis | 213.67 | 12.57 | 17.00× |
| Redis track, same 10 Projects | 216.07 | 9.66 | 22.37× |
| One Project among 10 sharing Mailpit and Redis | 27.82 | 5.09 | 5.46× |
| System, 1 full-stack Project | 85.69 | 21.38 | 4.01× |
| System, 10 full-stack Projects | 728.05 | 153.31 | 4.75× |
| One Project among 10 full-stack Projects | 86.52 | 22.94 | 3.77× |
| MySQL 8.4 track, 10 Projects with 3 databases each | 323.36 | 105.13 | 3.08× |
| PostgreSQL 18 track, 10 Projects with 3 databases each | 858.94 | 166.94 | 5.15× |
| PostgreSQL 17 track, same allocation count | 1,023.11 | 156.70 | 6.53× |
| Health scan, 10 full-stack Projects | 14.84 | 14.68 | 1.01× |

- Each trial used a separate temporary home, the PV monitor, private ports, isolated host integration and release-mode daemon code. Both daemon versions used the same supporting libraries to isolate the daemon changes. Across 30 trials, startup, all requested scopes, health, shutdown and applicable allocation and restart checks succeeded. Real web requests verified the PHP response via HTTPS with the temporary CA.
- The nine local PV bundles were Caddy 2.11.4, FrankenPHP 1.12.4, PHP 8.5.7, Composer 2.10.1, Mailpit 1.30.1, Redis 8.8.0, MySQL 8.4.9, PostgreSQL 18.4 and RustFS 1.0.0-beta.7. Only versioned release files were copied. A separate series used PostgreSQL 17.11 from Homebrew with a simulated Gateway.
- **Repeated writes.** A durable 2 KiB write on APFS took about 9 ms. PV now compares generated configuration and manifest contents before replacing a private file. The check requires the expected owner, modes, directory, type, length and single link. It opens with no-follow and nonblocking flags and reads through the checked descriptor. A mismatch takes the usual repair or write path.
- **PostgreSQL logins.** The readiness probe and allocations share a one-connection SQLx pool for one track preparation attempt. Connection establishment follows the ownership check. Health, restart and subsequent attempts still establish fresh sessions. The PostgreSQL 17 server logged 71 → 11 successful logins for the 30-database resource job, 40 → 10 for the system job and 4 → 1 for one Project. After forced backend termination, all three allocations succeeded on a new backend. Separate attempts opened separate sessions and those sessions closed at the end. The MySQL timezone and lock-timeout paths stay separate.

## Release commands

Each cell shows before → after in milliseconds, including process startup and exit. Each comparison used the same disposable home, three warmups and 35 runs per binary with alternating execution order. The last three failure controls used 25 runs. The harness first compared exit status and captured output, then timed with output redirected to the null device. No user daemon or external service was required for this matrix.

| Command and workload | macOS | Speedup | Linux | Speedup |
| --- | ---: | ---: | ---: | ---: |
| `pv --version` | 4.19 → 4.10 | 1.02× | 0.74 → 0.73 | 1.01× |
| `pv env --shell zsh` | 4.09 → 4.08 | 1.00× | 0.77 → 0.77 | 1.00× |
| `pv logs`, 25 KiB | 4.21 → 4.15 | 1.02× | 0.72 → 0.72 | 0.99× |
| `pv logs`, 58 MiB | 11.13 → 5.51 | 2.02× | 4.71 → 0.84 | 5.59× |
| `pv logs --all`, 174 MiB | 19.74 → 5.53 | 3.57× | 10.58 → 0.99 | 10.68× |
| `pv project:env`, 1,000 Projects | 8.05 → 6.58 | 1.22× | 2.50 → 1.22 | 2.05× |
| `pv list --json`, 1,000 Projects | 56.34 → 58.59 | 0.96× | 21.72 → 21.62 | 1.00× |
| `pv doctor --json`, 1 Project | 4.94 → 4.89 | 1.01× | 1.31 → 1.27 | 1.03× |
| `pv doctor --json`, 100 Projects | 7.90 → 5.19 | 1.52× | 3.60 → 1.16 | 3.10× |
| `pv doctor --json`, 1,000 Projects | 34.07 → 6.78 | 5.02× | 25.59 → 1.46 | 17.52× |
| `pv status --json`, 1,000 Projects | 37.09 → 7.47 | 4.97× | 30.75 → 2.45 | 12.55× |
| `pv status --json`, latest job failed | 34.98 → 6.61 | 5.29× | 30.21 → 2.41 | 12.55× |
| `doctor`, 50 failed jobs | 21.02 → 7.56 | 2.78× | 14.66 → 2.03 | 7.23× |
| `doctor`, 100 failed jobs | 5.42 → 5.41 | 1.00× | 1.55 → 1.54 | 1.01× |
| `status`, 100 failed jobs and 1,000 failed env renders | 11.41 → 8.91 | 1.28× | 6.32 → 4.05 | 1.56× |

The diagnostics fixture has 100 jobs. Each successful system job covers every Project. Each failing job covers a single Project. Rendered envs are healthy unless stated otherwise. With 1,000 Projects and successful jobs, the 90th percentile for `doctor` was 37.43 → 7.81 ms on macOS and 26.91 → 1.65 ms on Linux. When all 100 jobs failed, `doctor` was effectively unchanged on both platforms. There was little successful coverage to skip.

- **History and status.** Start with recent failures in completion order. Check the indexed subject for newer successful coverage, including jobs that started outside the window. Check newer health observations and hook linkage. Status reads the display fields and non-rendered or missing envs together, avoiding one lookup and full PHP metadata decoding per healthy Project.
- **Project lookup.** Walk the indexed path ancestors up to the Git checkout boundary. In process, lookup two levels below a Project in a 1,000-Project home took 824.0 → 5.6 µs. Replacing three unchanged resource declarations at that size took 884.2 → 3.0 µs after removing redundant updates and recounts. Validation and the write transaction remain.
- **Logs.** Work backwards from the captured end of each file in 32 KiB blocks. Stop opening archives after finding the requested lines. The 174 MiB case has three streams with an 8 MiB active file and five 10 MiB rotations each. With one 58 MiB stream, in-process latency was 4.287 → 0.127 ms. Following uses the same file and offset across initial output and watch registration. A tail request no longer detects unreadable data or invalid UTF-8 outside the files and byte ranges it reads.
- **Shims.** A separate 39-run comparison used the real interpreters in the same temporary home. At one Project, PHP `--version` took 16.04 → 16.31 ms and Composer took 55.64 → 56.05 ms. At 1,000 Projects, they took 18.83 → 17.37 ms and 50.34 → 49.14 ms. The runtime dominates.

### Peak resident memory on macOS

The following values are median maximum resident set sizes in MiB, recorded by `/usr/bin/time -l` in 13 alternating runs per release binary. They include loading PV. Physical reads and page caching depend on the operating system.

| Workload | Before | After |
| --- | ---: | ---: |
| Logs, 25 KiB | 9.20 | 9.23 |
| Logs, one 58 MiB stream | 19.27 | 9.30 |
| Logs, three streams totalling 174 MiB | 19.45 | 9.48 |
| System status, 1,000 Projects | 14.83 | 11.61 |
| Doctor, 1,000 Projects | 13.94 | 11.19 |
| Project listing, 1,000 Projects | 13.02 | 13.02 |

## Routes, file events and hooks

| Workload, ms | Before | After | Speedup |
| --- | ---: | ---: | ---: |
| Real hostname change, 1 PHP Project | 174.57 | 179.97 | 0.97× |
| Real hostname change, 10 PHP Projects | 346.37 | 177.21 | 1.95× |
| Real hostname change, 100 PHP Projects | 1,935.91 | 315.37 | 6.14× |
| Watch batch, 40 Git paths and 100 worktrees | 14.148 | 0.382 | 37.0× |
| Watch batch, one Git path and 100 worktrees | 0.372 | 0.370 | 1.0× |
| Watch batch, one config save and 100 peers | 0.041 | 0.057 | 0.72× |
| Cancel obsolete hooks, 1 pending preparation | 0.392 | 0.388 | 1.0× |
| Cancel obsolete hooks, 100 preparations on one repository | 262.16 | 3.27 | 80.2× |

- **Routes.** Each real run relinked one hostname seven times, verified HTTPS after each job and kept the other Projects unchanged. The table shows medians across three runs. A separate simulated worker and Gateway test exercised rejection, rollback and cleanup. Fresh private candidate trees use exclusive creation, mode 0600, a sync per fragment and a directory sync before validation. On macOS this batches the drive flush for the same filesystem. See [Apple's fcntl manual](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/man/man2/fcntl.2#L2601-L2621) and [Rust's Unix sync implementation](https://doc.rust-lang.org/src/std/sys/fs/unix.rs.html#1266-1275).
- **Ordinary requests.** With ten served Projects, direct loopback DNS A lookups took 47 → 58 µs over UDP and 64 → 57 µs over a new TCP connection. Reused HTTPS connections to a tiny PHP response took 0.281 → 0.243 ms. Each trial used 400 validated DNS answers per transport and 160 HTTP/1.1 requests after the first. Small variations here include OS scheduling.
- **Watcher and hooks.** These are component timings. Each batch checks a Project's config timestamps and worktree entries once. Hashing the paths added about 16 µs on the single-save stress case. Cancellation shares Git registration reads within one pass and keeps the final registration and approval checks before execution. The worktree checks covered direct saves with equal timestamps, moves, deletions, read errors and multiple sources.

## Other areas examined

| Area | Finding and decision |
| --- | --- |
| CLI startup, completions, init and job listing | Startup takes milliseconds on macOS. In-process `pv env` took 37.6 → 40.5 µs. The raw comparison includes completions, empty jobs, populated jobs, single-stream logs, deep tails and shim dispatch. |
| Configuration, discovery, env and PHP defaults | Seven existing config benchmarks ran. Simple parsing, complex parsing and env rendering took roughly 2, 17 and 2 µs in the repeat. A 200-line env transform took 11.3 µs. Reading 1,000 live configs accounted for about 31 of 41 ms in `list`. Four threads cut the read phase to 10 ms, but slowed single reads and held more data. The follow-up measured end-to-end listings and kept small reads serial. |
| Scheduling, health, monitoring and IPC | Warm socket health was around 12 µs. Reviewed admission, coalescing, installation ordering, readiness, process ownership, cancellation, log rotation and cleanup. Kept serial mutation and ownership checks. JSON event encode and job decode each cost under 1 µs. |
| Resource discovery, cache, downloads, activation and pruning | Used a generated 61-entry, 70,387-byte manifest, an in-memory HTTP fixture and 62 paired trials. Identical refresh took 9.13 → 0.51 ms, already-current release validation 4.27 → 0.060 ms, an aged Redis reinstall 19.37 → 1.24 ms, and checking updates 8.99 → 1.04 ms. These operations overlap. Identical validated pointers and empty prunes skip replacement and sync. Downloads, content checks, revocation and changed-file repair remain. |
| Application update, installer and release tools | Reviewed streaming hashes, archive checks, PHP extension metadata, backup, activation, rollback and immutable publication. A local debug release tool generated the fixture manifest in 17 ms and staged 122 immutable objects plus manifests in 57 ms. Network downloads, builds of upstream software, signing and publication were outside the timed path. |
| Host setup, helper, trust and filesystem | Checked registration, resolver inspection, user permissions, ports, process identity and trust through isolated probes or code review. Certificate signing and validation each took about 44 µs. Linux NSS inspection took 5.08 ms per synthetic profile. Reusing one listing gave 3.43 ms in a prototype. No host trust changes, resolver installation, helper deployment or privileged acceptance tests. |
| Tests, builds and CI | Staging an independent 35 MB `pv-fake` executable on the same APFS volume took 27.28 → 0.80 ms with a fresh destination and rename. A Linux cross-volume control stayed near 19 ms. Reviewed test scheduling, RAM disk, snapshot metadata, dependency profiles and all nine workflows. The test timings below isolate the local six-thread setting. |
| Artifact recipes | Skip ZIP deflation for the ten already-compressed archive handoffs. A local 12-pair ZIP simulation of a gzip plus manifest took 166.1 → 0.46 ms with 0.74% more bytes. Raw binaries and recordings grew 174% and 33% and still use compression. See the [upload-artifact v7 compression input](https://github.com/actions/upload-artifact/blob/v7/action.yml). Hosted runner upload time was not measured. |

## Test turnaround

The table uses the macOS CI setting of six test threads. Each value is a local median of three runs, in seconds. Both builds were warm. The updated workspace ran 886 tests versus 883 originally. Both skipped 14.

| Test location | Before | After | Speedup | Wall time including setup |
| --- | ---: | ---: | ---: | ---: |
| APFS | 56.326 | 50.828 | 1.11× | 56.78 → 51.28 |
| RAM disk via `scripts/test.sh` | 21.682 | 21.125 | 1.03× | 24.32 → 23.94 |

The APFS runs alternated order after each pair. The RAM disk runs tested the new version first, then the old one. On the updated version the existing script reduced wall time by 27.3 seconds including setup and teardown. It keeps test files in memory, so the APFS improvements matter less there. A clean build, test recording and hosted runner conditions are excluded.

## Where more time could be saved

- **Database-heavy jobs.** Even after reusing sessions, each dependent Project prepares its own Postgres connection. The 30-database track still logged 11 sign-ins. The next experiment would carry the result of successful allocations to the dependent applications within that same job. It must preserve readiness, restart detection, failure reporting and per-Project recovery if an earlier step fails.

## Repeating the comparison

The four Python scripts below are in the local first-pass `evidence.zip` archive. To obtain them, request the CLI measurement scripts on [PR #609](https://github.com/prvious/pv/pull/609). Build both revisions with `cargo build --release --locked -p pv` using the same toolchain. Run the commands from the directory containing the extracted scripts. They create temporary homes with SQLite fixtures, rotated logs and Project trees. The failure runner varies the proportion of failed jobs and missing env observations.

```sh
python3 measure.py -r 35 --json commands.json /path/to/old/pv /path/to/new/pv
python3 verify-failures.py -r 25 --json failures.json /path/to/old/pv /path/to/new/pv
python3 check_equivalence.py /path/to/old/pv /path/to/new/pv
python3 check_follow.py /path/to/old/pv /path/to/new/pv
```

## Verification and limits

Compared with `f11410674` on Apple Silicon, macOS 27.2.1 with APFS, and arm64 Ubuntu 22.04.5 in the local eight-vCPU Linux builder. Both used Rust 1.100.1. Absolute times depend on storage, cache warmth, runtime versions, CPU load and virtualization. Speedup divides the old median by the new median. The component measurements overlap with command and daemon measurements.

- The first pass of the workspace CI profile with all features passed 886 tests on macOS with 14 skipped, and 809 on Linux with 17 skipped. The starting counts were 883 and 806 passes. Both platforms passed strict Clippy checks. Formatting, dependency, workflow, shell and whitespace checks passed.
- On each platform, 115 log cases and 91 diagnostic and listing cases matched the old release byte-for-byte, including exit status. A separate blocked-output test reproduced lost lines in the old `logs --follow` during append and rotation. Both cases delivered the full stream after the fix.
- The real-service probes used copied local releases. The published-manifest E2E suite, privileged system suites, hosted CI, production backups and real releases were not run. Some skipped tests are subprocess fixtures run by parent tests.
- **Separate finding.** With a Project at the repository root, `hooks:trust` can record `main` and `main/` as different keys between a main checkout and its linked worktree. The mismatch reproduced in both directions on both versions using disposable Git repositories. Nested Projects shared the approval. No hook ran during this check. Approval matching is unchanged.
