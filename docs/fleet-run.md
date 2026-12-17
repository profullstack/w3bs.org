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

## Live output (w3bs 0.1.26)

Agents on w3bs 0.1.26 or later start a queued command within about a second (they long-poll
`GET /api/fleet/wait` between reports) and stream stdout and stderr while it runs.

- **Follow a run**: `GET /api/fleet/runs/<id>/stream` (owner: browser session or `w3bs login`
  bearer) is a `text/event-stream`:
  - `run`: the run as stored (command, targets, skipped machines with the reason);
  - `output`: `{machine_id, machine, stream: "stdout"|"stderr", data, seq}` per chunk;
  - `exit`: `{machine_id, machine, status, exit_code, reason, duration_ms}` per machine;
  - `done`: every machine has finished; the stream closes. `: ping` comments every 15 s.
  A viewer that joins late gets the buffered output first (the newest 512 KB per machine, in
  memory only, kept ten minutes after the run ends). The audit record stays as before: the
  last 64 KB of stdout and stderr, exit code, who, when, where.
- **Cancel**: `POST /api/fleet/runs/<id>/cancel`. Queued commands are dropped at once;
  running ones are killed (the whole process group) by the agent on its next output post,
  within about a second, and reported as failed with "cancelled by the owner".
- **CLI**: `w3bs fleet run "make test" --on web1,web2 --follow` (or `-f`) prints each line as
  it arrives, prefixed with the machine name when there are several; Ctrl-C cancels the run
  and keeps following until the machines report back (Ctrl-C again to stop following).
  `w3bs fleet runs <id> --follow` follows a run started elsewhere.
- **Page**: the Run a command panel on /fleet shows each machine's output live, with Cancel.

The agent posts output to `POST /api/fleet/actions/<id>/output` with its machine key
(`{chunks: [{stream, data}]}`, answered with `{cancel}`); live output per action stops at 8 MB.

## Clean a disk (DiskPush)

`w3bs fleet clean <machine>` and the Clean a disk panel on /fleet run the
[DiskPush](https://diskpush.com) cleaner on a machine as a run, streamed and audited like any
other:

1. **Report** (`diskpush clean report --json`, read-only): what fills the disk, and every
   item it found with its safety class and reason: `safe` (download caches, rotated logs,
   old unused images, stale partial files), `safe-if-idle` (build output) or `human`
   (databases, backups, volumes, stopped containers: only ever listed, with a command to do
   it by hand). The agent installs diskpush with `w3bs install diskpush.com/diskpush` first
   when it is missing.
2. **Free safe items** (`w3bs fleet clean <machine> --apply`): runs
   `diskpush clean run --apply --ids <ids>` with exactly the items the latest report (at most
   an hour old) marked `safe` and eligible. DiskPush re-checks every guard on the machine
   before deleting anything. The page shows the bytes freed.

Or in one step, **Clean disk** (`w3bs fleet clean <machine> --run`, the Clean disk button on
each machine card and in the panel): runs `diskpush clean run --apply --json`, which finds and
frees every eligible item DiskPush finds right now, with the same guards: `safe` items, and
`safe-if-idle` build output that has been idle past DiskPush's idle window (3 days by
default). `human` items are never removed. This is DiskPush's own default, so it can free
more than **Free safe items**, which takes only `safe` ones. No report first, so no ids
travel. Needs the
agent on w3bs 0.1.29 or later (it reports `clean_run`); older agents are refused with a
pointer to update.

**Attached volumes.** With diskpush 0.19 or later the cleaner also works on every attached
volume (the same disks the machine card lists: a real filesystem on a block device other
than the root device, 10 GiB or more), with the same item classes and guards. On a volume,
c0mpute data, Docker and database data, archives, deployed sites, downloads and `.config`
trees are off limits whatever they hold, and nothing is reached through a symbolic link or
across filesystems. Each report item says which volume it is on, and a clean says what it
freed on the root filesystem and on each attached volume, with the free space of each before
and after (on /fleet and in `w3bs fleet clean`; needs w3bs 0.1.31 to show it).

It needs the machine's **Clean the disk** permission on /fleet (off by default) and the
machine's local opt-in for remote tasks, `w3bs fleet allow-exec on`, on w3bs 0.1.26 or later.

API: `GET /api/fleet/machines/<id>/clean` (disk, latest report, latest clean),
`POST /api/fleet/machines/<id>/clean {mode: "report"|"apply"|"run"}` (returns the run; follow
it with the stream above).
