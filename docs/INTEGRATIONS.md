# Agent integrations

Run one daemon per execution user on each host. Keep each state directory private and local. The random host ID identifies that scheduler's persisted state, so never copy its state to another host. Use `puffkip status --json` on each machine to obtain the corresponding host value. Record request IDs only in the calling session.

## Optional installation

Run `puffkip init` or `puffkip setup` from a terminal. Select clients, optional instructions and build shims independently. Review the plan before applying. If there is no local daemon, setup can preview and start the user service with its own confirmation. Declining the later file changes leaves a separately approved service running. Use `puffkip service remove` after draining to remove it.

For automation, preview detected clients before applying. Without a local host ID, the preview lists pending connections. Start the local service or pass `--host` with that machine's saved ID. An online daemon must agree. Automatic setup never starts a service, installs shims or writes agent instructions.

```sh
puffkip init --auto --dry-run
puffkip init --auto --yes
puffkip integrations list
puffkip integrations enable claude --dry-run
puffkip integrations enable claude --yes
puffkip integrations enable claude --instructions --yes
puffkip integrations disable claude --instructions --yes
puffkip integrations disable claude --yes
```

Choose `claude`, `codex`, `opencode`, `pi` or `all`. Explicit `all` includes absent clients. Each MCP registration launches the absolute Puffkip executable over local stdio with `mcp --host HEX`. Restart clients to reload configuration. Pi MCP support depends on the installed version. Run `pi mcp list` and check that Puffkip is connected with four tools. The inventory describes file coverage and PATH order. It cannot guarantee that a client loaded the configuration.

| Client | Local configuration | Entry | Optional instructions |
| --- | --- | --- | --- |
| Claude Code | `~/.claude.json` | `mcpServers.puffkip` | `~/.claude/CLAUDE.md` |
| Codex | `~/.codex/config.toml` and active `$CODEX_HOME/config.toml` | `mcp_servers.puffkip` | `AGENTS.md` in each selected profile |
| OpenCode v2 | `~/.config/opencode/opencode.json` | `mcp.servers.puffkip` | `~/.config/opencode/AGENTS.md` |
| Pi | `~/.pi/agent/mcp.json` | `mcpServers.puffkip` | `~/.pi/agent/AGENTS.md` |

An inactive Codex profile is skipped when CODEX_HOME changes. Restore its original absolute CODEX_HOME to manage that profile or complete an uninstall. Client enablement installs one shared `~/.agents/skills/puffkip/SKILL.md` with relative skill links for Claude and Pi. Disabling the last managed client removes the managed skill. The `--instructions` flag operates only on the marked guidance block. Remove it independently. The older explicit `init --shell`, `--skill` and `--mcp` options still provide shell functions, the standalone skill and an importable fragment.

For R11, inspect `puffkip setup --auto --adopt --dry-run` before repeating with `--yes`. Only exact registrations, matching relative links and identical skill content can transfer ownership. Review unmanaged users of that skill first. Different commands, extra fields or a different host require manual review. Unrelated settings remain in place. Setup records target paths, host pins and hashes in `~/.puffkip/integrations.json`. It checks expected contents and rolls back earlier writes on a reported transaction failure. Simultaneous external editors and abrupt power loss are outside that guarantee.

## Agent hooks

Agent hooks are opt-in for Claude Code, Codex, OpenCode, Pi and Oh My Pi (OMP). Before a shell command runs, the client sends it to `puffkip hook <agent>`. Puffkip parses it locally and inserts `run --agent --` before each recognized heavy build. Quoting, operators, redirections, assignments and every other byte stay unchanged.

Before:

```sh
cd app && pnpm test
```

After:

```sh
cd app && "/opt/bin/puffkip" run --agent -- pnpm test
```

Preview and install hooks for detected clients:

```sh
puffkip integrations enable all --hooks
puffkip integrations enable all --hooks --yes
```

`all --hooks` covers only detected clients among Claude Code, Codex, OpenCode, Pi and Oh My Pi (OMP). Name one client to manage it alone. Enabling hooks also installs the shared skill and its links where supported; disabling the last hook or MCP entry removes them. After enabling Codex, open Codex and run `/hooks` to approve the new hook.

For Pi or OMP alone, use `puffkip integrations enable pi --hooks --yes` or `puffkip integrations enable omp --hooks --yes`. The managed files are `~/.pi/agent/extensions/puffkip.js` and `~/.omp/agent/extensions/puffkip.js`. OMP supports only hooks here. Start a new session with extension discovery enabled. The default user directories are assumed. Custom profiles may load a different directory.

The extensions intercept the agent's Bash tool through `tool_call`. Pi changes the command in place. OMP returns the complete replacement input for validation. Both keep other arguments intact and leave the call alone on error or timeout. You can start either agent directly in Herdr without a launcher or a shell PATH change. Commands typed in a terminal, user shell escapes, other tools and work hidden inside scripts can still bypass this hook. For those, use `puffkip run -- COMMAND` or keep shims enabled.

Inspect a command before it runs:

