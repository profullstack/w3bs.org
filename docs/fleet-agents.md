# Fleet Agents: your AI coding agents on your phone

W3BS Fleet Agents puts every AI coding agent you run (Claude Code, Codex CLI, Gemini CLI,
Aider, or any terminal program) on one page, w3bs.org/fleet/agents, and on your phone. When an
agent asks "Do you want to proceed?", your phone buzzes and you answer with one tap. You can
watch the live terminal, type or speak a reply, and you get told when it finishes and how many
files changed.

## Set up

On each computer, once:

```sh
curl -fsSL https://w3bs.org/install.sh | sh
w3bs login                      # or: join the machine to your fleet (w3bs fleet join <token>)
```

On your phone: open https://w3bs.org/fleet/agents, tap **Turn on notifications**, and install
it (**Install app** on Android and desktop; on iPhone or iPad tap Share, then **Add to Home
Screen**, open it from there and turn notifications on: iOS 16.4 or newer).

## Three ways in

### `w3bs fleet run <command>`

```sh
w3bs fleet run claude
w3bs fleet run codex
w3bs fleet run --title "fix the parser" aider --model sonnet
w3bs fleet run bash
```

The program runs in a pseudo-terminal on your computer and behaves exactly as it does without
w3bs: same keys, same screen, same exit code. Meanwhile:

- what it prints is mirrored to the session page (xterm.js), held in server memory only
  (the last 256 KB) and never written to disk;
- when it goes quiet and the screen ends in a question, the question becomes a prompt:
  numbered menus (Claude Code's permission dialog, Codex, Gemini CLI), `[y/N]` / `(y/n)` /
  Aider's `(Y)es/(N)o`, or a plain question. The phone shows it with buttons; your answer is
  typed into the terminal as the keys that pick it (arrows and Enter for a menu, `y` and
  Enter for a yes/no, your text and Enter for a question);
- answering at the keyboard withdraws the prompt from the phone;
- from the session page you can also send keys (Esc, Tab, arrows, Enter, Ctrl-C, text).

Options go before the command: `--title`, `--watch-only` (the phone can watch but not type or
answer), `--no-prompts` (mirror only). The session is marked finished (exit 0) or stopped, with
the number of files changed in the git work tree you ran it in.

`w3bs fleet run "uptime" --on all` and `w3bs fleet run <machine> update` keep their old
meaning ([Run commands](fleet-run.md)).

### `w3bs fleet claude on`

Installs [Claude Code hooks](https://code.claude.com/docs/en/hooks) in `~/.claude/settings.json`
(a backup is kept as `settings.json.bak-w3bs`; every other setting and hook stays):

| Hook | What happens |
| --- | --- |
| PermissionRequest | Away mode (the default): the request goes to your phone with **Allow**, **Always allow** (Claude's own suggested rule) and **Deny**. With no answer in `--wait` seconds (120 by default) Claude asks in the terminal as usual. |
| Notification | When Claude has waited for you for a while, the session is marked "needs you" and your phone is told. |
| UserPromptSubmit | The session shows as working. |
| Stop | The session is finished, with the files changed and the start of Claude's last message. |

`w3bs fleet claude here` keeps questions in the terminal (notifications only);
`w3bs fleet claude away` routes them to the phone again; `w3bs fleet claude off` removes the
hooks. Inside `w3bs fleet run claude` the hooks stand aside: the terminal mirror already asks.

### `w3bs fleet mcp`

An MCP server on stdio for any agent:

```sh
claude mcp add w3bs-fleet -- w3bs fleet mcp
```

| Tool | |
| --- | --- |
| `ask_human(question, choices?, context?, timeout_seconds?)` | Puts the question on your phone and waits (10 minutes by default, up to an hour). Returns your answer, or says nobody answered. |
| `notify(text, title?)` | A push notification, no answer expected. |
| `list_sessions(status?)` | Your agent sessions on every computer. |

## From the terminal

```sh
w3bs fleet sessions                 # every session, and what each one asks
w3bs fleet answer as_xxxx yes       # answer by key, number or label, or send text
```

## API

All under `https://w3bs.org`. The computer authenticates with its fleet key (`fm_`) or a
`w3bs login` token, then with the session's own `fs_` token. The owner uses the signed-in page
or a `w3bs login` token. Third-party "Sign in with W3BS" apps never act for the account.

| Method | Path | Who | |
| --- | --- | --- | --- |
| POST | `/api/fleet/agents/sessions` | computer | `{kind, title, command, cwd, device, cols, rows, external_id?, allow_input?}` -> `{session, token, url}` |
| PATCH | `/api/fleet/agents/sessions/:id` | computer | `{status, exit_code, files_changed, summary}` |
| POST | `/api/fleet/agents/sessions/:id/prompts` | computer | `{question, detail, kind: choice/yesno/text/permission, choices: [{key, label}], source, expires_in_seconds}` |
| GET | `/api/fleet/agents/prompts/:id?wait=25` | computer | long-poll; a typed answer is returned once, then wiped |
| POST | `/api/fleet/agents/prompts/:id/close` | computer | answered at the keyboard / gave up |
| POST | `/api/fleet/agents/notify` | computer | `{text, title?, session_id?}` |
| GET | `/api/fleet/agents/sessions` | owner (or a machine key) | `?status=` |
| GET, DELETE | `/api/fleet/agents/sessions/:id` | owner | |
| POST | `/api/fleet/agents/prompts/:id/answer` | owner, or `{token: pa_...}` from a notification | `{choice}` or `{text}`; the first answer wins (409 after) |
| POST, GET | `/api/fleet/agents/sessions/:id/shares` | owner (Pro) | `{hours <= 72, canAnswer}` -> `/fleet/s/<token>` |
| GET | `/api/fleet/agents/plan` | owner | plan, usage, offers |
| WS | `/api/fleet/agents/sessions/:id/attach` | computer (`fs_`) | output in, keys and answers out |
| WS | `/api/fleet/agents/sessions/:id/view` | owner (cookie) or `?share=` | output, state |

## Security

- Each computer uses its own key (its fleet `fm_` key, or your `w3bs login`), and each
  session its own `fs_` token. Removing the machine from your fleet revokes its key.
- Only you answer: your signed-in browser, your `w3bs login`, the one-time token in a
  notification you received (valid for that one question), or a share link you made with
  answer permission. Share links are Pro, expire within 72 hours, can be revoked, and never
  type into the terminal.
- `--watch-only` keeps the phone from typing or answering at all.
- Terminal output is never stored, only relayed (last 256 KB in memory while the session
  lives). Typed answers are deleted once the computer has them. Prompts keep the question,
  the choice picked and who answered (web, push, share, cli), for your history.
- Rate limits per account: 120 new sessions an hour, 30 prompts and 60 answers a minute,
  20 notifications a minute, 20 share links an hour.

## Plans

| | Free | Pro |
| --- | --- | --- |
| Computers with agent sessions (last 30 days) | 1 | 10 |
| Notifications, dashboard, live terminal | yes | yes |
| History | 7 days | 90 days |
| ask_human questions a month | 100 | 10,000 |
| Share links | no | yes |
| Price | $0 | $9 for 30 days, or $90 for a year |

Pro is paid through CoinPay (crypto or PayPal) on w3bs.org/fleet/agents. Each purchase adds its
days; nothing renews by itself. Server monitoring, Run commands and screens on
[w3bs.org/fleet](https://w3bs.org/fleet) stay free.

What is next: [roadmap](fleet-agents-roadmap.md).
