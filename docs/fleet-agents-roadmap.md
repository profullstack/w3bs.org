# Fleet Agents roadmap

Phase 1 (shipped, see [fleet-agents.md](fleet-agents.md)): `w3bs fleet run` with prompt
detection, Claude Code hooks, the agents dashboard as an installable PWA with live terminal,
Web Push with answer buttons, the MCP server (ask_human, notify, list_sessions), per-device
keys, expiring share links, rate limits, Free and Pro plans on CoinPay.

Each later phase ships the same surfaces the house stack asks for: CLI (`w3bs fleet ...`), the
page on w3bs.org/fleet/agents, the HTTP API and MCP tools. Anything that needs a model runs on
c0mpute first through `@profullstack/ai-providers`, with OpenAI or Claude as the fallback when
c0mpute fails or is slow, and a short c0mpute timeout so the fallback still helps a waiting
user. Every phase starts deny-by-default on the machine (a local opt-in like
`w3bs fleet allow-exec`) and is checked against the Fleet permissions on the server.

## Phase 2: review from the phone

- **Diffs.** `w3bs fleet run` (and the Stop hook) uploads `git diff --stat` and the per-file
  diff of the session's work tree on finish, on request from the page, capped (1 MB) and kept
  with the session's history window. Page: file list, unified diff with syntax colour,
  mobile-friendly.
- **Line comments.** Comment on a diff line from the phone; comments go back to the agent as
  its next message (pty input for `fleet run`, MCP `get_review_comments` for MCP agents,
  `UserPromptSubmit`-style injection where Claude Code allows it).
- **Commit and push.** Buttons for commit (message suggested by c0mpute, editable), push and
  open a PR (`gh` on the machine). Runs on the computer under a new permission
  `git.write` plus a local opt-in `w3bs fleet allow-git on`.
- Pro: diffs and comments; Free: file counts only (as today).

## Phase 3: the computer's localhost on the phone

- `w3bs fleet expose 3000` opens an outbound tunnel (the same relay pattern as screens) so
  `https://<session>.agents.w3bs.org` (or `/fleet/agents/<id>/port/3000`) shows the dev
  server, owner-only by cookie, expiring.
- WebSocket and HMR pass-through; size and bandwidth caps per plan.

## Phase 4: files both ways

- Phone to computer: upload a screenshot, a log or a spec into the session's working
  directory (`files.write`, local opt-in), then tell the agent where it is.
- Computer to phone: `w3bs fleet send <file>` and an MCP `send_file` tool; files expire with
  the session. Size caps per plan; content scanned with ThreatCrush.

## Phase 5: plain English to a command

- A text box on the session page and `w3bs fleet ask "free up disk space on this box"`:
  c0mpute writes the command (OpenAI/Claude fallback), the page shows it, nothing runs until
  you tap Run, and it runs as a Fleet Run command (`terminal.exec` rules and audit log).

## Phase 6: races

- `w3bs fleet race "fix the flaky test" --agents claude,codex,gemini` creates one git
  worktree per agent, runs each under `fleet run`, and when they finish compares: files
  changed, tests (`--test "npm test"` run in each worktree), wall time and token cost where
  the agent reports it. The page shows the table; **Keep** merges the winner's branch and
  removes the other worktrees.

## Phase 7: schedules and recipes

- **Schedules:** "every night at 2 run the tests and fix what fails": a cron on the machine
  (`w3bs fleet schedule add`), run by the fleet agent under `fleet run`, results and a push in
  the morning. Pro.
- **Recipes and hand-offs:** saved prompts with variables ("upgrade dependency X and open a
  PR"), started from the phone on any computer, and hand-offs that pass one session's
  summary to the next agent.

## Phase 8: GitHub labels start agents

- A GitHub App (or a repository webhook) watches for a label such as `agent:claude`; the
  issue becomes a session on a chosen computer (`fleet run claude -p "<issue>"` in a fresh
  worktree), the result comes back as a PR linked to the issue. Per-repository opt-in, and
  the machine must allow it locally.

## Phase 9: laptops that sleep

- Lid-closed smart wake: the agent keeps a session's prompt alive across sleep; on macOS a
  `pmset` schedule or `caffeinate` while a session runs, on Linux `systemd-inhibit`, so a
  long task is not cut short. The page shows "asleep" instead of "lost" and the question
  is delivered when the machine wakes.

## Also wanted

- Codex, Gemini CLI and Aider native hooks where they offer them (today they are covered by
  the terminal mirror's prompt detection).
- Per-device revoke of phones (push subscriptions) from the page.
- End-to-end encryption of the terminal stream with a key the phone pairs by QR code, so
  w3bs.org relays bytes it cannot read.