```sh
puffkip hook explain 'pnpm test'
puffkip --json hook explain 'cargo build && cargo fmt'
```

`explain` lists each candidate command with `queue` or `skip` and the reason, then prints the rewritten command or why it stays unchanged. All five hooks use the same decision.

Remove hooks from all detected clients:

```sh
puffkip integrations disable all --hooks --yes
```

`puffkip doctor` and `puffkip integrations list` show each client's hook status: `managed`, `off`, `missing`, `edited` or `stale`. `puffkip doctor --fix --yes` repairs stale executable paths. Edited entries are preserved and block removal until reconciled. Codex ties its approval to a hook's position in the file, so it may ask again for hooks that were listed after the removed one.

The hook leaves a command unchanged when:

* It finds no recognized heavy build, or the command is already wrapped in `puffkip`.
* A build reads from or writes to another queued build through a pipe or process substitution. Both must run at the same time, so only the first one takes a reservation.
* The command is a small test run: one Vitest invocation over one or two named test files, without coverage, watch, workspace, filters or similar options. Shims and `run --agent` also launch these directly.
* It does not understand the shell syntax, such as unsupported constructs, unbalanced quoting, a NUL byte or a command over 256 KiB. The scanner was checked against an independent shell parser on 5,811 real commands with no wrong insertion point.
* The command is a shell script file such as `./build.sh` or `bash build.sh`, or another form it does not classify. The hook does not read script or package files.
* A bare tool name is not found on PATH, unless the command contains a path or a `PATH=` assignment.
* `PUFFKIP_HOOK=off` is set in the hook's environment.

A shell function or alias named like a build tool is not used once the hook rewrites that call: Puffkip starts the program found on `PATH`. Set `PUFFKIP_HOOK=off` if you depend on such a function.

Permission rules in the client see the rewritten command. A rule written for the original command, such as `Bash(pnpm test:*)`, may prompt again because the line now starts with the Puffkip executable. Add a rule for the rewritten form if you need prompt-free runs. The hook never approves or denies a command itself. Codex receives `permissionDecision: "allow"` only because Codex 0.179 ignores a rewritten command without it; Codex still runs its own approval checks on the new command. On OpenCode, a managed plugin at `~/.config/opencode/plugins/puffkip.js` uses the `create.before` shell hook and leaves the command alone on error or timeout. Antigravity (`agy`) has no hook yet.

## Build shims

```sh
puffkip shims enable standard --shell bash --dry-run
puffkip shims enable standard --shell bash --yes
puffkip shims exec -- cargo build
puffkip shims enable extended --yes
puffkip shims disable --yes
```

Standard covers pnpm, cargo, tsc, vite, vitest, docker, docker-compose and npx. Extended adds node, rustc, npm, yarn, bun and go. The npx, npm, yarn, bun and go links are never required for launcher validation. When PATH has no real `tsc`, `vite` or `vitest`, those shims use the nearest `node_modules/.bin` inside the current Git repository. Omit `--shell` to leave startup files unchanged. Set `--shell bash` or `--shell zsh` for a managed PATH block. Open a new shell after changes. In CI and SSH sessions use `shims exec` on the execution host after enabling a profile. It prepends `~/.local/share/puffkip/shims` for that command. PATH order after the shims selects the real tool, including mise. Absolute tool paths and clients that reset PATH can bypass shims. Use explicit `puffkip run` where needed. Nested commands still require the daemon's identity checks.

## Antigravity CLI

Antigravity CLI (`agy`) discovers the shared `~/.agents/skills/puffkip/SKILL.md`. Install only the shared skill with `puffkip init --non-interactive --skill --yes`. To connect the local read-only MCP server too, explicitly select agy in the setup checklist or preview, apply and later remove its registration.

```sh
puffkip integrations enable agy --dry-run
puffkip integrations enable agy --yes
puffkip doctor
puffkip integrations disable agy --yes
```

