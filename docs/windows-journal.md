# Windows port journal

The [support plan](windows-support.md) records the intended behavior. This journal
keeps the experiments and wrong turns that might change how we build it.

## 2026-12-20

### A failed write had already changed the file

An isolated run of the existing Rust writer returned access denied, but reading
the destination gave us the new contents. The write and rename had succeeded.
The error came from opening the parent directory to flush it. A caller that
retried on every error could now apply an update twice.

We moved the Windows durability request into the rename. Holding a reader
that denied deletion gave us the other half of the experiment. The replacement
failed, the old bytes survived, and releasing the reader let the next attempt
succeed. This checks visibility and cleanup. Power loss during publication is
still untested.

### A sandbox, a standard account and an elevated CI runner

The restricted development sandbox denied a permission change. The same test
passed with the developer's normal token. The hosted Windows runner then
failed an ownership check on files it had just created. An elevated token can
have a group as its default owner. Accepting that group on every file would
let one account mistake another account's state for its own.

The useful distinction was between objects PV creates and objects other
programs create inside a private directory. We can supply the account and
permissions at creation for the first group. This also closes the window in
which another account could have opened a temporary file before we restricted
it. For SQLite's files, a group owner alone proves nothing. Check the inherited
access list against the individual account.

The second CI run got past SQLite and failed on a lifecycle lock. That lock
lives beside the PV directory so it survives uninstall. It never inherits the
directory's permissions. Keep that location in the two-account setup and
uninstall experiments.

### The wrong handle passed the monitor check

A separate reader could open the same reservation file while a monitor held
it. Both handles gave the same file identity, and a third open reported a
sharing violation. Neither observation proved that the reader would keep the
reservation alive. We now also require write access on the inherited handle.
Test the eventual handoff with an actual monitor dying while another process
retains an unrelated reader.

### Junctions behaved differently during repair

Repeated forward and backward switches passed. Removing a damaged release
and installing it again failed. Deleting the junction's reparse data had left
an ordinary directory named `current`. Removing the junction entry itself
fixed the repair. A second experiment kept an old executable open and showed
why retiring a release must be independent of activating the next one.

A useful follow-up is to run a real worker from A while installing B and C.
Check that A can still load a DLL on demand. A partially pruned directory
could leave the process alive but unusable.

### Downloading an archive pulled in the whole host

A build of the resource installer reached Unix daemon registration, signal
handling and DNS. Its only dependency on those platform modules was indirect.
It needed the shared clock. Moving that clock out unchanged let us test
archive selection, installation and repair before a Windows service existed.
Keep the same fake clock for the downloader and daemon so advancing a deadline
in one component remains visible to the other.

### A skipped hook can disappear on the next edit

Filtering hooks while parsing looked attractive until we traced a PHP version
change. That command serializes the whole Project configuration. Filtering
during parsing would silently delete a teammate's commands for a different
OS. We keep the complete configuration and filter when selecting commands
for approval and execution. The round-trip case where every command is
skipped is the one most likely to catch this regression.

### A shell can exit before its child releases a file

A real PowerShell process started a second PowerShell process, waited for it
to open a file exclusively and exited. Waiting for the whole job at that
point would have stalled the hook. Observing the leader first let PV stop the
remaining job. Even after the job reported no active processes, an immediate
delete could still get a sharing violation. A bounded retry observed release
of the file. Keep process exit, job completion and file availability separate
when testing updates.

The same run hit access denied before the first hook command. The log handle
was append-only, so truncating through it was invalid. This made the whole
hook look like a command failure. We changed the order so a fresh private
log exists before it is opened for appends. A future cleanup could give
log creation and log continuation distinct operations across both platforms.

### A pipe name can outlive the listener

The first local test failed two different ways. Reading the pipe's security
descriptor as a file returned invalid input. Querying the connected handle
as a kernel object let the client distinguish a private listener from a
lookalike created with default permissions. Keep that check before sending
the first command. A predictable name alone proves nothing about its owner.

In a second run, immediately reclaiming the name after both clients and
the listener dropped returned access denied. A bounded retry succeeded.
This matters for daemon replacement. Exercise fast stop and start in the
installed app before deciding whether startup needs its own retry. Never
work around this by joining an existing listener. The local tests cover
one account. Repeat the impersonation and access checks with a second
unprivileged account on a shared machine.

### Shared shell capture caught a second implementation drifting

