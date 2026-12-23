# RFC 0002 — Action rules (`policies.actions`, workspace and personal rules)

**Status:** Implemented (ships after v0.159.0; `crates/core/src/policy/actions.rs`) · **Related:** [RFC 0001](0001-tool-call-audit.md) (audit), [ENTERPRISE.md](../../ENTERPRISE.md)

## Problem

`runtime.deny_tools` can only switch a whole tool off. Most tools are
too useful for that: an organisation wants the mail tool, just not mail
to outside addresses; it wants Bash, just not `rm` outside the work
folder. The question this RFC answers is "what may a tool call do, to
what, and who approves it", decided before the call runs.

Every call goes through four steps: **identify the target, decide by
rule, record, then act.** This RFC covers the first two and the
approval. Recording is RFC 0001's `tool_intent`.

## Step 1: identify the target

Before any rule sees a call, it is reduced to an `ActionDescriptor`:

| Field | Values |
|---|---|
| `tool` | registry name; MCP tools are `server__tool` |
| `verb` | `read` · `write` · `delete` · `send` · `execute` · `navigate` |
| `target` | `paths` · `host` · `recipients` · `command` · `unknown` |
| `inside_workspace` | true · false · unknown |
| `external` | true · false · unknown (against `org_domains`; subdomains are inside) |
| `command` | the Bash command text (Bash only) |

Resolvers are pure (no network) and deliberately small:

- **File tools:** `path`, `file_path` or `notebook_path` give the paths
  and `inside_workspace`. The workspace roots are the working directory
  plus, under a multi-agent host, the agent's own folder. A built-in
  tool with no path counts as inside.
- **Bash:** verb `execute`. The command is split on `;`, `|`, `&` and
  newlines outside quotes. `rm`, `rmdir`, `unlink`, `shred`, `trash`,
  `find … -delete` and `git clean` are deletes, with their operands as
  paths; wrappers like `sudo` and `env X=` are skipped. `$VAR`, `$(…)`,
  backticks, `eval`, an earlier `cd`, or `rm` with no operand make the
  paths unknown. `external` is always unknown: a shell can reach
  anywhere.
- **MCP tools:** an input named `to`, `cc`, `bcc`, `recipients`,
  `recipient` or `emails` makes a `send` to those addresses. A name
  containing *send*, *reply* or *forward* with no readable recipient is a
  `send` with `external` unknown. *delete*, *remove* or *trash* is a
  `delete`; a name starting with *search*, *get*, *list*, *read*,
  *query*, *fetch*, *find*, *lookup*, *describe* or *show* is a `read`.
- **`url` / `uri` inputs:** a host target and `external`; `navigate` for
  browser navigation tools.

## Step 2: decide

A new block in the signed policy:

```json
"actions": {
  "enabled": true,
  "org_domains": ["acme.example"],
  "rules": [
    { "tool": "gmail__*", "verb": "send", "external": true, "effect": "ask",
      "reason": "Mail outside ACME needs your approval" },
    { "tool": "Bash", "verb": "delete", "inside_workspace": false, "effect": "deny" },
    { "tool": "Bash", "command_matches": "(^|\\s)(mail|sendmail|msmtp)\\s", "effect": "deny" },
    { "host": "bank.example", "effect": "ask" }
  ],
  "default": "allow",
  "ask_timeout_secs": 600
}
```

| Rule field | Matches |
|---|---|
| `tool` | name, case-insensitive glob (`gmail__*`, `*__send*`) |
| `verb` | a verb above |
| `inside_workspace`, `external` | `true` or `false` |
| `host` | host suffix (`bank.example` matches `www.bank.example`) |
| `command_matches` | regex over the Bash command |
| `effect` | `allow` · `ask` · `deny` (required) |
| `reason` | shown to the person and the model |

- First match wins; no match gives `default` (`allow`).
- **Unknown is never permission.** A rule that needs a fact that came
  out unknown counts as matched if its effect is `ask` or `deny`, and as
  not matched if it is `allow`. An unreadable command is treated as the
  risky case; expect some over-asking on unusual shell commands.
- Validation at load: a `tool` glob or `command_matches` regex that does
  not compile, or an empty `host`, makes the binary refuse the policy,
  like every other policy error.
- Enforcement is at tool dispatch in the agent loop, so every surface
  goes through it: CLI, GUI, `--serve`, multiuser, subagents, team
  agents, and the gui-shell `tool_invoke` path.
- The rule language is a field matcher on purpose. No CEL, and no
  judgement of content ("is this e-mail appropriate").

## Effects

- **`deny`** refuses before the call runs. The model receives the
  reason and is told the refusal is final: no retry in another form, and
  no command or steps handed to the user to do it themselves. Recorded
  as `tool_denied`, `decided_by: "policy"`.
- **`ask`** asks a person to approve **this one call**, showing the
  reason; "allow for session" is never offered. The wait is
  `ask_timeout_secs` (default 600, clamped to 10–3600). Declined, timed
  out, or nobody to ask (`-p`, headless, team agents): refused, and the
  model is told not to retry. Desktop asks in the GUI or REPL; LINE,
  Telegram and Messenger bridges ask their person.
- **Shared (multiuser) servers.** Each member's session has its own
  approver, and an `ask` goes only to the member who started the turn,
  in that member's browser connections. A member with no connection open
  is refused at once. Calls without a rule keep the server's forced
  auto-approve.
- An approved `ask` counts as person-approved for
  `audit.require_intent_for: ["ask"]` (RFC 0001).

## Unsigned rules: workspace and personal

Two unsigned files take the same shape (`org_domains`, `rules`,
`default`, `ask_timeout_secs`, plus `"enabled": false` to switch one
off):

| File | Shown as |
|---|---|
| `.thclaws/action-rules.json` in the working folder (and the agent's folder under a host) | "this workspace's rules" |
| `~/.config/thclaws/action-rules.json` | "your personal rules" |

They exist so a team can tighten what its own agents do without a
central admin, and so anyone, with or without a signed policy, can put
a guard against mistakes on their own machine (for example "ask me
before any delete").

- **Tighten only.** Each source is evaluated on its own; the strictest
  effect across org, workspace and personal wins (`allow` < `ask` <
  `deny`), and on a tie the org's verdict and reason stand. An unsigned
  `allow` can never lift an org `ask` or `deny`.
- `org_domains` in an unsigned file count only when there is no signed
  policy, so a file cannot make an outside domain internal.
- A file that exists but cannot be parsed or validated makes every
  non-read call `ask`, with a reason naming the file.
- Files are read on every call, so an edit applies to the next call.
- Wording: everything the user or the model sees names the source
  ("org policy", "this workspace's rules", "your personal rules").
  Unsigned rules are never called a policy: whoever can edit the file
  can remove it, so they guard against mistakes and do not enforce.
- `/policy status` lists each file with its rule count or the reason it
  cannot be read.

## Known gaps

- A rule with `external` and no `tool` matches every Bash call, because
  Bash's `external` is unknown. Scope such rules with `tool`.
- A rule on a mail tool does not see `mail`, `sendmail` or `msmtp` run
  from Bash. A policy that limits mail needs a `command_matches` rule on
  those commands too.
- The per-server MCP argument table is small; arguments it does not map
  give `unknown`, which the strictest-effect rule covers.
- There is no GUI editor for the unsigned files yet.
