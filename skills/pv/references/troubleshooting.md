# Troubleshooting PV

Start with the two health reports. Both are read-only:

```sh
pv status --json   # daemon, integrations, services, Projects, and recorded errors
pv doctor --json   # deeper checks and repair hints
```

Then narrow it down:

```sh
pv jobs --json                                   # recent daemon work, including hook runs and their errors
pv logs                                          # daemon and service manager logs
pv logs --worker 8.4                             # PHP 8.4 worker without extra extensions
pv logs --resource postgres --track 18           # one service track
pv logs --gateway                                # HTTPS routing
```

Pass relevant repair hints from `pv doctor` to the developer. Leave setup and uninstall to the developer.

## Inside an agent sandbox

- `pv list`, `pv project:env`, `pv open` and the PHP and Composer shims can read an existing, migrated `pv.db` with `~/.pv` read-only. They also need readable `pv.db-wal` and `pv.db-shm` sidecar files and the existing readable `~/.pv-runtime-lifecycle.lock`. `pv open` also needs permission to open a browser. If PV says it must create or update state and cannot write there, ask the developer to run `pv list` once outside the sandbox, then retry.
- If either shim hits a write error while preparing PHP configuration, ask the developer to run `~/.pv/bin/php -v` from the same Project with write access to `~/.pv`. This prepares the PHP configuration both shims use. Retry the original command inside the sandbox.
- `pv jobs` and `pv logs` read local records and logs without connecting to the daemon. `pv status` and `pv doctor` probe the socket and can still report when the OS denies the connection. `pv status --json` shows `daemon.socket: "denied"` and normally `daemon.state: "unknown"`. `pv doctor` reports a daemon-socket warning that names the sandbox and suggests running outside it or allowing the socket. The denied probe alone does not make either report fail.
- Backing-service list commands such as `pv postgres:list --json` open state read-write. Use `pv status --json` for service status in a read-only sandbox. Leave state-changing commands such as `pv link` and `pv php:use` to a session with write access and access to the daemon socket.

## Symptoms

| You see | Likely cause | What to do |
| --- | --- | --- |
| `php -v` shows an unexpected version | The shell may be using another PHP, or the Project's desired track may differ from the config the shim reads. | Check `command -v php` and run `~/.pv/bin/php -v` from the linked Project. `pv list --json` shows the recorded selection, which can also be `default` or `none`. |
| `PHP track 8.4 is not installed.` | The selected PHP track is missing. | For a recent config edit, check `pv jobs --json` for reconciliation. The shim's error also suggests `pv php:install 8.4` for the developer. |
| `pv status` shows the daemon `down` | PV has a current daemon registration and the socket is missing or unhealthy. | Run `pv doctor` and pass its daemon restart hint to the developer. |
| The site's TLS handshake fails | The hostname may be wrong, or PV may have no active route or certificate for it yet. | Look up the hostname with `pv list --json`, then check `pv status --json` and `pv logs --gateway`. |
| Connection refused on the database port | The service track may still be starting, stopped or failed. | Verify the port and track, then check its observed `status` with `pv postgres:list --json` (or `mysql`, `redis`, …). A refusal can occur before `pv status --json` has a recorded failure. |
| The env file is missing expected values | The config may be invalid or pending, or rendering may have failed or warned. | Check `env_file`, `status`, `env` and any details in `pv list --json`, and look for recent failures in `pv status --json` or `pv jobs --json`. |
| A worktree's migrations or assets are missing | Its setup hooks failed, were skipped as unapproved, or are still running | Check its `hooks` entry in `pv jobs --json` and follow the [worktree readiness checks](worktrees.md#wait-until-it-is-ready). |
| A `pv` command says the directory is not inside a linked Project | You're outside every linked Project, or in a worktree PV hasn't linked yet | Check `pv list --json`, or pass the Project's hostname or slug where the command accepts one. |