The first PowerShell capture stopped reading stdout once it found the
environment and discarded stderr. A profile that writes enough output at
exit could then block waiting for PV, while PV waited for the shell. Unix
already handled both that case and the reverse one, a background child
keeping the pipe open after the shell exits. We moved that coordination
into the shared runner. Keep shell-specific work limited to starting the
interpreter and parsing its response when adding another shell.

### Two Windows failures with misleading errors

The daemon and CLI can use different capitalization for the very same
profile. Hashing that text produced two independent listeners. Connecting
through an uppercase spelling of the run directory now exercises the same
listener. Use the directory identity when the question is whether two
paths name the same state. Lowercasing a path can also merge distinct
directories on a case-sensitive volume.

A deleted daemon log can appear inaccessible as long as PV itself holds
the last handle. Retrying the lookup with that handle cached would leave
the log stuck. Reopening after releasing it also distinguishes a pending
delete from an actual permission failure.

### An open process handle is weak evidence

We kept a handle to a real PowerShell child after it exited. Windows could
still retain the process object during this interval. Checking its signaled
state let PV distinguish a completed child from a live process without
relying on a particular exit code. Checking creation time and the executable
through one handle also avoids combining information from two generations
of the same PID.

This experiment only covers a single process. It does not establish that
the last database writer has exited. Keep the monitor crash experiment
separate, especially for launchers whose server has a different PID.

### Caddy and PV need different local transports

The private pipe work prompted a check of whether we needed to change
Caddy's admin interface too. A native Winsock client exchanged bytes with
a filesystem socket under a directory owned by the user. A space and a
non-ASCII character in the path both worked. This lets us retain the same
HTTP request and response handling. It leaves a length limit measured in
UTF-8 bytes. Include a long Windows profile name in installer testing.

The earlier Caddy reload experiment saw a disconnect on the first admin
read after a successful load. We now check admin readiness again on
Windows. To decide whether that check should be shared, measure failed
requests during reload on all three platforms with the packaged binaries.
Keep an unknown load result separate from a failed readiness check. Only
the latter can safely be retried as a read.

### The Windows startup gate has a smaller job than the Unix gate

The Windows test launched PowerShell suspended and recorded the kernel's
creation time. Dropping the job before granting permission left no marker.
Resuming the second child let it write the marker with the same PID. The
monitor can therefore publish the runtime directly, without a second PV
process to stand in for it.

There is one gap relative to the design. The process library creates a
suspended child, assigns the job, then gives PV control. Death of the
monitor between creation and assignment could strand a suspended child.
It cannot execute Project code in that interval. Test abrupt death inside
the spawn call and investigate creation-time job assignment upstream.

The more serious open problem is proof of cleanup after a crash. For now,
if the monitor disappears after publication and before releasing its
record, same-boot recovery refuses to discard that record. This can block
even a stateless service. The next experiment should kill a real monitor
with a launcher and a separate server, then look for a durable completion
signal that survives both monitor and daemon loss without keeping a second
job handle open. A broken pipe and the launcher's exit status are insufficient.

### DNS setup depends on the daemon

The Unix order of operations does not transfer. On Windows a DNS rule names
an address, and the daemon can only choose one after it has bound both
transports. A successful UDP bind alone tells us nothing about TCP on that
address. Let the daemon choose first. A second allocator in setup could
publish a different answer.

The temporary-home run resolved the same Project over UDP and TCP. That
exercises neither the policy engine nor the resolver selected by a VPN.
The installing account could read both local and effective NRPT policy on
this machine, so diagnostics can still report conflicts with a dead helper.
Both lists were empty. Try a managed machine with a conflicting policy
before drawing conclusions about repair.

### Keep elevation out of routine diagnostics

Reading machine roots and identifying the calling account worked without
installing a service. Malformed certificate data and out-of-range resolver
addresses failed before any privileged operation. The missing experiment
is an installation approved by a different administrator, followed by a
second user's attempt to use or replace the service. A test with the same
account on both sides of the elevation prompt would miss an ownership bug.

### The first CLI run produced misleading diagnostics

The build succeeded, but an empty profile reported an unreadable sign-in
task and access denied for DNS. Repeating the same commands under the
ordinary desktop token showed both as missing, as expected. Reproduce
policy failures outside the restricted build token before recommending
elevation. Keep the restricted run too. Its Task Scheduler error included
raw PowerShell XML, which makes genuine failures hard to diagnose.