[Antigravity's global MCP configuration](https://antigravity.google/docs/mcp/) is shared with other Google clients. Puffkip manages only `mcpServers.puffkip` in `~/.gemini/config/mcp_config.json`. It uses local stdio, an absolute executable and the selected daemon's host ID. Inspect it with `agy mcp list`. Automatic setup and bulk enable skip this shared Google registration. No global instruction file is created. Disable removes the owned registration and releases a managed skill when no other managed client needs it. Local edits and foreign entries are protected. Uninstall also checks ownership.

After enabling Standard shims, run `puffkip agent -- agy` directly or `puffkip herdr run -- agy` through Core. Both validate the executable and put shims first without booking the agent. They measure every installed shim that has a real tool behind it and no longer require pnpm specifically. A recognized external child whose tool lost coverage under a covered launcher triggers `warning=child_path_lost`. This is sampled evidence, so a short command or unreadable child environment may go unnoticed. Verify PATH inside the actual build shell.

## Herdr Core launch

A running Core may have inherited PATH before shims were enabled. New interactive shell settings do not repair that environment. On the execution machine, enable Standard once and check the local agent and its toolchain with `--tools`.

```sh
puffkip shims enable standard --yes
puffkip herdr check -- claude
puffkip herdr check --tools --json -- omp
puffkip herdr run -- claude
puffkip herdr run --bg --name builder -- opencode
```

The check describes the calling environment. The actual launch passes an absolute Puffkip executable to local `hc run` as an argument vector. Inside the new terminal, `herdr exec` repeats validation and prepends the managed shim directory before executing the agent. Standard or Extended links must resolve to this Puffkip executable. The agent and the real tools it will use must already be reachable in the Core environment.

`herdr check --tools` appends the per-tool picture. For every installed shim it reports whether a real tool exists behind it and whether the shim wins on the inherited PATH and on the effective PATH the launcher would build. JSON adds `shims`, `real`, `tools` (`tool`, `real`, `inherited`, `effective`) and `coverage.inherited` and `coverage.effective` with `covered`, `total` and `status`. Coverage counts only shims with a real tool behind them, so a host without Docker is not penalized for an uncovered `docker`. Without the flag the output keeps its original shape, including the `pnpm` field. If Core lacks the toolchain itself, supply its bin directory in the template PATH. A wrapper cannot recover a missing runtime.

### Herdr app agent template

To cover every launch from a template, replace its program with the **absolute** Puffkip path and put `herdr exec --` before the original agent and arguments. Example for a Linux user named developer, with each argument as a separate field in an argv editor.

```text
/home/developer/.local/bin/puffkip herdr exec -- opencode
```

On macOS use the actual absolute install path under the user's home. Use any agent executable name, or an absolute path to it. The catalog knows `claude`, `codex`, `opencode`, `pi`, `agy` and `omp`. See [the open agent catalog](#open-agent-catalog). Avoid tilde and shell variable expansion in an argv editor. Save the original template to reverse this change. Restore it before disabling shims with `puffkip shims disable --yes`. No template, session or startup file is edited by the launcher.

Only new descendants inheriting PATH receive this coverage. The agent itself holds no reservation. From its command environment check `command -v pnpm` and `puffkip herdr check -- opencode`. A tool launched by absolute path, an existing session, a sandbox, an SSH hop or a login shell that rebuilds PATH can bypass this. Use the launcher again at the actual execution boundary, or wrap the individual build explicitly. Core wait timeouts do not prove an agent has exited.

## Observing escaped builds

Use `puffkip doctor` or press `e` in `puffkip top`. The client checks same-user processes locally on Linux via procfs and on macOS via libproc and kernel argument records. It compares process start identity, ancestry and group with the daemon's active and uncertain launches before and after the scan. Agent rows describe observed launch PATH coverage across every installed shim that has a real tool behind it. The Herdr flag indicates an environment hint, not authenticated attribution. A child can replace PATH later.

For a launcher dedicated to expensive commands, use `puffkip run --heavy -- bash checks.sh`. Preview with `puffkip plan --heavy -- bash checks.sh`. Known tools retain normal sizing. An unclassified command receives the standard 5120 MiB build estimate and contributes no learning samples. On macOS this estimate can use the idle-start rule while memory pressure is calm. Use `--mib N` instead for a strict reservation. A plain `run` still passes unrecognized commands through. Reserve one bounded operation, never a whole interactive session.

Run `puffkip external --hours 24` for observed coverage by agent and tool. The JSON `coverage` rows contain started tickets, confirmed external trees, separately observed small Vitest trees and a rounded percentage (starts divided by starts plus external trees). A dash or null means there is no denominator or the data is unavailable. Type checks group under tsc. Generic test scripts keep their own label. Attribution can be unknown.

The percentage is an estimate. The scanner can miss short runs and the two observation histories each retain up to 4096 entries. Existing external records keep their original classification. For a clean comparison, select a window entirely after upgrading. A small observation means the command matches the same small-run rule as the hook. It cannot prove which hook ran. Physical memory pressure and guard checks still apply.

When a build is live, `puffkip doctor` reports `external_script_trees` for recognized script ancestors and `external_path_changes` if a tool covered in the agent has lost shim priority in a descendant. Check the effective PATH after switching runtimes. For an opaque script, reserve the heavy command inside the script, or use one explicit reservation for a bounded batch. The report stores no command text or paths.

A recognized pnpm wrapper and its compiler descendants form one external tree. Reported RSS sums matched processes only and may include shared pages more than once. Available memory already reflects resident pages. The scan never subtracts RSS again, reserves memory or signals processes. A managed Docker reservation for an external builder is distinct from an observed unreserved build.

Results are best effort. Short-lived work, rewritten process titles, hidden processes and detached ancestry may escape detection. Partial scans show lower bounds. Missing access, missing identity data or older daemons can give `unknown`. Only fixed labels, counts and measurements leave the observer. Raw arguments, environment values and paths stay out of reports and the ledger. Set `PUFFKIP_NO_PROCESS_SCAN=1` on a client to skip process inspection.

## Attribution

The client checks Herdr Core's HC_TERMINAL_ID and attempts a matching local `hc get --json` lookup. The optional Herdr TUI adapter reads the current pane only with HERDR_ENV=1 and a safe pane ID. Managed Orca clients use `worktree current --json` and check host and directory membership. Git common directory and worktree or generic shell metadata provide fallbacks. A stale handle can leave degraded attribution. These hints never grant launch rights. The local snapshot contains truncated digests for context, including available parent information. Treat these as linkable metadata.

The [shared skill](../skills/puffkip/SKILL.md) is supplied in the repository. Enable it in the agent of your choice. It explains how to use the queue and what hook messages and exit 75 mean.

## Read-only MCP

Configure a local stdio server with executable `puffkip` and arguments `mcp --host HOST`, replacing HOST with the 32 hexadecimal characters from that scheduler. For a selected SSH destination, use executable `ssh` and arguments as shown below. The destination must already have Puffkip available and the intended daemon running. Keep stdout reserved for newline-delimited JSON-RPC.

```sh
ssh -T build-example 'puffkip status --json'
ssh -T build-example 'puffkip mcp --host 0123456789abcdef0123456789abcdef'
```

Replace the example alias and synthetic host ID. A remote MCP connection makes no local reservation. All four tools require a matching host argument. Status returns active and queued tickets, plan accepts cargo, rustc, docker, tsc, vite, vitest or build, and why accepts a positive ticket. Events accepts after (default 0) and limit (1–100). Save the returned host and next sequence together. Advance only after consuming the page and deduplicate by host and sequence. With schema 1, `after=0` starts at the oldest retained event. When a nonzero cursor expires, mark the gap explicitly and restart with `after=0` for that same host. A replaced database requires reselecting the host. Results omit command lines, environment, paths, request names and terminal handles.

```json
{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"events","arguments":{"host":"0123456789abcdef0123456789abcdef","after":0,"limit":20}}}
```

## Remote commands

Use a separate authorized SSH shell for execution. Select the destination checkout explicitly. In that shell, with an absolute destination path, a full expected commit and a unique request ID supplied separately, verify the revision before scheduling.

```sh
cd -- "${destination:?}" &&
  test "$(git rev-parse --verify HEAD)" = "${revision:?}" &&
  puffkip run --id "${request:?}" -- cargo build
```

Check for local modifications in that checkout when the build requires a clean revision. On transport failure, inspect the same scheduler and request before deciding how to proceed. MCP cannot execute a command, cancel a job or confirm that an external builder has stopped.

## Adapter coverage

Run `cargo test --locked --test local shell_adapters -- --nocapture`. The fixture selects temporary shims from a PATH entry containing spaces and uses an isolated daemon with synthetic memory. It tests each available shell separately. An absent shell prints a skip message. The fixture emulates an activated mise PATH without modifying a real installation.

On macOS arm64 both Bash and Zsh scheduled two of two heavy outer calls (Cargo build and Docker with a global debug flag). Each nested rustc invocation reused its parent grant. Version and metadata calls generated zero reservations. Empty arguments, spaces, a literal wildcard, a trailing flag, stderr, exit 27, existing aliases and functions, and cleanup were checked. This covers the named cases only.

| Shell | Direct version | Wrapped version | Added time | Scheduled build with nested call |
| --- | ---: | ---: | ---: | ---: |
| Bash | 6.14 ms | 8.69 ms | 2.55 ms | 604 ms |
| Zsh | 6.36 ms | 9.94 ms | 3.58 ms | 550 ms |

These are individual wall-clock observations from the debug integration test. The version paths each had one warm-up. Timings include shell startup, function loading where applicable and synthetic executable startup. The scheduled path also includes context discovery, durable writes and a second invocation. No real compilation or Docker workload ran in the fixture. The timings are unsuitable as production latency targets.

## R7 command coverage

Classification uses argv and known path suffixes. It never evaluates scripts or reads package manifests. Both explicit run and plan and the shell functions use the same new classifications.

| Command family | Examples admitted | Profile | Examples left alone |
| --- | --- | --- | --- |
| TypeScript | `tsc`, `tsc -b`, `npx tsc`, `pnpm exec tsc -b`, `pnpm typecheck`, `pnpm run typecheck` | tsc | `tsc --showConfig`, `tsc -w` |
| Lint and test scripts | `pnpm exec eslint .`, `pnpm lint`, `pnpm run lint`, `pnpm test`, `pnpm run test` | lint and test use separate learning histories | ESLint on named files, explicit watch flags, help and dry runs |
| Build scripts | `pnpm build`, `pnpm -w run build`, `pnpm --filter app build`, `node scripts/build.mjs` | build | `pnpm install`, `pnpm dev`, `node server.js` |
| Vite | `vite build`, `pnpm exec vite build` | vite | dev, preview, build --watch |
| Vitest | `vitest run`, `vitest --run`, bare `vitest` without a terminal | vitest | bare `vitest` on a terminal, watch, list |
| Docker | `docker --context local compose -f compose.yml build`, `docker compose --profile web up -d --build`, `docker-compose build` | docker | up without build, watch, config, dry runs |

Node accepts runtime options before known entries such as `node_modules/typescript/bin/tsc`, `typescript/lib/tsc.js`, `vite/bin/vite.js build`, `vitest/vitest.mjs run` and matching .bin paths. Named scripts/build entries accept js, mjs or cjs. Named scripts/typecheck entries also accept ts, mts or cts. Unknown entry points require explicit sizing. A script called build can still start a server internally. Review the project before opting in.

Local profiles reserve 5120 MiB and Docker reserves 6144 MiB by default. On macOS the engine runs in a virtual machine, so the client asks a local engine for its memory limit and reserves what that machine can still grow plus 512 MiB, never above 6144 MiB. A remote or stopped engine reserves 512 MiB, and one that does not answer keeps the default. Labeled local observations are segregated by profile and mode. A launcher peak can underestimate a tree. Docker uses fixed external reservations even for Compose. Attached `up --build` retains its grant through CLI exit. Detached services continue consuming host capacity after release. Builders outside the process group cannot be constrained by the CLI scope. A nested local job must fit its verified parent. Nested external builds are refused.

`export PUFFKIP_ADAPTER_MIB=512` changes the size for all heavy adapter calls in that test shell and its inheriting children. Use a known safe size and unset it afterwards. Explicit `plan` and `run` take `--mib` independently. Bash 3.2 requires the [private-file example](OPERATIONS.md#cli-examples). Confirm installation with `declare -F pnpm` before relying on it.

Run `cargo test --locked --test local bounded_cli_flow -- --ignored --nocapture` for the isolated 100-client test. It runs up to eight real CLI clients at once, each reserving 32 MiB for a 30 ms sleep against a temporary daemon with synthetic readings. The test checks completed tickets and exclusive FIFO transitions with a 90-second deadline. The regular suite separately exercises 100 outstanding sockets.

### Prevention guidance for agents

The pinned read-only MCP `status` result includes `coverage.external_builds`, `coverage.action` and daemon prevention state. A null count means coverage is unknown. Use `why` on a waiting ticket to see its cooldown or pressure evidence. The tools expose neither command digests nor raw process identities. There is no MCP operation to enable, clear or override a gate.

## Submission origin

The main `puffkip top` list shows **agent → launcher · worktree** when
available. Wider rows can include the work class or request ID. Select a
row to see project, branch, session and the full request ID. Compact rows
prioritize the agent and checkout. A question mark means missing evidence.
If there is no checkout, the summary can show a project or session instead.
Jobs without a submission record retain their request ID. Press **g** for
the evidence and confidence behind these labels.

### Worktree display

The submitting CLI remembers the final directory name of a verified Git
checkout in a private, local `worktrees.json` beside the database. It stores
at most 512 names keyed by the full worktree digest. No parent paths,
branch names or session values are added to that cache. The name itself
may be sensitive. Set `PUFFKIP_PRIVATE=1` in the submitting environment to
skip recording and in the viewing environment to skip automatic names.
Explicit aliases remain available. Removing the cache clears automatic
names. New reservations can populate it again.

The dashboard, grouped terminal view and human-readable `origin` use the
same names. A saved alias takes precedence. Matching basenames receive a
short identifier. When a name is unsafe or unavailable, the original
`W-…` reference remains. Older records can resolve after another submission
from that checkout. Moving a checkout changes its identity.

### Local names

Choose a retained ticket on the machine that ran it. Preview the change
before saving. One name covers every ticket with the same typed identifier,
including future submissions. Removing the name restores the automatic name or short code.

```sh
puffkip origin 42
puffkip alias 42 worktree checkout-ui
puffkip alias 42 worktree checkout-ui --yes
puffkip alias 42 worktree --remove --yes
```

Supported fields are `worktree`, `branch`, `project`, `session` and
`terminal`. The latter appears in `origin` and grouped details. Use 1–16
terminal cells without paths or control characters. Keep sensitive data
out of command arguments and shell history. Unknown or conflicting fields
cannot be named. Agent and launcher reflect the original evidence.

Names reload on the next dashboard refresh. They never enter scheduler
decisions, the database, JSON output or MCP. Identical names do not merge
groups. For a stable reference use the full identifier from
`puffkip origin 42 --json`.

In 0.11 the submitting client captures an optional versioned record before sending a reservation. The daemon stores it with the original ticket. Repeating the request cannot replace its evidence. Use `puffkip origin` for a local preview after the first daemon startup and `puffkip origin 42` for a retained ticket. Append `--json` for each field's value, source and confidence. Unknown or conflicting evidence never grants permission. Legacy clients have no new record.

* Launching through `puffkip agent` or `herdr exec` passes an agent label to children. A shell may declare `PUFFKIP_AGENT` as any [safe agent name](#open-agent-catalog) and `PUFFKIP_SESSION` as a stable session token. Scope declarations to one agent session. Do not set a shared session in a shell profile.
* The client can read `CLAUDE_CODE_SESSION_ID`, `CODEX_THREAD_ID`, `OPENCODE_SESSION_ID`, `PI_SESSION_ID` and `AGY_SESSION_ID` when supplied. Agents and versions differ in what they export. Conflicting declarations give no reliable match. A provider ID takes precedence over the separate `ORCA_AGENT_SESSION_ID` fallback. `ORCA_STRUCTURED_SESSION` alone indicates a launcher, never a session. Orca terminal handles do not establish session identity.
* Herdr Core handles use a lowercase `t` plus 1–15 lowercase hexadecimal digits. Local enrichment verifies identity, parent, stale state and host when supplied. A failed lookup downgrades the terminal declaration. Git alone establishes no launcher. Validated Git markers distinguish the common repository, checkout and branch at submission. Detached HEAD is explicit. Without Git evidence a local project root may still be inferred.
* Each new identifier uses a host-local salt and a distinct domain. Machine output contains opaque references. Optional private `aliases.json` in the queue directory maps keys such as `S-<full session digest>` to local nicknames. Use mode 0600. Prefixes are S for session, T for terminal or parent, P for project, W for worktree and B for branch. Labels are limited to 16 terminal cells. Never put paths, raw IDs or secrets in this file. Aliases do not determine identity or travel over MCP.

The database extension uses `origin.version` in metadata and a transactional index on attributed tickets. Schema 1 and earlier attribution bytes stay intact. Before upgrading, stop the idle daemon and back up the entire private directory. For rollback, stop the candidate and restore that matched backup only if no subsequent work would be lost or replayed. Never combine snapshots or run two daemons. A backup contains the local salt and must stay private.

Run `python3 scripts/test_origin.py /absolute/path/to/puffkip` with an optional second path to a 0.10 binary. The smoke test uses a temporary home, synthetic Git files, a stub terminal client and isolated foreground daemons. It checks interruption before the migration commit, restoration and evidence after restart.

## Grouped queue views

Use a matching 0.11 client and daemon for grouped status. Plain `status`, unfiltered `history` and host-only MCP status keep their previous formats. The grouped history reader also works with the daemon stopped.

```sh
puffkip status --mine
puffkip status --group-by session --agent claude --json
puffkip history --mine --since 7d --limit 20
puffkip history --group-by worktree --since 24h --json
```

Choose `--group-by agent|session|project|worktree`. Filters combine by intersection. Use `--agent` with an agent label or `--session`, `--project` and `--worktree` with the full lowercase 64-digit opaque reference from the corresponding origin field. Short labels only identify rows visually. A missing or conflicting session makes `--mine` return no matches with a notice. A terminal handle, common launcher or working directory cannot stand in for a session. Unknown and conflicting groups collect missing evidence without asserting a common owner.

Grouped status covers queued, running and uncertain tickets plus the latest 32 terminal tickets. Grouped history uses the requested window and excludes timestamps that are unknown. Pages list tickets in ascending order. Start with `--after 0` and use the returned `next` as the exclusive cursor until it is null. Status returns up to 100 tickets per page. History accepts `--limit` from 1 to 200. Each page reports the full filtered ticket count in `total`. Groups present on a page have totals over the entire matching set. Do not sum those totals across pages. Each request reads a new snapshot, so counts can change while paging a live queue.

Press **g** in `top`. Left and Right change the grouping. Up and Down select a group, Enter opens its tickets, and Up and Down then select jobs. Page Up and Page Down scroll evidence. Press **r** to clear the filter or Esc to go back. The job view distinguishes the submission branch from a local current-branch alias. A validated checkout must match the captured worktree on the pinned host. A later branch lookup never fills missing submission evidence. Optional nicknames stay in local detail.

Running and uncertain tickets contribute their requests to reserved bytes. Queued requests do not reserve memory. Tree RSS is a separate measurement. Missing measurements or samples older than 1.5 seconds make the corresponding aggregate unknown. Queue state, measurements and process observations are sampled separately. A job that changes phase during a read may have no matching measurement. Observed external counts are host-wide regardless of the ticket filter. The local scan excludes known wrappers and managed descendants, reports uncertain candidates separately and may have partial coverage. External RSS covers only matched build processes and may include shared pages. Never add it to reservations. Offline history has no live observations.

For read-only MCP use the `status` tool with the required `host` and any of `group_by`, `agent`, `session`, `project`, `worktree`, `after` or `limit` (1–12). The default grouping is session. Use explicit opaque references. The server rejects `mine`, a mismatched host and mutation fields. Machine responses omit private nicknames, command lines and current branch lookups.

Run `python3 -B scripts/test_groups.py /absolute/path/to/puffkip` from a checkout. It imports the adjacent origin and PTY helpers, uses a disposable home, disables process scans and needs no agent or network.

## Duplicate advisories

The default submitting client asks for a warning when a recognized local build looks like another queued or running ticket. The new client prints a best-effort line on stderr before launch. The live `status`, `why` and selected job details identify the oldest earlier matching ticket. JSON uses the optional `duplicate_of` field. Grouped status includes this field while the match remains live. To exclude a submission, set `PUFFKIP_DUPLICATE_WARNINGS=0` for that client. Older clients without the request flag are excluded.

The daemon keeps at most 160 entries for less than five minutes from enqueue. A fresh private daemon key scopes the digest of the workload, Git project, worktree, branch and command key. The command key covers the working directory, executable spelling, exact arguments and build mode. The comparison works across agent sessions and never reads file contents or runs Git. Changed files, commits on the same branch, environment and tool versions can differ despite a match. Different executable spellings can cause misses. Missing Git evidence, detached HEAD, Docker and unclassified work abstain. Expiry, completion, cancellation, uncertain ownership or restart ends eligibility. The index and warning are absent from stored jobs.

A match never suppresses a launch, merges output, shares a reservation, cancels work or changes order. Existing same-request replay and verified nested reuse remain separate. Use `python3 -B scripts/test_duplicates.py PATH` for an optional native smoke in an isolated home with a fake tool. It requires a safe 32 MiB slot. The Rust integration test uses a fixed synthetic sampler.

## Live session I/O

Run `puffkip status --group-by session --json` or press **g** in `puffkip top` and select sessions. Grouped read-only MCP status carries the same `io` objects. For each active ticket and group, `read_bytes` and `write_bytes` are deltas for one `interval_ms`, measured in bytes. Use `sample` to avoid summing the same interval on repeated polls. It resets on restart. A group can span pages and its total covers every matching live ticket in that group. Never sum repeated page totals.

| Source | What contributes |
| --- | --- |
| `proc_logical` on Linux | Logical `rchar` and `wchar` from the process's individual task files. These can include cached reads and pipes. Task files avoid counting reaped children again in a parent. No cgroup counters are added. |
| `rusage_disk` on macOS | The process disk byte fields of `proc_pid_rusage` V2. Cache hits, buffering and deferred writes may yield zero during a busy interval. |

The two sources have different meanings. Neither measures device saturation. Puffkip makes no I/O admission or throttling decisions. Only managed process trees are sampled. A verified process belongs to its nearest reservation. No per-process counters, paths or filenames are persisted.

Coverage describes visible endpoints. **Complete** requires comparable counters for all observed members, **partial** reports only the measured subset and **unknown** uses null bytes when no trustworthy delta is available. Tickets without an active measurement can have null `io`. No observation can recover a child born and gone between scans, an invisible process or work delegated outside the tree. `members` counts usable processes and `missed_members` counts gaps detected across endpoints. Changed ownership, counter regression, thread churn, permission errors, PID reuse and overflow invalidate affected deltas. Linux limits each member to 256 threads. Different sample windows cannot be summed.

The target sampling period is 500 ms. A gap over two seconds requires a new baseline. Results expire after 1.5 seconds. `scan_us` is elapsed time for the shared native usage scan including CPU and RSS. `missed_intervals` tracks discarded scans and invalid intervals since daemon startup. It does not estimate wholly invisible work. Run `python3 -B scripts/test_io.py PATH_TO_BINARY` from the checkout for a short isolated 48 MiB writer and reader with the native sampler.

## R35 · Launcher coverage

Press **e** in `puffkip top` for counts by agent and detected context.
The context uses Herdr and Orca environment markers. Both may be present.
Other means no matching marker was observed. Unknown means the evidence
was unavailable. These are process counts from a bounded sample. A PATH
gap is a reason to check a session, not proof it bypassed a reservation.

For a new Herdr session use `puffkip herdr run -- codex`. In a local Orca
launcher that supports a custom command, use `puffkip agent -- codex`
and keep the agent arguments after the executable name. Replace `codex`
with the actual client. For launchers with environment settings, prepend
the directory printed by `puffkip shims path` to the launcher's existing
PATH. This checks the standard links before printing a directory. The
agent and Herdr launchers also check that a real tool sits behind the shims.

## Open agent catalog

Since R40 one catalog names the known agents: `claude` (Claude Code), `codex`
(Codex), `opencode` (OpenCode), `pi` (Pi), `agy` (Antigravity) and `omp`
(Oh My Pi). It is open. `puffkip agent -- NAME`, `puffkip herdr run -- NAME`
and `PUFFKIP_AGENT=NAME` accept any plain executable name of at most 32
characters that starts with a letter or digit and otherwise uses letters,
digits, dot, underscore and dash. An unknown agent launches, is attributed and
groups under its own name. `unknown` and `conflict` are reserved. Path
separators and leading dots or dashes are refused.

Known agents differ in session evidence. `omp` exports no session variable
Puffkip reads, so its jobs group by agent and by `PUFFKIP_SESSION` when you
set one. The same holds for every agent outside the catalog. Managed MCP and
instruction files exist only for the clients listed under
[Optional installation](#optional-installation). Attribution outside Herdr
and Orca no longer runs Git.

## Command classification after R40

Package scripts and their value options share one table-driven classifier
across pnpm, npm, yarn and bun, so the same script is heavy or light for the
same reason under each package manager.

| Tool | Scheduled | Left alone |
| --- | --- | --- |
| npm, yarn, bun | The same script names and value options as pnpm: `build`, `typecheck`, `lint`, `test`, through `run`, workspace and filter forms | install, dev servers, watch flags, help and dry runs |
| Cargo | Built-in short aliases such as `b`, `c`, `t` and `r`, and `cargo nextest run`, `list` and `archive`, with global options before the subcommand | `nextest --help`, `--version`, `show-config`, `self update` |
| Go | Compiling subcommands | Everything that does not compile |
| Docker | `docker build`, `docker buildx build` and `bake`, and Compose builds | up without build, watch, config, dry runs |

Classification looks through `env`, `timeout`, `nice`, `ionice`, `nohup`,
`time`, `caffeinate`, `mise exec --` and `corepack` in an explicit
`puffkip run`. The command itself runs unchanged.

Aliases defined in a project or user Cargo configuration are not expanded.
A script named `build` that only prints is still scheduled, and a heavy
script under an unusual name is not. Use explicit `puffkip run --` for
anything the table misses, and check `coverage_gap` in `puffkip doctor`.

## Uncertain jobs and unattended updates

Two behaviours changed for agents that drive Puffkip without a person
watching. An interrupted local launch now usually resolves by itself, and an
external build is held for 90 seconds first. Agents should keep the original
request ID and wait instead of resubmitting. See
[automatic reconciliation](OPERATIONS.md#automatic-reconciliation).

`puffkip updates enable --mode apply` installs only releases with a verified
signature or build provenance. An agent must not work around a refusal by
exporting `PUFFKIP_REPO` or installing an archive by hand. Report the refusal
to the operator. See [release signatures](OPERATIONS.md#release-signatures).
`puffkip performance --json` gained `censored_wait_ms`, `active_ms`,
`active_concurrency` and `blocker_ms`. Existing fields kept their meaning, so
consumers that ignore unknown fields need no change. See
[history and coverage](OPERATIONS.md#history-and-coverage).

Managed Bash and Zsh blocks now put the shim directory first if a tool
manager moved it later. Reapply the same profile and shell to upgrade a
tracked block, for example `puffkip shims enable standard --shell bash`
to preview and add `--yes` after review. Launch a new session and check
`puffkip doctor`. Already running agents keep their inherited environment.
Use explicit `puffkip run --` for commands invoked by absolute path.

## Agent coverage

Run `puffkip agents detect --json` on each execution host. It checks known
config locations and executable names without invoking clients. MCP access
is independent. Preview `puffkip agents setup` with one scope.

* Manual (default) prints invocation recipes and writes nothing.
* Project creates shared user shims plus `.puffkip/activate.sh` and its marker
  in the current directory. Source the reviewed file in a trusted project.
  Remove these two local files to retire activation. Other projects may
  still use the shared links.
* Global requires `--shell bash` or `--shell zsh`. It adds a managed PATH
  block to the selected rc file. Only new shells read it automatically.

Use `--yes` after preview. Extended is the default profile. Standard keeps
existing extended entries. Repair targets managed entries only. These
operations leave MCP, client instructions and existing sessions unchanged.
For Herdr use `puffkip herdr run -- claude`. In Orca set the local launcher
PATH with the directory from `puffkip shims path` first, or start a CLI
through `puffkip agent -- codex`. Check again from that environment.

In `puffkip top` press `e`, or run `puffkip agents check --json`. Live
counts are processes. PATH percentage uses all observed processes, including
unknowns in the denominator. Jobs counts attributed started executions in
retained history. Sessions counts distinct available session digests per
group. These are separate observations. A past execution does not establish
coverage for a current process. Missing launchers remain unknown.

`puffkip external --hours 24 --json` shows up to eight recent confirmations
from a 512-entry local ledger. Each records a timestamp, agent and tool
categories and an optional RSS sample. A gap in observation or a restart
can split a long build into multiple incidents. No process is stopped.

## Agent PATH warnings and executable-only launchers

A missing tool means the process would find a real tool before its managed
shim. A broken link or a child losing coverage is reported separately.
Check `puffkip agents check` and press `e` in `puffkip top`. A process count
can include helpers belonging to the same session. MCP availability alone
does not route commands through the queue.

For a new session use `puffkip agent -- claude` directly or
`puffkip herdr run -- claude` in Herdr Core. If a local IDE or Orca profile
requires a single executable, generate a private POSIX launcher from a
shell that can already find the real agent and has managed shims enabled.

```sh
umask 077
mkdir -p "$HOME/.local/bin"
puffkip launcher claude > "$HOME/.local/bin/puffkip-claude" &&
  chmod 700 "$HOME/.local/bin/puffkip-claude"
```

Choose an unused filename distinct from the original executable. Select
the resulting file as the agent program for new sessions. It contains local
absolute paths. Keep it private and regenerate it if the agent moves.
It forwards arguments and checks the shims on launch. Removing that file
after reverting the profile undoes the change. Existing processes retain
their environment. Use `puffkip run -- COMMAND` for individual heavy commands
in existing shells or when a tool resets PATH.
