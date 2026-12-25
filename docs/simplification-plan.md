# PV simplification plan

Written 2026-12-07 and revised on 2026-12-08 after discussion. Every decision in section 6 is settled, and sections 3 and 4 reflect them. Nothing else in the repository was changed to produce this; it is a plan, not a record of work done.

## How this was produced, and how far to trust it

Twenty-three investigations by Opus 5.5 read the code, the git history, the GitHub issues and the logs of failed runs. Two adversarial reviews by Codex GPT-6.2 Astra then attacked my draft decisions. I checked the claims that the biggest recommendations rest on myself.

Two labels are used throughout:

- **Checked** means I, or two reviewers independently, read the code or the log that proves it.
- **Estimate** means a reviewer's reasoned figure that nobody has measured. Every line count for work not yet done is an estimate.

A few words used below:

| Word | Meaning here |
|---|---|
| Daemon | PV's background program that keeps PHP, databases and the gateway running |
| Gateway | The Caddy web server PV runs so `something.test` reaches your project |
| Worker | A FrankenPHP process that serves your projects for one PHP version |
| Artifact | A prebuilt download: a PHP build, a MySQL build, the PV app itself |
| Manifest | The small file PV downloads to learn which artifacts exist and their checksums |
| Track | A version line you install, such as PHP 8.4 or Postgres 18 |
| Reconcile | The daemon comparing what should be running with what is, and fixing the difference |
| Crate | A Rust package. The repository is made of eleven of them |
| Lint | An automatic check that flags code patterns. Clippy is Rust's lint tool |
| Channel | A stream of releases a copy of PV follows: `stable` for everyone, `beta` for testing first |
| Stand-in | A fake version of PHP, Postgres and the others that tests run in place of the real programs |
| Test harness | The stand-ins plus the supporting code tests need: a controllable clock, a pool of free ports, cleanup of stray processes |
| Snapshot test | A test that stores the expected output in a file and fails when the output changes at all |

---

## 1. The short version

Your instinct is right, but the cause is different from what you suspected. The code is not full of pointless abstractions. It is faithful to DESIGN.md, and DESIGN.md is where most of the strictness lives. About half of it describes how to build things, down to timeouts and file names, and because agents treat every sentence as a requirement, each of those sentences became code, tests and later bug fixes.

Five moves fix most of it:

1. **Change what DESIGN.md is for.** It should state outcomes and safety promises. How to achieve them belongs in the code.
2. **Get the things right that cannot be fixed after real people install PV.** Today, publishing one new platform would stop every older install from updating itself.
3. **Make releasing boring.** One workflow per kind of release, retryable, with a beta channel to test on and a stable channel that is pointed at what was tested.
4. **Remove the rules that have demonstrably caused trouble and keep the ones that caught real bugs.** I have a ledger of which is which.
5. **Restructure the code so it reads the way a Rust developer expects**, mostly by moving and renaming, not rewriting.

Section 3 goes through the DESIGN.md decisions one by one. Section 4 is the ordered plan. Section 6 records the eighteen decisions you made.

---

## 2. What the investigation found

**The strictness is mostly in the document, not the code.** A reviewer checked every rule in the command-line tool that makes it refuse a request. Nearly all are specified in DESIGN.md almost word for word. Changing the code without changing the document would be undone by the next agent that reads it.

**DESIGN.md has become a bug-fix log.** Reviewers of all four quarters of the document independently described the same thing: each fix added a sentence, and each sentence became a rule. One quarter is about 25% product behaviour, 55% implementation detail and 20% build and test process (Estimate).

**The only incidents that reached a user came from one habit: refusing to continue when PV could not prove something.** Checked, from the issue tracker:

- An updated daemon rejected records written by the previous version and started a second Postgres on the same data (issue 335).
- `pv status` reported a healthy machine as broken because reading firewall rules needed root (issue 306).
- Read-only commands failed inside agent sandboxes because they tried to tighten file permissions (issue 517).
- One half-written worktree folder silently stopped worktree discovery for a whole project for eleven days (issue 526).

**Most release checks have never caught anything.** The release tool has 178 individual checks. In the logs of all 45 failed release runs, only four have ever fired, and one of those was self-inflicted. Almost all were added in the first two weeks, mostly as commits answering automated review-bot comments, before publishing had run once (Checked).

**Some strict checks clearly earned their place.** Keep these:

- Test runs against the real Caddy and PHP caught a gateway bug that the test stand-in accepted without complaint.
- The release gate refused an incomplete manifest four times.
- The shell checks on built binaries (wrong processor type, linked against Homebrew, wrong minimum macOS) failed real builds ten times.
- A minimum-version guard prevents a repeat of issue 335.

**The test harness is the biggest source of self-inflicted work, and it was also necessary.** It was built to stop test processes leaking (375 stray processes on your laptop at one point) and it worked. It needs to stop growing, not be torn down.

**Real gaps sit next to the ceremony.** While the release tool checks that a commit hash has exactly 40 characters in a field no program reads:

- the PHP build tool was an unpinned nightly download;
- no upload sets cache headers;
- the daemon's own log never rotates (91 MB on your machine);
- the downloads folder is never cleaned (1 GB on your machine);
- the file writer with 152 callers skips the step that makes a write survive a power cut.

All Checked.

### Corrections to things I told you earlier

- **"45 flaky-test commits in two months" was wrong.** The search matched words like "trace". The real figure is 11 in two months, 31 in eight. About 26 of those 31 were the tests' fault and 5 were real product bugs the tests correctly exposed.
- **"64 test commits against 31 feature commits" was misleading.** Most were your own test cleanup in late October, which deleted about 36,000 lines.
- **The release tool cannot shrink to "12–15%".** Codex was right. The honest end state is about 10,700 lines, down from 20,097 (Estimate).
- **The certificate weakness I reported in the root helper is real but adds little.** PV's certificate authority key is already readable by your user account, which is the same trade-off the well-known tool mkcert makes. A program running as you can already sign certificates your machine trusts. I verified this in the code. So it is not a reason to remove the helper, and the helper stays (section 3.3).

---

## 3. Decisions in DESIGN.md that are costing you

Each entry says what the document requires today, what that costs, what comparable tools do, what I recommend, and why I chose that over the alternatives.

### 3.1 What DESIGN.md is for

**Today.** AGENTS.md tells agents to consult DESIGN.md before any decision and to ask when something is not covered. Every sentence is treated as binding. The document includes exact timeouts, lock file paths, library names, the wording of output lines, the continuous-integration job list, and a command reference that has already drifted from the real commands.

**Cost.** Each mechanical sentence becomes code plus tests that pin it. The gateway section's two densest paragraphs each pack ten or more mechanical rules; the file that implements them has 118 commits, 73 of them fixes (Checked). "Ask when not covered" stalls agents, and it contradicts the rule on the same page to choose the simplest implementation.

**Recommendation.** DESIGN.md states three things only:

- what the user experiences, including what they see when something fails and the one command that fixes it;
- safety promises that must never be broken (for example: never delete user data except in named cases; never run a project's commands without approval);
- the few mechanisms that are themselves the decision (for example: the gateway is Caddy; releases are folders switched by a link).

Everything else moves next to the code it describes: timings become named constants with a test, output wording lives in snapshot tests, the build matrix lives in the workflow file, and the command list is whatever the program's own help prints. Target size is 600 to 800 lines from 2,066. That is a target, not a rule.

Three rule changes go with it:

- Replace "if not covered, ask" with "choose the simplest option that meets the stated outcome and say so in the pull request".
- A bug fix adds a sentence to DESIGN.md only if it changes an outcome.
- A performance change must record a measurement before and after. The costliest duplicated code in the daemon came from a "performance" change with no measurement (section 3.5).

**Why this and not a smaller trim.** Deleting individual sentences treats the symptom. As long as mechanics are welcome in the document, every future fix adds them back.

### 3.2 Platforms and versions PV promises

| Promise today | What it costs (Checked) | Recommendation |
|---|---|---|
| Every crate must compile on Windows, though Windows is not supported | 103 platform branches in 32 files; five fix commits just to keep it compiling; the slowest job on every pull request | **Drop it.** The stubs return "unsupported" for every hard part, so they bring a real Windows version no closer. When Windows is real, design it from Windows' own building blocks |
| Intel Macs | No PHP build exists for Intel, so an Intel Mac cannot run a project today; an 11-minute test job; one of the four platforms every recipe has to list | **Decided: finish Intel support.** I recommended Apple Silicon only, because macOS 26 is the last release for Intel Macs. The missing PHP build was parked because the pre-release StaticPHP failed to link FrankenPHP on Intel; one trial build with stable 3.0.0 shows whether that is fixed |
| Linux in version 1, with a 14-combination test matrix | About 4,800 lines; several jobs per change; every change at the system boundary has to be made twice | **Decided: Linux stays, with today's full testing on every change.** I recommended lighter testing on pull requests; you chose to keep the full set |
| MySQL 8.0, 8.4 and 9.7 | Each track is an hour-long build on four platforms; 8.0 reached end of life upstream in April 2026 | **Decided: keep 8.0 as a compatibility track.** I recommended stopping it. You develop against a production database that still runs 8.0, and hosted 8.0 outlives Oracle's end of life: Aurora MySQL 3 until 30 April 2028, paid RDS extended support until 31 July 2029. Developing on 8.4 instead can fail to load that schema, because 8.4 rejects foreign keys to non-unique keys by default and reserves four new words. The cost is smaller than it looked: 8.0.46 is the final upstream release, so only PV's own build changes trigger a rebuild, and no runtime code depends on the track. Remove it when that database leaves 8.0 or on 30 April 2028, whichever comes first |
| Seven third-party Postgres extensions (pgvector, PostGIS, TimescaleDB and others) | None is built (Checked). A "preload" feature has a database table, a migration and tests, but no production code ever writes to it | **Keep every built-in extension and build pgvector now.** The 43 or 44 extensions that ship with Postgres itself, including `pg_trgm`, `pgcrypto`, `citext` and `unaccent`, are built and tested today and are not affected. pgvector is the one third-party extension you have asked for (issue 353) and it needs no preloading. The other six become a roadmap note. Delete the unused preload code with a new migration that drops its table. The only shipped extension that loses anything is `pg_stat_statements`, whose statistics need preloading and so already do not work |

**Where this leaves the scope.** Windows goes. MySQL 8.0 stays as a compatibility track until its removal date. Intel Macs and Linux stay as real, tested platforms, and Intel gains the PHP build it is missing. The cost you are accepting is that changes at the system boundary are made and tested on each platform, which is the price of actually supporting them.

### 3.3 The always-running root helper

**Decided: the helper stays.** You want PV to repair itself without asking for a password, and that is the product choice the helper exists to serve. It lets the daemon put the `.test` name lookup back when it goes missing, and move the lookup port if another program takes it, with no prompt.

**What it costs, so the choice is made knowingly.** About 3,370 lines, a second download in every release, and a root program that updates replace on your users' machines (Checked). That last point is why signing has a firm trigger in section 3.13.

**What to simplify while keeping it.**

- Ship the helper inside each app release under the app's version. Helper-only releases have never been usable: the helper changed four times and every change also changed its protocol, which the design forbids for helper-only releases (Checked). Removing that mode deletes a release-workflow input and a branch of the update command.
- `pv update` replaces the helper only when the one in the release differs from the one installed, so most updates still need no password.
- If an app update is rolled back after the helper was already replaced, the newer helper stays in place and PV reports the mismatch with the command that fixes it (decided, as the simplest option). This deletes the helper-rollback code in the update command, which was the hardest path to test. Name lookup and certificate trust keep working either way.

**If you ever revisit this.** The alternative is what mkcert and puma-dev do: ask for the password only during setup-type commands and leave nothing running as root. Four things would have to be proven first:

1. On real Linux, `.test` lookups and ordinary lookups both work across a reboot, a restart of the system resolver, and a logout.
2. With the saved lookup port occupied, `pv setup` repairs it from a stopped daemon.
3. Interrupted setup and uninstall leave a recoverable state, and `pv doctor` never prompts.
4. An existing install with the helper upgrades cleanly to the design without it.

### 3.4 Gateway reloads

**Today.** When a project changes, PV follows a written procedure before telling Caddy to load a new configuration:

- fingerprint the configuration;
- write a marker saying the process must be replaced;
- run a separate `caddy validate` program;
- keep backups to restore byte for byte;
- check process ownership at four points.

**What Caddy already does.** Its documented load operation validates the new configuration, applies it in one step, keeps the old one if the new one fails, handles requests one at a time, and skips a configuration identical to the current one (Checked against Caddy's source by Codex).

**What Codex found that changes my first answer.** I had planned to delete most of the procedure. Three findings stop that:

- FrankenPHP shuts PHP down before it starts it again, so a rejected reload can leave a whole PHP version not serving. PV's health check does not run any PHP, so it would still report healthy. This is a real gap in today's design, not just a risk of the new one.
- The "must be replaced" marker is what lets PV recover if it crashes between sending a load and confirming it.
- One past bug was a certificate key changing at the same file path, which Caddy's "skip identical configuration" would miss.

**Recommendation, in four steps.**

1. **Now, no design change.** The separate validation program is wrapped in about 710 lines of process-cleanup code. The same guarantees already exist in about 120 lines elsewhere in PV, for project hooks. Share that one implementation. About 600 lines go (Estimate).
2. **Fix the gap.** After any rejected worker reload, either confirm PHP actually answers a request or replace that worker.
3. **Run a trial** with the real Caddy and FrankenPHP builds: send real PHP requests throughout accepted and rejected loads; kill PV in the middle of a load; change a certificate key in place; swap hostnames between projects. If it passes, drop the separate validation step and rely on Caddy's load.
4. **Rewrite the section as outcomes:** a rejected configuration never interrupts running sites; a runtime PV is unsure about gets replaced; an unchanged configuration restarts nothing.

Keep regardless of the trial: the last accepted configuration saved on disk, the detection of certificate changes, and the crash-safe marker.

**Why not delete it all now.** The procedure is over-specified, but parts of it are the scar tissue of real bugs. The trial tells us which parts.

### 3.5 Two copies of the gateway planning code

**Today.** A change tagged as a performance improvement added a second, per-project way to plan gateway changes next to the original whole-system one. It added about 1,500 lines with no timing measurement. At least eight later fixes followed; four were the two copies drifting apart (Checked).

**Why it cannot simply be deleted.** With only the whole-system path, one project's broken configuration can fail a change to a different project. Codex raised this, and the investigator who first proposed deletion re-read the code and agreed.

**Recommendation.** One planner that takes a scope: everything, or the workers affected by one project. The isolation promise stays and the duplication goes. About 350 to 450 lines removed (Estimate).

Two related fixes:

- When a project asks for an optional PHP extension, PV currently tries to install every missing artifact on the machine and can fail on one that has nothing to do with that project. Limit it to what the project needs.
- Remove the rule that a failed worker somewhere else forces a whole-system run. The periodic health check already recovers failed workers.

### 3.6 How PV decides what is "currently broken"

**Today.** `pv status` works out current failures from job history, using rules about which later job "covers" which earlier failure, compared by sequence numbers and timestamps, with one comparison the document itself calls "intentionally asymmetric". The word "coverage" appears 61 times in the busiest file in the daemon, which has about 135 commits, about 80 of them fixes (Checked).

**The problem it solves is real.** Old failures used to keep `pv status` red for days after the repair (issue 307).

**Recommendation.** Keep one current-outcome record per thing that can be healthy or broken: the gateway, each project's environment, each resource track, each project's hooks. Whatever last checked that thing updates its record. `pv status` reads the broken ones. Job history becomes a plain log that never decides health.

**The guard to keep.** Codex found the case where "last write wins" is wrong: a startup job fails, a later repair succeeds, and then the original failure report arrives late and turns the status red again. Each check therefore carries a number assigned when it starts, and an older check may not overwrite a newer one.

Also fix this: a malformed request to the daemon currently creates a failed job that no command can ever clear, and `pv doctor` advises a restart that fixes nothing (Checked). It should get an immediate error reply and leave no record.

### 3.7 Linking projects, worktrees and hooks

A reviewer listed all 34 rules in this area that make PV refuse a request. About three quarters are right and stay, mainly those that protect data or stop untrusted commands from running. The ones to change share one fault: PV refuses when it already knows what you want and could do it safely.

| Today | Change to |
|---|---|
| `pv link` exits with "check `pv jobs`" when the daemon is already setting up the same project | Attach to that run: show its output and finish with its result. Nothing runs twice |
| A discovered worktree whose preparation failed is hidden until you restart the daemon | Show it immediately as "preparing". A failure appears in `pv status` and is retried by `pv link` or by a change to the config |
| A worktree folder PV cannot read stops discovery for the whole project, silently | Skip that one folder and show the problem in `pv status` |
| `pv init` refuses without a terminal | Write the detected config if none exists; refuse only if it would overwrite one |
| Answering No to the shell-profile question fails `pv setup` halfway, after the helper is installed | Skip the profile edit, print the line to add by hand, and continue |
| `pv logs -n` is capped at 5,000 lines | Remove the cap |
| `pv logs` for a resource with several tracks demands a track | Show all tracks, labelled |
| DESIGN.md tells users to run `pv restart`, which does not exist | One `pv restart` that restarts the daemon and everything it runs; remove `daemon:restart` |

**`pv link` when the daemon is already working on the project (decided).** `pv link` and the daemon's automatic worktree setup aim at the same result and run the same three steps in the same order: the project's `prepare` commands, then recording the project and reconciling, then its `setup` commands. The difference is who runs them: `pv link` in your terminal, the daemon in the background for worktrees it discovers.

The rule that makes this safe for agents: **`pv link` fails only when the setup itself fails, never because something else was already doing the work.**

| Situation | What `pv link` does | Result |
|---|---|---|
| The daemon is running this project's setup | Shows that run's output and waits | That run's result |
| The daemon has found the worktree but not started yet | Waits for the run to start, then as above | That run's result |
| Setup already succeeded and the commands have not changed | Reports that the project is linked and ready; runs nothing | Success |
| An earlier run failed | Runs the steps again | The real result |
| The daemon restarts in the middle | Keeps waiting; if the run was lost, runs the steps itself | The real result |
| Commands not yet approved and no terminal (an agent) | Links without running them and names what needs approval | Success, as today |
| A setup command really fails | Shows that command's output | Failure, which the agent should see |
| You press Ctrl-C while watching | Stops watching; the daemon's run carries on | Interrupted |

Each row becomes a test that runs `pv link` with no terminal, the way an agent does.

**Running the commands again on purpose: `pv hooks:run` (decided).** A new command in the same family as the existing `pv hooks:trust`. It runs the project's `prepare` and `setup` commands again, under the same approval rules. This splits two meanings that `pv link` carries today: `pv link` means "make this project linked and ready" and is safe to repeat, and `pv hooks:run` means "run my commands again".

**One thing I got wrong and Codex caught.** I had planned to link a new worktree first and run its preparation afterwards. You decided earlier, on purpose, that preparation runs first so it can replace the copied `.env` file before PV writes its own block into it. Reversing the order would erase PV's block. The order stays; only the hidden state and the "restart the daemon" remedy go.

**Unchanged:** every hook command needs your approval of its exact text, with no `--yes` flag. Automatic discovery plus arbitrary commands is exactly where consent matters.

### 3.8 Deleting a worktree's data

**Today.** When Git removes a worktree, PV deletes that worktree's databases and storage buckets at the next reconcile.

**Decided: keep the data for 5 minutes by default, then delete it, and make the period configurable.** Agents create worktrees faster than a long window would clear them, and a new worktree never gets a removed one's data, so a long wait only fills the disk. It was 12 hours until 2026-12-24.

**Where the setting lives.** A machine-wide setting, changed with a command and stored in PV's state database. This is how `pv php:use --global` already stores the default PHP version. It does not belong in `pv.yml`, for three reasons (Checked):

- the worktree's own `pv.yml` is deleted along with the worktree;
- a discovered worktree reads only its own config, never its source project's;
- every existing `pv.yml` key describes the project, and this one describes the machine.

**What you type (decided).**

| You type | Effect |
|---|---|
| `pv cleanup:delay` | Shows the current period |
| `pv cleanup:delay 12h` | Sets it. Accepts minutes, hours or days: `30m`, `12h`, `7d` |
| `pv cleanup:delay 0` | Delete as soon as the worktree is gone, which is today's behaviour |
| `pv cleanup:delay never` | Never delete automatically |
| `pv cleanup:run` | Delete everything that is waiting, now. It lists the data and asks first; `--force` skips the question |

`pv status` shows, for each project, how much is waiting and when it will be deleted.

**How it behaves.**

- PV already records the moment it noticed a worktree was gone. An item is due when that moment plus the period has passed, worked out each time PV checks. So changing the period also applies to data already waiting.
- Nothing is deleted while PV is not running. If the machine was asleep past the deadline, deletion happens after it wakes.
- The data of a project you unlink goes the same way, but always after 30 minutes: nobody confirms `pv unlink`, and linking the project again within that time takes the data back. `never` stops this deletion too.
- A worktree whose folder is missing for 15 minutes counts as removed, even if Git still registers it, unless it is locked with `git worktree lock`. An ordinary project whose folder is missing for 2 hours is unlinked, and its data then waits the usual 30 minutes. Neither time runs while the folder's drive isn't mounted.
- There is one machine-wide value and no per-project override. An override would be extra machinery for one user; `never` plus `pv cleanup:run` covers "keep this longer".

**What the window does and does not give you.** If the same worktree path is created again within the window, PV treats it as a new project with new, empty databases (Checked). The old data is still there under its old name and can be dumped by hand, but PV does not reattach it. The window is time to rescue data, not an undo.

**Size.** One to three days, mostly because tests need a controllable wall clock and today's test clock only covers elapsed time (Estimate).

### 3.9 Terminal output

**Today.** Output shown in a terminal and output sent to a file or pipe use different words, not just different layout. Removing a track prints "Removal requested" in one and "Queued removal" in the other. There are 71 such branches, each tested twice (Checked).

**Recommendation.** One set of words. A terminal adds colour, symbols and tables; plain output is the same lines without them. Scripts use `--json`, which already exists. The design file governs appearance only, and the code owns the wording.

### 3.10 The manifests

This is the part that cannot be fixed after people install PV, because an installed copy keeps whatever reader it shipped with.

**Today (all Checked).**

- If the resource manifest names one resource or platform an installed PV does not know, that PV rejects the entire manifest. Every install, update and project start fails.
- The app manifest has the same flaw. Publish a build for one new platform and older installs cannot update themselves at all. The only way out is the install script.
- One "minimum PV version" applies to the whole resource manifest and is set to the highest minimum of any single artifact. One new PHP build that needs a newer PV locks older installs out of everything, including the MySQL they already use.
- When the manifest download returns a server error, PV does not fall back to its saved copy.

DESIGN.md knows about the first problem. Its workaround is to update both of your laptops before publishing, which stops working with the first outside user.

**What others do.** Cargo's package index, rustup and the TUF update specification follow the same convention: ignore entries and fields you do not understand, put the minimum client version on each entry, and never change a format in place. A breaking format gets a new address while the old one keeps being published.

**Recommendation.**

- Both readers skip, and log, entries they do not understand. Entries they do understand are still checked strictly.
- Each resource artifact carries its own minimum PV version. An artifact too new for this PV is treated as not installable, with the message "needs PV x.y; run `pv update`".
- The app manifest keeps its single minimum version. It exists so an install cannot skip a release that performs a required migration, and that need is real.
- Strict checking moves to the publishing side, where a mistake should be caught.
- A breaking format change gets a new address.
- On a server error or an unreadable manifest, installs use the saved copy; update checks say they could not check.

**On timing.** Nothing is locked today: you are the only user and a reinstall fixes anything. "Before production" in this plan means before the first other person installs PV. From that day, each of these needs a compatibility plan instead of a reinstall.

**Does a reinstall really pick up where it left off?** Mostly (Checked). The install script never touches the state database, certificates, project links or database data. It then runs `pv setup`, which restarts the daemon. The daemon applies any database changes after taking a backup, and takes over the services already running. Four gaps would bite after a breaking change:

| Gap | Smallest fix |
|---|---|
| `pv setup` turns back on default services you had uninstalled | Mark a default as wanted only when that service has never been recorded |
| Nothing can move files under PV's home folder, so a layout change would orphan data | A rule: a layout change ships with code that moves the files when the daemon starts, or is not made |
| A new daemon that cannot take over services started by the old one may start duplicates. Issue 335 was exactly this | If takeover fails, stop the old service and start it fresh |
| Reinstalling has no automatic rollback, unlike `pv update` | Document the manual steps, or have the script switch back when the daemon reports unhealthy |

A small before-and-after script makes "nothing was lost" checkable after any breaking change. It saves the project list, status, database lists and the count of running services, reinstalls, and compares.

### 3.11 Withdrawing a bad artifact

**Today.** DESIGN.md specifies permanent withdrawal records with a reason, a time and a replacement version. No workflow can publish one, installed PV ignores two of the three fields, nothing has ever been withdrawn, and a withdrawal cannot be undone (Checked).

**Decided: one file in the repository** listing withdrawn artifacts with a reason. Every manifest build reads it. Removing a line reverses the withdrawal, and git history is the audit trail. You asked for the simplest option and this is it: one small file replaces a record type, a storage folder and a sync step.

Two guards from Codex:

- Publishing must read the current list from the main branch, not the list as it was at the commit being built. Otherwise re-running an old release brings a withdrawn artifact back.
- It must be possible to withdraw the last available artifact in an emergency.

One fix: today a withdrawn PHP build with no replacement makes `pv update` stop before updating anything else (Checked). It should report that track as blocked and carry on.

### 3.12 Release channels

**Today.** Two separate buckets, staging and production, with the download address built into the app when it is compiled. Moving a release to production means compiling again, so what users receive is not byte-for-byte what you tested.

**How others do it (Checked against each project's own documentation).** Channels are the norm, and they almost always share one storage location and one domain. A channel is a small file, named after the channel, that says which version is current. The large files never change once published and are shared by every channel.

| Tool | A channel is | Reaching stable means |
|---|---|---|
| npm | A named tag pointing at a version (`latest`, `beta`) | Moving the tag to a version already published: the same bytes |
| Kubernetes | A text file such as `stable.txt` holding a version | Updating the file |
| Flutter | One entry per channel in a single manifest | Updating the entry |
| rustup | A manifest file per channel on one host | Building again from the stable branch |
| Node.js, Tailscale | A folder per channel on one host | Building again |
| VS Code, Chrome | A separate app installed alongside | Building again |

The last column is the difference that matters. You want the first group, where stable is pointed at files that were already tested.

**Decided: adopt channels, and take the staging and production split out of the app.**

- **One bucket, one domain, one address built into the app.**
- **Published files are permanent and filed by version.** The app and every resource build are uploaded once and never changed.
- **A channel is two small files:** one saying which app version is current, one listing the resource builds. For example `channels/stable/app.json` and `channels/stable/resources.json`, with the same pair under `channels/beta/`.
- **Two channels to start: `stable` and `beta`.** Every release lands on beta first, and beta is where you test. It replaces today's staging at no extra cost. A nightly channel needs automated builds of every change and someone who wants them; add it when both exist, by adding a third folder.
- **Version numbers are plain** (`0.4.0`, with no `-beta` suffix), because the same files later become stable. A version is "beta" only because beta's file names it and stable's does not yet. If `0.4.0` turns out bad on beta it is never promoted, and the fix is `0.4.1`.
- **Promotion writes stable's channel file from a tested beta one**, behind your approval click. It keeps the tested file's list of builds and checksums exactly, changes only the channel the file names from `beta` to `stable`, and (once signing exists) signs it with the stable key. Nothing is rebuilt and no large file is copied. You promote a specific saved copy that you tested, not whatever beta holds at that moment. The app and the resources are promoted separately, so a fixed PHP build can reach stable without an app release.
- **The channel is a saved machine setting**, stored in PV's state database like the default PHP version, and read by both the command-line tool and the daemon. The install script takes `--channel beta`, and `pv update --channel beta` switches later. It is not an environment variable: the system starts the daemon, so it never sees your shell's variables.
- **Switching back to stable waits; it never downgrades.** An older database server may be unable to read data a newer one wrote.
- **A bad stable release** is handled by pointing stable back at the previous version, which protects new installs at once, and by shipping a fix as the next version for copies that already updated.

**The one weakness, and its control (Checked against Cloudflare's documentation).** A long-lived Cloudflare storage token can be limited to a bucket but not to a folder inside it. So the job that publishes to beta holds a token that could also overwrite stable's files. Two controls:

- the job that changes stable's channel files runs only after your approval;
- Cloudflare's bucket locks, set on the folders that hold published files, stop any script from overwriting or deleting them.

The locks do not cover the channel files themselves, which have to stay writable. Until signing (section 3.13) is added, the approval is therefore a procedure, not a barrier: the beta job's token could still write stable's channel files. Signing closes it, because the signing key is available only to the approved job and PV rejects a channel file without a valid signature.

**What happens to the staging bucket (decided).** It leaves the release flow and is kept only as a scratch area for testing changes to the release workflows themselves, with its own token that cannot touch the real bucket.

### 3.13 Signing

**Position: do not add signing now. Add it once, right before anyone other than you installs PV.** Until then, nothing about signing needs doing.

**What signing is.** Today PV trusts whatever is in the bucket. With signing, the release job stamps each release using a secret only you hold, and PV checks the stamp before installing. Someone who gets into the bucket cannot fake the stamp.

I had first recommended signing before production. You asked for what is needed now and nothing more, and the research supports you.

**What today's checks cover.** A secure connection plus a checksum stops tampering on the network and corrupted downloads. It does not stop anyone who can write to the bucket, because the checksum sits in the same bucket as the file.

**Why that is acceptable today.** With you as the only user, nearly anyone who could write to the bucket already has your laptop or your release pipeline, and with either they could sign as well. Signing would add almost nothing. You are also in ordinary company: rustup, uv and Deno verify nothing beyond a checksum from the same server (Checked).

**Do now (all small).**

- The approval step and bucket locks from section 3.12.
- PV refuses to install a version older than the one it has. It is a one-line check, and it is also what makes signing sound when it is added.

**The trigger for signing: before the first person other than you runs the install script.** The reason is the root helper you are keeping (section 3.3). From that moment, a leaked storage token means someone else's machine runs replaced code as root.

**What to add at that point.** One signing key, the way Sparkle (the update framework most Mac apps use), Tauri and mise do it (Checked). mise is the closest comparison: a developer command-line tool written in Rust with a single public key built in.

1. Create two key pairs, once, on your laptop: one for beta and one for stable.
2. The private halves go into the release jobs' secrets, with copies in your password manager: the beta key in the beta publishing job, the stable key only in the approved promotion job. Both public halves are built into the app.
3. Each job signs the channel file it writes and uploads the signature as a separate small file next to it. The signed file names its channel, and PV accepts a channel file only if it names the channel PV follows and is signed by that channel's key. A beta key can therefore never produce a file a stable install accepts, and someone who overwrites stable's channel file without the stable key only makes it unreadable, which installs report as a failed check.
4. PV downloads both, checks the signature, then checks each file's checksum as it does today. The channel file already lists every checksum, so one signature covers everything.
5. If the key is lost, restore it from the password manager. If both copies are gone, make a new key and users reinstall.
6. If the key leaks, make a new one and tell users to reinstall. A release signed with the leaked key cannot be trusted to announce the new one, because whoever holds the leaked key can sign a competing announcement.

Three things still need designing at that step, all raised in review of this plan:

- **The first install.** PV cannot check the install script, because PV is not installed yet when the script runs. The script must come from somewhere other than the release bucket (for example the repository on GitHub), and it must check the channel signature with the public key it carries before it runs anything it downloads.
- **Old signed files replayed.** Someone who can write to the bucket could put back an older, validly signed channel file, for example one that still lists a withdrawn build. Installed copies refuse a channel file older than the last one they saw; fresh installs also need protection, such as an expiry date in the signed file.
- **Key rotation.** Covered in step 6: a reinstall, or a second offline key added before there are users who cannot simply be messaged.

About a day of work and nothing extra per release (Estimate). The checking code is a small, widely used library with no dependencies of its own, maintained by the author of the signing format.

**No trap in waiting.** The signature is a separate file, so adding it changes no format, and copies of PV without the check simply ignore it. The two-key setup and rehearsal I proposed earlier are dropped. A second, offline key can be added in five minutes when you have users you cannot simply message.

### 3.14 Decisions I recommend leaving alone

**Database migrations.** Two reviewers wanted to drop the rule that the previous version must be able to read a newer database, and restore a backup on rollback instead. Codex showed that the restore would have to be performed by the previous version, inside the failure path of an update, where today only the program is restored. That means new, risky code in the worst possible place, to remove a rule that has no recorded incident. Keep the rule, state it as the standard practice (add first; remove a release later), and do not squash the 18 existing migrations.

**The monitor processes.** PV starts a small companion process per runtime so databases and workers keep running while the daemon restarts. One reviewer proposed removing them to save about 2,500 lines. I disagree: your databases would restart on every `pv update`, the code has been stable since October, and crash recovery would need most of the same logic anyway. One adjustment: uninstall must never be permanently stuck. Forcing may stop processes PV can prove it started, but PV must not delete Postgres data while a Postgres process might still be writing, and the error must say exactly what to do.

**Hook approval, the strict `pv.yml`, the `.env` managed block.** All three are right. Rejecting unknown keys in `pv.yml` catches typos that would otherwise mean a database silently never created. Improve the message: "unknown key `mysq`; did you mean `mysql`? If this key is from a newer PV, run `pv update`."

**Automatic rollback of a failed app update.** It has already saved a real update once (issue 374).

### 3.15 Promises the document makes that nobody built

- "PV rotates logs by size." True for the services PV runs; the daemon's own log grows forever.
- The downloads folder has no limit and no cleanup.

Both are small to fix and are in Phase 1.

---

## 4. The plan, in order

Three principles set the order:

1. Anything that cannot be fixed by a reinstall once other people have PV comes before anyone else installs it.
2. Code is moved before it is changed, so every change is readable.
3. When a change contradicts DESIGN.md, the same change amends DESIGN.md.

Sizes: **S** is under a day, **M** is one to three days, **L** is more. All are estimates.

### Phase 0: decide, and change the rules of the game

| # | What | Why |
|---|---|---|
| 0.1 | Answer the open questions in section 6 | Several phases depend on them |
| 0.2 | Change AGENTS.md: DESIGN.md states outcomes; where it is silent, choose the simplest option and note it; performance changes need a measurement | Until this changes, agents will keep writing mechanics back into the document and treating them as binding |

### Phase 1: fixes with no downside

Each is independent and can ship on its own.

| # | What changes | Why | How you know it worked | Size |
|---|---|---|---|---|
| 1.1 | MySQL builds stop packaging the test suite and static libraries, and strip debug symbols | One archive is 526 MB today. Repacking it without the test suite and static library gave 94 MB (Checked); stripping should take a little more off. It also gets under Cloudflare's 512 MB caching limit | One Linux and one Mac build; archive near 90 MB; the existing start-and-query test passes | S |
| 1.2 | Pin the PHP build tool to StaticPHP 3.0.0 with recorded checksums, in one small file the PHP recipe reads | See "The StaticPHP story" below | Two builds from the same commit use the same tool; upgrading later is a one-file edit | S |
| 1.3 | Trial PHP builds with the pinned tool: one to see which of five nightly-era workarounds can now be deleted, and one on an Intel Mac runner to see whether the FrankenPHP link failure that parked Intel is fixed | Each workaround was a patch around a nightly change; upstream has since fixed at least two. The Intel result decides how step 2.14 goes | Build passes with the workaround removed; the Intel build links | S each |
| 1.4 | An app release can no longer silently drop a platform | Today a higher version published for one platform removes the others from the manifest (Checked) | A test row; dropping a platform needs an explicit entry | S |
| 1.5 | Resource publishing reads only resource records | It currently picks up app records uploaded by the Linux test job in the same run (Checked) | Publishing succeeds from a run that included that job | S |
| 1.6 | Publishing can be retried: an identical file or record already present counts as done; different content is an error | Today a failed publish can only be retried by inventing a new revision number | Run the same publish twice against the beta channel; both succeed | M |
| 1.7 | The main file writer forces data to disk before and after the rename | It has 152 callers and can lose a file in a power cut; the two other copies of this code already do it (Checked) | A unit test of the call order; existing tests pass | S |
| 1.8 | Pin the Rust compiler version in the repository | Twice, a new Rust release broke every job overnight (Checked) | The automated checks use the pinned version | S |
| 1.9 | Lint settings only: tests may use the "stop on error" shortcuts; "this cannot fail" may be written with a reason; warnings locally, errors in the automated checks | No well-regarded Rust project checked bans these. Banning them produced error handling for things that cannot happen | Lint passes | S |
| 1.10 | A malformed request to the daemon gets an immediate error and leaves no job behind | It currently leaves an uncleared failure and misleading advice (Checked) | The existing test, renamed; `pv status` stays green | S |
| 1.11 | `pv update` carries on when one track is blocked | One withdrawn PHP build currently stops every other update (Checked) | A test: other tracks update; the blocked one is reported | S |
| 1.12 | The daemon opens its log once and rotates it by size; downloads are deleted after a successful install and leftovers after seven days | A 91 MB log and a 1 GB cache on your machine (Checked) | Log files stay bounded; the folder empties after installs | S–M |
| 1.13 | `pv setup` continues when you decline the shell-profile edit | It currently stops halfway (Checked) | Setup completes and prints the line to add | S |
| 1.14 | Delete the stale plan documents (about 32,000 lines), after copying four findings into comments next to the code they explain | Agents search and read them. The four findings are recorded nowhere else, including why the test stand-in is copied and not linked: macOS killed linked copies in about half of parallel runs | Search results no longer return superseded designs | S |
| 1.15 | Make the real-program end-to-end run reliable and schedule it nightly | It caught the one gateway bug the stand-in missed, but it has failed 21 of its last 30 runs, so nobody can trust it. Phase 4's gateway work needs it as a safety net | Green for a week | M |

**The StaticPHP story.** You remembered correctly. PV downloaded StaticPHP from a nightly address, so the tool changed underneath you between builds while always reporting the same version string. It broke PHP builds twice. On 12 August a nightly fetched an extension from a branch that would not download. On 1 September another stopped linking the PHP sources PV had verified, and every PHP track failed. Each time a workaround was added to the build script and never removed. There has been no successful Mac PHP build since 1 September (Checked, among the last 60 runs). PV used the version 3 nightly because version 3 existed only as an alpha then. Version 3.0.0 was released as stable on 30 November 2026, with checksums for all four platforms, and it contains every feature the recipe uses. Two options are accepted under their old names through a compatibility layer, which the trial build in 1.3 will confirm.

### Phase 2: what should be settled before anyone else installs PV

You are the only user today, so none of this is urgent in calendar terms. It is grouped here because each item becomes expensive the day a second person installs PV.

| # | What changes | Why before others install | How you know it worked | Size |
|---|---|---|---|---|
| 2.1 | Both manifest readers skip and log what they do not understand; the release tool keeps a strict mode | Installed copies keep their reader (section 3.10) | Tests: unknown resource, unknown platform, unknown field. The manifest still loads; the release tool still rejects all three | M |
| 2.2 | Minimum PV version per resource artifact; the app manifest keeps its single minimum | Same | An artifact that is too new is skipped with the "run `pv update`" message | S |
| 2.3 | Saved-manifest fallback on server errors; a breaking format gets a new address | Same | A simulated server error still lets an install proceed | S |
| 2.4 | Channels: one bucket, permanent versioned files, a pair of channel files each for `stable` and `beta`, each file naming its own channel (so signing can be added later without a format change), the channel saved as a machine setting, `--channel` on the install script and on `pv update` | The address and layout are what installed copies remember | Install with `--channel beta`: the tool and the daemon both read beta's files. Promoting changes what a stable install sees | M–L |
| 2.5 | Approval before stable's channel files change; bucket locks on published files; PV refuses to install an older version | Cheap protection that does not depend on signing | Only the approved job writes stable's channel files; overwriting a published file is refused. Until 2.13, the beta job's token could still write stable's channel files (section 3.12) | S |
| 2.6 | Cache headers on every upload (long-lived for permanent files, short for channel files); the install script also served at `/install` | Without headers Cloudflare may serve a stale channel file. The public address should be final from day one | The headers appear in a request; `/install` returns the script | S |
| 2.7 | The withdrawal list in the repository; the two unread fields removed | Installed copies will read the withdrawal field for as long as they exist, so its meaning should be settled | Withdraw an artifact on beta and reverse it | M |
| 2.8 | Scope cut: Windows stubs and job | It is far cheaper to remove before anyone depends on it | The Windows check is gone | M |
| 2.9 | The helper ships inside each app release under one version; helper-only releases are removed. The helper protocol follows the state database's rule: requests are added first and removed a release later, and a release that removes one raises the app manifest's minimum version so no install can update past it in one jump. An app rolled back after any allowed update can therefore still use the newer helper | It simplifies every later release | An ordinary update needs no password; a helper change prompts once; a rolled-back app can still ask the newer helper to repair DNS | M |
| 2.10 | Removed worktree data is kept for a configurable period, 5 minutes by default (section 3.8) | Deleting data on a weak signal should not reach other users | Remove a worktree: `pv status` shows it waiting with a deletion time; `pv cleanup:run` deletes it now | M |
| 2.11 | Build pgvector into the Postgres artifacts; delete the unused preload code | It is the one third-party extension you have asked for yourself (issue 353) | `CREATE EXTENSION vector` works in the built artifact | M |
| 2.12 | Reinstall as upgrade (section 3.10): setup respects earlier uninstalls; a failed service takeover restarts the service and never starts a duplicate; a before-and-after check script | It is what makes "change anything and reinstall" true | The script reports identical projects, databases and service counts | S–M |
| 2.13 | Signing with one key, a trusted first install, and protection against replayed channel files (section 3.13) | Only when the first other person is about to install | A tampered or replayed channel file is rejected; a beta-signed file is rejected by a stable install; the published install command, run on a clean machine, verifies `pv` and `pv-helper` before running either | M |
| 2.14 | Finish Intel Mac support: build PHP and FrankenPHP for Intel, and include Intel in a full build of every resource | An Intel Mac cannot run a project today. Depends on the trial in step 1.3 | A full build produces every artifact for Intel; a project serves on an Intel Mac | M, if the trial passes |

Steps 2.4 to 2.6 need you to do something outside the repository: bucket locks and cache rules in Cloudflare, and the approval rule on GitHub.

### Phase 3: releasing, finished

**Where it ends up.** Today a resource release takes about eleven manual steps across two workflows, with a run number copied by hand.

| Operation | Today | After |
|---|---|---|
| Release the app | 7 steps; no path to real users exists | Push a version tag; test on the beta channel; click Approve to point stable at it |
| Rebuild one resource | 11 steps, two workflows | Bump the revision; start one workflow; test; promote |
| Withdraw an artifact | About 10 steps with storage credentials on your laptop | Edit one file; start one workflow |
| Promote to stable | Not possible | Start one workflow; click Approve. Nothing is rebuilt or copied |

| # | What changes | Why | Size |
|---|---|---|---|
| 3.1 | One resource workflow. The list of builds is generated from the recipe files for Mac and Linux alike, replacing eight copy-pasted Mac jobs. Publishing is a job in the same run | No run numbers, no rule about building and publishing from the same commit, and adding a track means editing one file instead of four or five | L |
| 3.2 | The app workflow starts from a version tag and reads its settings from a checked-in file | Removes every hand-typed input | M |
| 3.3 | A promote workflow that writes stable's channel file from a tested beta one (same builds and checksums, channel set to `stable`), with a check that every default track is installable on every platform that resource supports | This is the check that correctly refused incomplete manifests four times. It moves from routine staging publishes, where it blocked unrelated work, to promotion, where it matters | M |
| 3.4 | A small maintenance workflow: rebuild the manifest (for withdrawals), go back to an earlier manifest, and prune old files | Withdrawal and rollback currently have no path. Pruning shows its plan first and deletes only when told | M |
| 3.5 | Trim the release tool: 178 checks become 71 kept, 57 relaxed, 50 deleted, following the rule-by-rule review | Section 2 | M–L |
| 3.6 | One source of truth for each value that is currently written in several places | Adding one PHP extension currently means editing three lists. The minimum macOS version is written in six places | M |
| 3.7 | Trim the tests of the build scripts from 62 to about 44, folding near-identical ones into tables | Keep every test tied to a failure that really happened; delete the ones that pin the wording or internal order of a shell script | M |
| 3.8 | One `RELEASING.md` of about 80 lines replaces the five release skills and the three-person sign-off checklist | Those documents exist to walk people through the complexity the steps above remove | S |

**How the release-tool checks were sorted.** A check is kept if removing it would let a broken or wrong artifact reach users, or cause a confusing failure much later. It is relaxed if only part of it does that. It is deleted if something else already catches the same problem, or if it only verifies a value the tool itself just produced. An example of the last kind: the tool is given a storage path as an argument, and then checks that it equals the path the tool would have worked out by itself.

**Honest size.** The release tool goes from 20,097 lines to about 10,700, and release workflow files from about 2,070 lines to about 770 (both Estimate).

### Phase 4: the shape of the code

The standard here is what well-regarded Rust projects actually do. A reviewer checked uv, ruff, cargo, jj, ripgrep and mise in their public repositories. The verdict was that PV's foundations and tooling are above average, and that what makes it read as machine-written is structure, naming and a loosely typed boundary between the command-line tool and the daemon.

**4A. Names and layout (mechanical).**

| # | What | Why |
|---|---|---|
| 4.1 | Rename every crate with a `pv-` prefix. Make the top-level project a pure container and move the program and its tests into a crate | `config`, `state`, `cli`, `daemon` and `platform` collide with existing public Rust packages; `config` alone has 137 million downloads. Every reference project prefixes its crates so in-house code is recognisable at a glance |
| 4.2 | Add checks for dependency licences and known vulnerabilities; use one storage-client library instead of two | Two of the reference projects run this check. The second library is used by one file |

**4B. Rules that cost more than they return.**

| # | What | Why |
|---|---|---|
| 4.3 | Remove the ban on starting programs directly, along with 28 one-line renames that exist only to get around it | Nothing enforces the ban's stated purpose: the renames bypass it. The real rule becomes one sentence: anything that outlives the command that started it goes through the supervisor |
| 4.4 | Point the ban on standard file calls at `fs-err`, a widely used drop-in library that adds the file name to error messages, as uv does | PV copied uv's ban list item for item but pointed it at PV's own helpers. That one difference produced about 265 of the 349 exceptions scattered through the code |
| 4.5 | One small shared crate for the dozen file helpers that carry real policy: replace a file safely, private permissions, refuse to follow links, never overwrite | Three near-copies exist today, and they disagree on durability (step 1.7) |
| 4.6 | Keep the ban on real timers and sleeps | It is what lets a test move PV's clock, so a ten-second timeout is tested instantly. Real sleeps in tests caused seven of the 31 timing-related fixes |

End state: about 4 exceptions in the code instead of 349 (Estimate).

**4C. Files nobody can read (moves first, then changes).**

Three source files are over 4,500 lines. The largest is 3,241 lines of code followed by 6,890 lines of tests in the same file.

| # | What | How you know it worked |
|---|---|---|
| 4.7 | Split the jobs file, the gateway file and the database file into folders of files with one responsibility each. Move only; change nothing | The diff tool shows only moved lines; tests pass unchanged |
| 4.8 | Move tests that exercise whole scenarios out of source files into the test folders. Small tests of single functions stay beside their code | Same |

**4D. Tests must exercise what ships.**

Today the daemon passes around an optional table of resources where "absent" means "use the real one". Production always passes "absent" and rebuilds the table in twelve places; tests pass a fake one. As a result the update job runs on a different kind of thread under test than in production (Checked), and about fifteen functions exist only for tests. PV's own rules forbid this.

| # | What | Size |
|---|---|---|
| 4.9 | Build the table and the download client once when the daemon starts and pass them in everywhere. Tests supply fakes through the same door | M |
| 4.10 | Delete the four pairs of twin functions that exist only to absorb the optional value | S |
| 4.11 | Delete the test-only entry points and point their tests at the real ones | M |
| 4.12 | Teach the MySQL stand-in to answer a minimal real conversation, then delete the production switch that skips real MySQL commands under test. Try it first: the stand-in was simplified once before for a build reason | M |

**4E. Duplicated logic.**

| # | What | Size |
|---|---|---|
| 4.13 | One pipeline for running a job in the foreground. Today the "reconcile" and "update" jobs each have their own copy of accept, wait, stream progress and finish | M |
| 4.14 | Share the process-cleanup code between hooks and gateway validation (section 3.4, step 1) | S–M |
| 4.15 | One gateway planner with a scope (section 3.5) | L |
| 4.16 | The health-status model (section 3.6) | M–L |
| 4.17 | One way to install and update resources. Today the command-line tool has its own engine next to the daemon's, contradicting DESIGN.md, which says these commands submit daemon jobs. App activation and rollback stay in the foreground, because they must survive the daemon being replaced | L |
| 4.18 | The updater's duplicate copies of version, checksum and address handling fold into the resources crate; version comparison uses the standard library for it. The hand-written comparison rejects versions like `1.0.0-rc.1`, so the first release candidate would break update checks | S |

**4F. The boundary between the tool and the daemon.**

| # | What | Why |
|---|---|---|
| 4.19 | Requests and replies become defined types on both sides | Today the job kind and scope travel as free text that the daemon re-parses, and the tool walks through the reply by hand. With defined types the two sides cannot disagree, and about 250 lines of text checking go (Estimate) |
| 4.20 | One shutdown signal and one "startup finished" signal that tests can wait on | The daemon has four shutdown signals. Tests currently detect startup by polling the database, which three separate flaky-test fixes patched around |
| 4.21 | Errors: a failure gets its own name only if code reacts to it differently or the user needs a distinct message. Remove the catch-all | The daemon's error type has 65 kinds. One named "unexpected protocol response" is used 45 times for unrelated failures, which misleads whoever is debugging |

**4G. The command-line tool.**

| # | What | Why |
|---|---|---|
| 4.22 | One shared test environment in place of 21 hand-written copies | Adding one capability currently means editing many test files |
| 4.23 | Short aliases (`pg`, `mail`, `s3`) declared as aliases instead of fourteen separate commands; one table describing each resource | Adding a command touches about two places instead of about seven |
| 4.24 | One wording, two layouts (section 3.9) | Removes most of the 71 branches and the doubled tests |
| 4.25 | The link, worktree and no-terminal changes from section 3.7, including `pv link` attaching to a run in progress and the new `pv hooks:run` | Fewer refusals, and `pv link` becomes safe for an agent to repeat |

**4H. Smaller items.** Split the 5,205-line database file and replace hand-written conversions between names and stored text with a standard library. Check stored data when it is written, not again each time it is read. Merge three copies of the code that finds `${...}` placeholders in `pv.yml`.

### Phase 5: the documents

| # | What |
|---|---|
| 5.1 | Rewrite DESIGN.md section by section as outcomes and safety promises. Much of this happens alongside Phases 2 to 4 as each change amends its section; this step is the final pass |
| 5.2 | A real README: what PV is, how to install it, five commands to start, and a map of the crates |
| 5.3 | An ARCHITECTURE.md of 200 to 400 lines: the tool, the daemon and how they talk; what reconciling means; where state lives; where root is needed; how tests use stand-ins |
| 5.4 | A paragraph at the top of every crate saying what it is for |
| 5.5 | Replace the rules in AGENTS.md and CONTRIBUTING.md with about 23, each with its reason. A draft exists. Move the long sections on test fixtures and the test clock next to the code they describe |

Three of the new rules come straight from the incidents in section 2:

- Commands that only read must never write or "fix" anything, and must report "unknown" when they cannot see something, not fail.
- One bad item must not block the others: skip it and report it.
- A check that refuses to continue must say what to do next.

One existing rule gets an exception. "Do not preserve backward compatibility" stays, **except** for data PV itself wrote that an installed PV must keep reading. Issue 335 was that rule applied to stored records.

---

## 5. What I am deliberately not recommending

| Idea | Why not |
|---|---|
| Move downloads to GitHub Releases | Installed copies hold the manifest address permanently. Your own domain lets you change what is behind it. Storage cost is negligible at these sizes |
| Squash the 18 database migrations | Cosmetic gain, real risk to your existing machines |
| Remove the monitor processes | Section 3.14 |
| Automatically retry failing tests | One recorded failure reproduced in seven of nine parallel runs; retries would have hidden it |
| Turn on the broad extra lint group that uv uses | It would add a large number of new warnings to a codebase you want less rule-bound. Revisit once the rest has settled |
| Rewrite downloads to be fully asynchronous | The current approach is a legitimate, documented technique. This is tidying, not a problem |
| Switch to the standard `tracing` logging library now | It needs every background task to be told which log to write to, and one forgotten task logs nowhere. Step 1.12 gets the benefits you need (one writer, rotation) with a small change, and its call sites would convert one for one if you adopt `tracing` later |
| Replace the release tool with an off-the-shelf one (cargo-dist) | It targets GitHub Releases and its own manifest format; it does not fit a custom domain or PV's updater |
| Delete the test stand-in programs | They are why tests are fast and predictable. Freeze their scope instead; where fidelity matters, use the real-program run |
| Split the gateway into its own crate | Split it into files inside the daemon first and see whether a crate is still wanted |

---

## 6. Decisions

All eighteen were settled in discussion on 2026-12-07 and 2026-12-08. Three went against my recommendation (8, 9 and 10, which was reversed on 2026-12-16), and on one you replaced a detail of mine with a better idea (14). They are marked in bold, and the plan follows your choice.

| # | Question | Decision |
|---|---|---|
| 1 | Which third-party Postgres extensions to build | pgvector only. The built-in ones, including `pg_trgm`, stay. The other six become a roadmap note |
| 2 | Commands for removed worktree data | `pv cleanup:delay` and `pv cleanup:run`, with a 5-minute default. Data of an unlinked project always waits 30 minutes; `never` covers both |
| 3 | Release channels | `stable` and `beta`. Nightly later, when automated nightly builds exist |
| 4 | Root helper | It stays, and ships inside each app release under one version. Helper-only releases are removed |
| 5 | Helper after a rolled-back app update | Leave the newer helper in place and report the mismatch. Chosen as the simplest: it deletes the helper-rollback code |
| 6 | Old staging bucket | Kept as a scratch area for testing the release workflows, with its own token |
| 7 | Windows compile promise | Dropped |
| 8 | Intel Macs | **Finish Intel support.** I recommended Apple Silicon only. Depends on a trial build (see below) |
| 9 | Linux | **Stays, with full testing on every change.** I recommended lighter testing |
| 10 | MySQL 8.0 | **Kept as a compatibility track, never a default.** Reversed on 2026-12-16 from "no longer published", which I recommended: you develop against a production 8.0 database. Removed when that database leaves 8.0 or on 30 April 2028, whichever comes first |
| 11 | Output wording | One wording; a terminal only adds colour, symbols and tables |
| 12 | `pv link` while the daemon is setting up the same project | Attach to that run, under the rule in section 3.7 that `pv link` fails only when setup itself fails |
| 13 | Restart command | One `pv restart`; `daemon:restart` is removed |
| 14 | `pv link` after setup already succeeded | Report ready and run nothing. **A new `pv hooks:run` command** runs the commands again on purpose. This was your idea, in place of the flag I proposed |
| 15 | What DESIGN.md is for | Outcomes, safety promises, and the few mechanisms that are themselves product decisions (for example, the gateway is Caddy). Agents choose the simplest mechanics and note it |
| 16 | Withdrawing an artifact | A file in the repository. Chosen as the simplest: one small file replaces a record type, a storage folder and a sync step |
| 17 | Failed worker elsewhere forcing a whole-system update | Rule removed |
| 18 | Separate gateway validation step | Run the trial; drop the step only if it passes |
| 19 | A machine's default PHP track | Recorded at setup; changes only with `pv php:use --global`. A newer manifest default applies to fresh machines |
| 20 | Default services on `pv setup` | Added only if PV has never recorded that resource in any track, so a reinstall never brings back an uninstalled service |
| 21 | Intel Macs | A local workaround for StaticPHP's export-list bug. StaticPHP problems are recorded as issues in this repository; nothing is reported upstream until the owner decides |
| 22 | Pinning PHP build inputs | Pin only inputs that are not releases (built from a moving branch) and inputs PV's own fixes depend on. Everything else follows upstream's latest release; each build records what it used |
| 23 | Release address | `blob.pv.prvious.dev`, on the `pv-main` bucket |
| 24 | Stable promotion | The owner approves their own runs |
| 25 | Moving installs to the new address | The owner reinstalls both laptops; no bridge from the staging feed |
| 26 | Beta's storage key can write stable's channel files | Accepted: Cloudflare cannot scope a key to a folder, and once signing exists an overwrite can only stop stable updating, never install anything |

Signing (section 3.13) is not on this list because it is not a decision to make now: it is added once, right before anyone other than you installs PV.

**What the Intel decision depends on.** There is no Intel PHP build today because the pre-release StaticPHP failed to link FrankenPHP on Intel, and the build was parked until upstream fixed it (Checked, from the comment in the build workflow). Version 3.0.0 is now stable. One trial Intel build with it pinned shows whether that is resolved. If it still fails upstream, Intel PHP stays blocked for a reason outside PV.

---

## 7. What you should expect at the end

All estimates except where marked.

| Measure | Now | After |
|---|---|---|
| DESIGN.md | 2,066 lines (Checked) | 600 to 800 |
| Release tool | 20,097 lines (Checked) | about 10,700 |
| Release workflow files | about 2,070 lines | about 770 |
| Steps to rebuild one resource | 11 | 5 |
| Lint exceptions in the code | 349 (Checked) | about 4 |
| Largest source file | 10,128 lines (Checked) | under about 1,500 |
| Stale plan documents | about 32,000 lines (Checked) | 0 |
| Storage per full rebuild | 6 to 8 GB | roughly half, mostly from the MySQL fix |

Line counts are the smaller part of the result. What matters is that adding a platform no longer breaks installed copies, a release is one workflow and a click, the tests run the code that ships, and a new contributor can find things.

## 8. Where the reviewers disagreed, and how I resolved it

| Question | Positions | Resolution |
|---|---|---|
| Delete the per-project gateway path? | One investigator: yes. Codex: no | One planner with a scope. The investigator re-read the code and agreed |
| Replace the validation process wrapper? | Investigator: yes. Codex: keep its guarantees | Both right: the same guarantees already exist in a shorter form, so share it |
| Squash migrations and restore a backup on rollback? | Two investigators: yes. Codex and one investigator: no | No. Section 3.14 |
| Sign manifests? | Release investigator and Codex: before production. You: only what is needed now | Not yet. One key, before the first other person installs. The research showed waiting creates no trap |
| Remove the root helper? | One investigator: yes. Codex: only after trials. You: keep self-repair without prompts | It stays, with a simpler release |
| Remove the monitors? | One investigator: yes. Codex and I: no | Keep |
| Link a worktree before preparing it? | One investigator: yes. Codex: it breaks an earlier decision of yours | Keep the order; remove the hidden state |
| Delete a worktree's data when Git removes it? | One investigator: correct as is. Codex: make it explicit. You: a short window, configurable | Kept for 5 minutes by default, set with a command |
| `tracing` or a small in-house logger? | Rust reviewer: `tracing`. Codex: in-house | In-house now, with a clean route to `tracing` later |

## 9. What I could not verify

- Nobody listed the actual contents of the storage buckets. The "about 10 GB on staging" breakdown is inferred from build history.
- No build was run. The MySQL size after the change, and which StaticPHP workarounds can go, each need one trial build.
- Whether Caddy's own load can safely replace the separate validation step is unproven until the trial in section 3.4.
- Whether a new daemon safely takes over services started by an older one after a breaking change is unverified (section 3.10).
- Every size in section 4 is a reviewer's estimate.

## 10. Progress

Updated as steps land. A step is done when its pull request merges and its "How you know it worked" check holds.

| Step | Pull request | State |
|---|---|---|
| 0.2 | #529 | merged 2026-12-12 |
| 1.1 | #530 | merged 2026-12-12; CI green; Linux x86-64 96.9 MB, macOS arm64 95.1 MB (from 526 MB); start-and-query passed on both |
| 1.2 | #543 | merged 2026-12-12; Apple Silicon PHP 8.4 builds again (first since 1 September) |
| 1.3 | #552, #553 | merged 2026-12-12; four workarounds removed, local-source pre-linking kept; #553 fixes the Linux PHP 8.3/8.4 MongoDB exit crash and bumps PHP to `pv8` |
| 1.4 | #534 | merged 2026-12-12 |
| 1.5 | #532 | merged 2026-12-12 |
| 1.6 | #535 | merged 2026-12-12 |
| 1.7 | #531 | merged 2026-12-12 |
| 1.8 | #536 | merged 2026-12-12 |
| 1.9 | #539 | merged 2026-12-12 |
| 1.10 | #541 | merged 2026-12-12 |
| 1.11 | #538 | merged 2026-12-12 |
| 1.12 | #542 | merged 2026-12-12 |
| 1.13 | #537 | merged 2026-12-12 |
| 1.14 | #533 | merged 2026-12-12 |
| 1.15 | #540 | merged 2026-12-12; "green for a week" checkable only after merge |
| 2.1 | #546 | merged 2026-12-12 |
| 2.2 | #548 | merged 2026-12-12; manifest floor capped at 0.3.2, the first PV with per-artifact minimums |
| 2.3 | #550 | merged 2026-12-12 |
| 2.4–2.6 | — | designed; owner answers in (decisions 23 to 26); prerequisites merged; not started |
| 2.10 | #650, #651 | built, waiting for review, in three pull requests: the period and its commands, the data of unlinked projects, then missing folders |
| 2.11 | #547, #569 | merged; pgvector shipped through #569 (#544 closed as its duplicate); preload table kept until no rollback target reads it |
| 2.14 (PHP part) | #581, #582 | merged 2026-12-12 with the PHP stack; Intel PHP 8.3, 8.4 and 8.5 build and pass their smoke tests; non-release build inputs pinned. A full Intel build of every resource is still to do |
| 2.12 | #545, #549, #551 | merged 2026-12-12 |

Corrections found while carrying out the plan:

- Step 1.15: the "21 of 30 failed runs" figure is accurate, but in 19 of the 28 failures across the last 40 runs the real-program tests passed and only the optional privileged macOS release check failed. The remaining causes (two product bugs, two test bugs) were already fixed on main, and a manual run on 2026-12-08 passed all 12 tests. The step reduces to running it nightly on macOS ARM64 against the published manifest. Linux and Intel nightly runs wait until the manifest has a complete set for those platforms.

Deferred findings, recorded so the later step picks them up:

- Step 3.2: the app workflow's checked-in settings must include platforms to drop on purpose (`--drop-platform`, added in #534, has no workflow input yet).
- Step 3.8: the release instructions should say that a new default track must be published before it becomes the default, and that re-running a past publication differs from a fresh dispatch.
- Step 4.5: the shared file helpers should also sync the containing folder when a write creates a new folder.
- Step 4.15: Gateway repair deletes the old fragment folder before writing the new one; stage the new fragments and swap them in.
- Step 4.19: typed requests should reject a numeric `command` tag and an unregistered resource name in a reconcile scope.
- Steps 2.1 to 2.3: a Project without a pinned PHP track resolves its default from the cached manifest on every reconcile; when the manifest cannot provide a default, it should keep using the installed pair. (#545 now records the machine's PHP default at setup, which covers the shims.)
- After #538 and #548 both merge: `blocked_update_reason` must treat `ArtifactRequiresNewerPv` as a blocked track.
- Channels: with bucket locks, a duplicate upload returns 409 `ObjectLockedByBucketPolicy` before `If-None-Match` is evaluated, so the retry logic from #535 must read back and compare on 409 as it does on 412.
- Daemon: Mailpit, RustFS and Redis create or chmod data folders, and Redis rewrites its config, before the takeover check; move into deferred runtime preparation. If PV's `run/` records vanish while Redis runs, its port can be reassigned and a second Redis started.
- Follow-up to step 2.12 (owns the "never a duplicate" promise): when a stateful resource's saved port is occupied and PV has no record of the process using it, refuse to start that resource and report the conflict with the command that fixes it, instead of moving it to a new port.
- Step 5.5: CONTRIBUTING.md should say that integration-test crate roots carry `#![cfg(test)]` so the test exceptions in `clippy.toml` apply (#539).

Decisions made while carrying out the plan (also recorded as rows 19 to 25 in section 6, where AGENTS.md gives them precedence over DESIGN.md):

- A machine's default PHP track is recorded at setup and changes only with `pv php:use --global`; a newer manifest default applies to fresh machines (#545).
- `pv setup` adds a default service only if PV has never recorded that resource in any track (#545).
- Release channels use one long-lived release-bucket token; the controls are approval on stable promotion and bucket locks, as section 3.12 accepted. Per-publish temporary credentials were considered and rejected as a manual step on every release.

Findings from the StaticPHP trials (step 1.3):

- Intel macOS FrankenPHP still fails to link. Cause: StaticPHP 3.0.0 builds the export list from `nm` output with stderr mixed into stdout, splitting symbol names (upstream issue #1294; the open fix #1296 drops valid symbols). Step 2.14 waits on the owner's choice between a local `nm --quiet` wrapper and an upstream fix.
- Linux PHP 8.3/8.4 crashed at exit in the MongoDB extension because its static OpenSSL leaves a pthread destructor in a module PHP unloads (fixed in #553 with `-z nodelete`; PHP 8.5 is unaffected).
- 42 PHP build inputs still float (36 StaticPHP sources and a fallback, PECL extensions, two `main` branches, Go, xcaddy, Caddy and its plugins). Pinning them needs one PV-owned list of URLs and checksums plus a Go module for Caddy; owner decision pending.

Merge order, as GitHub stacks (2026-12-11, after about twenty PRs merged into main):

| Stack | Order | Why stacked |
|---|---|---|
| #576 | #543 → #552 → #553 → #581 → #582 | Each PHP build change builds on the one before; #581 adds Intel macOS PHP (StaticPHP export-list workaround, issue #579), #582 pins the inputs that are not releases and ships a build-inputs list in each archive. Merge all five before the next PHP publish |
| #577 | #542 → #549 | Both change the runtime stop path; #549 also reconciles with #555's Postgres shutdown sequence |
| #578 | #538 → #546 → #548 → #550 | All change the `pv update` planner; #538 moves the daemon protocol to v4 and answers Health across versions so 0.3.1 can self-update |

Every other open PR in this plan merges independently. Three pairs touch the same lines, and whichever merges second needs a small rebase: #538 and #541 (daemon request handling), #542 and stack #578 (one line in the resource installer), #537 and #545 (new tests at the end of the setup test file).

Decisions on 2026-12-11:

- Intel macOS: add a local workaround for StaticPHP's export-list bug now. Upstream reports are not posted; each StaticPHP problem is recorded as an issue in this repository, to decide later whether it is worth reporting upstream.
- PHP build inputs: pin only what is not a release or what PV's own fixes depend on (inputs built from a moving branch, such as libaom, libjxl, ext-yaml and xcaddy; and ext-mongodb, whose build variable the Linux crash fix uses). Everything else, including Go, Caddy and its plugins, PECL extensions and system libraries, follows upstream's latest release. Each build records the versions it resolved so a breakage can be traced and pinned in one line.
- Release address: `blob.pv.prvious.dev` replaces `artifacts.pv.prvious.dev` as the permanent download address. It is a custom domain attached to the release bucket, not a rename. Done: it is attached to the empty `pv-main` bucket (which also still has `artifacts.pv.prvious.dev`), with a valid certificate. No bucket has locks or cache rules yet; those come with the channel work.
- Stable promotion: the owner approves their own promotion runs.
- Moving installs to the new address: the owner reinstalls both laptops with the install script once channels land. There is no bridge from the staging feed, so the staging-compatibility work in the channel design (step 6 of the channel PR sequence) is dropped.