### Failures that happy-path smoke tests would miss

The resolver survived a malformed 4 KiB UDP packet and then served a valid
request over both transports. The original 512-byte receive buffer would
have treated truncation as fatal on Winsock. Also try a sender that closes
before the reply arrives. A delayed ICMP error can surface on the next read.

An active MySQL connection by itself is weak evidence of a graceful stop.
The driver's default prepared-statement protocol can reject the shutdown
command. Require evidence from the MySQL log and a clean reopen in the
database trial. A subsequent forced job cleanup can mask this failure.

### Launcher size is an open tradeoff

For the first runnable build, each launcher gets its own copy of PV so
that each file can keep the same private-file checks as the app. The debug
build was about 44 MiB per copy. Measure a stripped release before deciding
whether to ship a tiny separate forwarding executable. Hard links would
require revisiting the private-file and replacement checks.

### Shell discovery and user boundaries

Both PowerShell editions on the development machine reported profiles
under redirected Documents folders. Guessing a path under the user's
home would have edited files neither shell loaded. Git for Windows was
installed too, but asking Windows for the first bash.exe found the WSL
launcher. Keep discovery tied to the selected shell distribution.

The three shells kept PV first after two consecutive activations with a
space and an accented character in the temporary profile. This isolates
session precedence. A separate trial still needs to start new terminals
after a persistent user PATH change and check a restrictive execution policy.

An access-control decision also affected the elevation flow. A different
administrator cannot be assumed to read an owner-only helper candidate.
The ordinary account transferred the built helper over a single-use pipe
and a second process verified the digest. A deliberately mismatched result
failed. These processes used the same account. Repeat with separate tokens
and an interrupted transfer before relying on this during an upgrade.

### The extracted directory was expendable

With a modified helper, setup rejected the bundle before there was an
active junction. A fresh extraction then installed twice into a profile
with spaces and an accented character. Renaming the extraction directory
out of the way still left a working CLI. The generated installer also ran
in Windows PowerShell 5.1 using the local ZIP as its download.

That establishes the handoff to the installed CLI. It does not establish
publisher identity. A checksum beside an executable in the same archive
can detect damage but cannot authenticate its source. Verify the outer
download independently before running the extracted program.

### A successful command could still leave an unusable database

The first native PostgreSQL cluster failed before there was a server to
monitor. Windows rejected the Unix locale name. Selecting PostgreSQL's
built-in UTF-8 collation worked on 17 and 18. Both loaded locally compiled
pgvector and evaluated a vector after restart. Compare sorting of non-ASCII
project data before promising identical ordering across hosts.

The MySQL converter was more misleading. On all three Windows builds it
returned success and emitted 169 bytes of truncations after skipping every
zone file. A city-to-city conversion after restart is a better check than
the exit status or a nonempty script. Oracle's preconverted data also
removes the dependency on an OS zoneinfo directory.

Starting the servers directly under PV's monitors isolated shutdown from
provisioning. It exposed a blind spot in what that experiment can prove.
The initializer runs before the monitor owns anything, and the first
cluster files can predate success. Test a daemon crash during initialization
separately from a monitor crash during writes. A same-boot refusal is costly
for an interrupted first install. Investigate a kernel lifetime guarantee
for the whole initializer tree before relaxing it.

### How a working upstream worker missed every supported PHP track

The tagged FrankenPHP Windows ZIP ran, but reported PHP 8.6.0. The tag
identifies the server. Its release job selects the newest PHP build at the
time the job runs. Pinning only the server would silently change the PHP
version seen in the browser.

The first link against PHP 8.5 stopped on a duplicate thread-local cache.
The older embedding libraries already provide that symbol. On 8.3 a second
failure looked like missing Zend exports. The symbols were present, with
the vectorcall suffix. Using the calling convention in the 8.4 headers and
including the missing intrinsic declaration fixed 8.3. Avoid suppressing
linker errors here. A successful link with the wrong ABI could still crash
on a request.

All three builds returned the matching PHP version and FrankenPHP SAPI over
loopback HTTP from a directory named with spaces and an accent. On the next
SDK update, try dropping the two header edits first. Revisit the cache change
when 8.6 enters the matrix. Keep a request in this check because the worker's
version banner is set during linking.

### A read-only question that asked for too much access

