# Fleet: run a command on many machines

Open **w3bs.org/fleet**, type a shell command in **Run a command**, tick the machines (or
**All machines with the Run commands permission**) and press **Run**. Each machine runs it with
`/bin/sh -c` and the page shows its exit code, stdout and stderr as results come in. The same
works from a terminal with `w3bs fleet run "CMD" --on all`.

## Three yeses

A machine runs a command only when all three agree:

1. **The machine opted in locally.** Someone on the machine ran `w3bs fleet allow-exec on`
   (or joined with `w3bs fleet join <token> --allow-exec`). The setting lives in the agent's
   `fleet.json`, and the agent checks it on every command. Without it the agent refuses, so a
   web account alone cannot run code on a machine that never agreed. `w3bs fleet allow-exec
off` stops it at once (the agent rereads the file on every report).
2. **You granted the machine's Run commands permission** on w3bs.org/fleet (Permissions on the
   machine's card). It is off by default, separate from every other permission, and can only be
   turned on once the machine reports its local opt-in. Joining with "Grant report, package
   update and desktop restart" does not include it.
3. **You asked.** Only the fleet's owner, signed in on w3bs.org or with `w3bs login`, can start a
   run. Third-party "Sign in with W3BS" apps cannot.

The permission is checked when the run is made and again when the agent picks the command up,
so turning it off stops commands already queued.

## What runs, and as whom

- `/bin/sh -c "<command>"` in the agent user's home directory, as **the agent's own user**.
  Nothing adds `sudo` or changes user. If the agent was installed as root (a system service),
  commands run as root; the machine card shows the agent user.
- Up to 600 seconds per command (60 by default). On timeout the whole process group is killed.
- The last 64 KB of stdout and of stderr are kept per machine.
- A command not picked up within 15 minutes (the machine is offline) is dropped, never run late.
- Commands up to 4096 bytes; up to 10 runs a minute per account; up to 5 queued actions per
  machine.

## Skipped machines

A run reports every target. Machines that cannot take part are listed as **skipped** with the
reason: the Run commands permission is off, the machine has not opted in locally (or runs a
w3bs older than 0.1.24), it already has 5 actions waiting, or the id is not in your fleet.

## Audit

Every run is stored with who started it, when, from where (`web` or `cli`), the exact command,
the targets asked for, and each machine's result. The newest 100 runs keep their output; older
ones keep the audit line without output. See them under **Recent runs** on the page, with
`w3bs fleet runs`, or `GET /api/fleet/runs`.

## Command line

```sh
# on each machine that may run commands (w3bs 0.1.24 or later)
w3bs update --yes                      # if it runs an older w3bs
w3bs fleet allow-exec on

# from anywhere, after `w3bs login`
w3bs fleet run "uptime" --on all
w3bs fleet run "df -h /" --on web1,db1 --timeout 30
w3bs fleet run "apt list --upgradable" --on all --no-wait
w3bs fleet runs                        # recent runs
w3bs fleet runs r_abc123               # one run's output per machine
```

`w3bs fleet run --on` waits for the results and exits 1 unless every targeted machine ran the
command and it exited 0. `--json` prints the run as JSON.

## API

All owner only (a w3bs.org session or a `w3bs login` bearer token).

| Call                                                                                | What                                                                                                                      |
| ----------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| `POST /api/fleet/runs {command, machineIds: [ids] \| "all", timeoutSec?}`           | Make a run. Returns `{id, queued, skipped, results: [{machine_id, machine_name, status: queued\|skipped, code, reason}]}` |
| `GET /api/fleet/runs?limit=20`                                                      | Recent runs with per-machine status and exit codes (no output)                                                            |
| `GET /api/fleet/runs/<id>`                                                          | One run: `finished`, `counts`, and per machine `status`, `exit_code`, `stdout`, `stderr`, `reason`                        |
| `POST /api/fleet/machines/<id>/actions {action: "exec", command, timeoutSec?}`      | One machine; returns `{id, run_id}` or 409 with the reason                                                                |
| `PATCH /api/fleet/machines/<id>/permissions {permission: "terminal.exec", enabled}` | Grant or revoke Run commands                                                                                              |

Result statuses: `queued`, `running`, `done` (exit 0), `failed` (non-zero exit, timeout, refused
by the agent, or dropped) and `skipped`.