Running PHP with a generated but untrusted CA as an ordinary user exposed
an access-denied failure. The certificate library's convenience opener
requested more access than a trust lookup needs. Opening only existing
machine stores read-only fixed the same experiment without elevation.

All three installed PHP versions loaded the database drivers, cURL, OpenSSL,
OPcache and the other probed modules. A project-specific CA file in conf.d
won over PV's default. A generated CA on disk was absent from the managed
bundle. The reciprocal test still matters on a disposable host. Trust the
root, issue a request through a long-lived worker, remove trust and try a
fresh connection from the same worker. Connection reuse can hide a stale
bundle.

### The default version hid a broken project lookup

Linking a single PHP 8.5 project looked correct. The same test with an 8.3
project beside it returned 8.5 on the command line. A canonical Windows
path carried a verbatim prefix that the process working directory lacked.
The fallback to the global default had made the first result a false
positive. Keep a project that differs from the default in acceptance runs.

There was a second trap in the same experiment. The first HTTPS request
failed with connection refused, independently with Windows curl and PHP
cURL. The timestamps showed that the link command had returned while the
daemon was still initializing databases. Waiting for the project's job
made the site check reliable. An explicit way for automation to wait for
the submitted job would also help outside Windows.

With the home under a directory containing spaces, all three CLI and HTTPS
pairs matched. The request pinned the temporary CA and resolved the hostname
directly to loopback. That isolates the app path from the separate machine
integration question.

RustFS stopped with 0xC000013A under the real monitor. Mailpit stopped with
zero. A released Job Object proves the old processes are gone, but gives no
evidence that RustFS flushed in-flight writes. Explore an isolated console
and Ctrl+C before treating the two shutdown paths as equivalent.

An isolated daemon also failed before the recovery experiment began. The
machine had different excluded TCP and UDP ranges. Ten attempts could land
inside one excluded block when UDP picked the port first. Keep the isolated
test independent of adjacent port availability. This observation says
nothing about the availability of production port 53.

After the daemon shut down, both live database monitors still answered.
Starting a new daemon and reconciling all three projects left both monitor
and runtime PIDs unchanged. This was an orderly daemon restart. Killing the
monitor itself remains a separate failure with a different safety contract.

### Trust has three separate lifetimes

The first experiment checked a new client after replacing a PEM. Review
exposed two blind spots. A simultaneous PHP startup can publish an earlier
trust decision after removal. And a worker can cache parsed certificates
even when its next connection reads from a new socket. A stable file name
alone does not bound either lifetime.

We repeated the isolated three-project run and saw all three workers
replaced through the daemon. That establishes eviction of process-local
state, without opening the machine store for writes. It leaves a cost to
revisit. An explicit untrust also restarts live tracks on a retry, since
the previous command may have removed the root and failed before restarting
every worker. A future worker configuration identity could include the trust
generation if repeated restarts become disruptive.

One more implicit input surfaced in review. The last uninstall subprocess
inherits the directory where the user typed the command. A cleanup library
that resolves a system executable by name can therefore execute project
code. Audit this assumption at process boundaries, including dependencies.

### The ZIP hides the cost of launchers

The first optimized app was 27,878,912 bytes. Including the helper, the
download compressed to about 12 MiB. The two installed copies for PHP and
Composer still add about 53 MiB per retained release. Before introducing
a separate launcher binary, measure this again after several upgrades with
workers holding an old release open. That is where extra copies could turn
into a recurring cost.

The installer and updater consume different shapes of the same build.
Packaging the ZIP independently would make it possible to reinstall the
same version and get different bytes. A rehearsal of the release tooling
produced matching app and helper hashes and sizes in both sets of metadata.
The next useful check is a two-version upgrade with rollback while an older
worker still runs. It needs a second candidate and an isolated update feed.

### Composer can see a different CA than PHP

A standalone PHP probe read the team's cURL setting correctly, but Composer
discovers OpenSSL settings. Simply removing our environment override can
still lose the team's CA. The useful simplification came from running the
pinned Composer PHAR itself. PHP expands INI references on the command line
after reading the track's configuration. It can pass the final cURL value
to Composer without PV parsing quoted paths or launching PHP twice.

An offline Composer callback verified the default on 8.5, a cURL-only
override on 8.4 and an explicit OpenSSL file on 8.3. The callback runs in
Composer's PHP process. Executing a second PHP command from a Composer
script would have missed settings unique to the parent.

### What the next daemon cannot see after monitor loss

We repeated the crash experiment with PV's own monitor and native binaries
for MySQL 8.0, 8.4 and 9.7 and PostgreSQL 17 and 18. Each cluster first
survived two normal shutdowns. On the third start, we checked the persisted
data and terminated only the identified monitor. For PostgreSQL we left a
client connected and recorded the identity of its backend as well.

Every observed server and both observed backends exited. Each listening
port could be rebound. The production recovery path still refused to reuse
the record or authorize pruning on this boot. That difference matters. The
test was present before the crash and chose which processes to watch. A
replacement daemon cannot reconstruct the complete set of writers from a
free port or a dead server PID.

The next design question is whether Windows can leave a reliable indication
that the whole job drained, without keeping it alive. The cost of getting
this wrong is highest for databases. Look separately at whether stateless
workers need the same refusal. None of these runs killed an initializer or
measured durability of an in-flight transaction.

One MySQL run exposed another timing boundary. We could no longer find
the original process, but the first attempt to bind its port failed with
Winsock error 10048. Measure both observations within the shutdown budget.
Neither says whether another process can still write to the cluster.

### Bringing the stack back onto main

The startup changes in [#609](https://github.com/prvious/pv/pull/609)
made a second Windows path for launching SQL initializers unnecessary.
The remaining difference is what happens if PV disappears halfway through.
Async cancellation alone cannot tell the next daemon whether an initializer
is still writing. Keep that question separate from how we schedule starts.

The verified shutdown in [#622](https://github.com/prvious/pv/pull/622)
looked Unix-specific until we tested Winsock's `SIO_AF_UNIX_GETPEERPID`.
It returned the correct process ID and reported zero bytes written. Checking
the byte count would silently send every stop down the fallback path. We
checked the identity against a real Caddy instance after restarting the
daemon and observed exit code zero and complete monitor cleanup.

### What the hosted runner established

The [first disposable machine run](https://github.com/prvious/pv/actions/runs/50645169735/job/156274033824)
resolved fresh .test names through Windows across a daemon restart. We also
removed trust, restored it, then let uninstall remove it. This caught a gap
in our local experiments, which used isolated DNS ports and an explicit CA.

The runner already had elevation and we installed the helper separately
from the resource downloads. A standard account entering a different
administrator's credentials, a real sign-out and a fresh setup against
published resources still need their own runs.

### A matching address can still be unusable

We tried five combinations of local and effective DNS policy in memory.
The same loopback address can be present in both views even when one
requires DNSSEC validation. Treating that as a port or startup problem
would send the user through a repair loop. Surface the policy conflict
and leave the administrator's setting alone.

The same distinction applies to certificate trust. A successful write to
Root can coexist with an explicit entry in Disallowed. Checking in the CLI
alone leaves a window while the request waits for the service. We added
a hosted probe that skips the CLI preflight and checks both stores.

### The interpreter knew more than the wrapper

Windows PowerShell reported success after invoking a block whose last
native command exited 23. Reading only the native exit code had the
opposite problem when the hook had handled that failure and moved on.
We tried both cases alongside a hook with named begin and end blocks.
Appending a status check to the latter changed a valid program into a
syntax error. Keep these examples together when revisiting the wrapper.

PHP produced a similar surprise on all three tracks. A fallback expression
in the INI worked when the OpenSSL setting was absent and returned an empty
string when it was explicitly empty. We also made the OpenSSL and cURL paths
disagree. That exposed a missed first directive after a UTF-8 byte order
mark which had been invisible when both paths named the same CA. If this
grows into a general INI parser, revisit whether Composer itself can select
the fallback after PHP has resolved the settings.

### A successful install followed by access denied

On a hosted runner, two installations succeeded and the immediate rename
of the extraction directory failed. The log did not identify the process
holding it open. Locally we held the downloaded ZIP open for 2.4 seconds.
The installer recovered, the temporary download disappeared and the installed
CLI remained. A permanent cleanup failure should leave a path to inspect
without obscuring whether setup succeeded.

### The gap between two passing HTTPS tests

The isolated Project used a pinned CA and a resolver override. The machine
probe used actual DNS and trust but never reached PHP. Both could pass if
Windows rejected the certificate served by Caddy. The candidate workflow
now makes the system client and managed PHP request the same Project via
the default resolver and trust settings. Record the result on each Server
edition when the candidate build runs. This still leaves browser policy
and alternate-account elevation to check interactively.
