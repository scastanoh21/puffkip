# Puffkip

![Puffkip, a turquoise pufferfish with a cream belly and coral cheeks](assets/puffkip.svg)

A Rust scheduler for memory-intensive commands launched by coding agents.

[Changelog](CHANGELOG.md) · [Operations guide](docs/OPERATIONS.md) · [Agent integrations](docs/INTEGRATIONS.md) · [Threat model](docs/THREAT_MODEL.md) · [Roadmap and evidence](docs/ROADMAP.md)

## What Puffkip is

Puffkip is a per-user daemon and CLI that queues heavy commands (Cargo, rustc, pnpm and tsc, Vite, Vitest and Docker builds) on the machine that runs them. Each command asks for a memory reservation. The daemon grants it only when the host can afford it after a protected margin, then lets the command run unchanged in your own shell, with its own arguments, environment, streams and exit code.

Each execution host owns its own queue. A Mac running several agents schedules its own builds, a Linux VPS schedules its own, and an SSH client can inspect a remote queue without reserving local memory. Editing and ordinary shell work never pass through Puffkip.

## Why it exists

Several coding agents on one laptop or server will happily start three type-checkers, two test suites and a Docker build at the same moment. The result is swap storms, an unresponsive desktop and OOM-killed builds that each agent then retries. Puffkip makes these agents take turns:

* **One heavy job at a time by default**, in FIFO order, with an optional adaptive mode for 2–8 slots.
* **Fail closed** when memory readings are missing, stale or under pressure.
* **Never replay a command.** A launch whose outcome is unknown keeps its reservation until an operator resolves it.
* **Explain every wait.** `puffkip why` and the dashboard show the exact blockers, and the performance report shows how long work actually waited.

## Quickstart

Install the latest public release for Apple Silicon, Linux amd64 or Linux arm64. No Rust toolchain is needed. This branch targets 0.24.2. Check the installed version before using features described here.

```sh
curl -fsSL https://github.com/scastanoh21/puffkip/releases/latest/download/install.sh | sh
export PATH="$HOME/.local/bin:$PATH"
puffkip --version
puffkip doctor
puffkip top --demo
```

Manual releases can be verified with SHA-256 and optional minisign/attestation signatures; unattended `updates apply` refuses unsigned releases until publisher signature verification succeeds. To pin and inspect a version instead of piping the script, see [Public GitHub Releases](docs/OPERATIONS.md#public-github-releases) and read [Honest limits](#operational-reality-and-honest-limits).

Set up the host. Every step previews first and asks for separate confirmation. Agent instructions start unchecked.

```sh
puffkip onboard                 # who owns this installation, competing copies, updater
puffkip init                    # interactive checklist: user service, MCP clients, build shims
puffkip init --auto --dry-run   # non-interactive preview for scripts
```

Schedule a heavy command and inspect the decision:

```sh
puffkip plan -- cargo build              # preview reservation, blockers and wait estimate
puffkip learning explain typecheck       # inspect current dependency evidence
puffkip run --id E43 -- cargo build      # wait for a grant, then run unchanged
puffkip run --mib 512 -- pnpm exec tsc -b
puffkip run --heavy -- bash checks.sh
puffkip status --json
puffkip why E43
```

Give agents coverage without changing how they call tools. Enable Standard shims, then launch the agent through Puffkip so its PATH puts the shims first:

```sh
puffkip shims enable standard --shell zsh --dry-run
puffkip herdr run -- claude      # Herdr Core
puffkip agent -- agy             # without Herdr
```

Watch the queue with `puffkip top`. Press `?` for help.

## Cover an agent

Agent hooks are opt-in for Claude Code, Codex, OpenCode, Pi and Oh My Pi (OMP). They rewrite recognized shell builds to `puffkip run --agent -- COMMAND` before they run, so builds enter the queue without explicit wrapping. Preview and install them with:

```sh
puffkip integrations enable all --hooks
puffkip integrations enable all --hooks --yes
```

```sh
puffkip agents detect
puffkip agents setup --scope project          # preview
puffkip agents setup --scope project --yes
source .puffkip/activate.sh
puffkip agents check
puffkip external --hours 24
```

Project setup installs shared user shims and a local activation script.
Source it in a trusted checkout before starting an agent. The shell keeps
that PATH until you change it or close the shell. For future interactive
shells use `--scope global --shell zsh` or `--shell bash`. Manual mode prints
recipes. Use `agents repair` with the same scope to preview missing-file
repairs. Existing sessions keep their environment. See the [integration
guide](docs/INTEGRATIONS.md) for Orca and Herdr.

## Core concepts

**Execution host and host ID.** Each daemon has a random host ID stored in its private state directory (default `~/.puffkip`, or an absolute `PUFFKIP_HOME`). Every reply, MCP query and event cursor is pinned to that ID. Never copy a state directory to another machine.

**Reservations and tickets.** A request gets a ticket and a byte reservation. The daemon grants tickets in order when the reservation fits below available memory minus the protected margin and any growth already promised to running jobs. `cancel` removes queued work, `drain` pauses new grants, `resume` reopens them and `wait` returns the final status. IDs are retained, so use a new ID for new work.

**Coverage.** Only commands routed through Puffkip are scheduled: explicit `puffkip run`, [build shims](docs/INTEGRATIONS.md#build-shims), opt-in Bash and Zsh [adapters](docs/INTEGRATIONS.md#adapter-coverage) and the [shared agent skill](skills/puffkip/SKILL.md). The read-only [MCP server](docs/INTEGRATIONS.md#read-only-mcp) exposes `status`, `plan`, `why` and `events` and cannot run, cancel or recover anything. `puffkip doctor` and the dashboard's `e` panel report observed external builds and agents whose PATH bypasses the shims.

**Admission policy.** Serial FIFO is the default. [Adaptive admission](docs/OPERATIONS.md#adaptive-admission) adds 2–8 slots behind a CPU gate and bounded memory backfill. Optional [session fairness](docs/OPERATIONS.md#session-fairness) rotates between agent sessions with a published cap on overtaking. Change the live policy with `puffkip policy set ... --yes` or press `s` in `puffkip top`.

**Learning modes.** `puffkip learning set` selects how measured process-tree peaks size future automatic reservations. `observe` (default) only records, `apply` allows guarded host-wide increases, `reduce` additionally allows evidence-based per-project reductions and hardware-aware initial sizing in adaptive mode, and `off` stops recording. Explicit `--mib` always wins. See [calibration](docs/CALIBRATION.md#project-reductions).

**Prevention.** `puffkip prevention set guard --yes` pauses new grants after confirmed external builds or sustained pressure and cools down commands that keep failing. The default observes only. See [local prevention](docs/OPERATIONS.md#local-prevention).

**Uncertain work.** After a lost client, a daemon restart or an external Docker build, Puffkip may not know whether a granted command still runs. That ticket becomes `Uncertain`: it keeps its reservation, blocks admission, marks `doctor` as degraded and is never relaunched. Confirm independently that the command, its descendants and any external builder have stopped, then run `puffkip recover ID --ticket N --verified-stopped`.

**Origins and duplicates.** Each ticket records the submitting agent, launcher, session, project, worktree and branch at enqueue time as salted digests with per-field confidence. `puffkip origin 42`, `status --mine`, grouped views (`g` in `puffkip top`) and optional private local names build on it. A [duplicate advisory](docs/INTEGRATIONS.md#duplicate-advisories) warns about similar live tickets without coupling their reservations.

**History and performance.** History lives in a bundled SQLite database. `puffkip performance --hours 24 --json` reports, for the selected window.

* wait percentiles for started jobs, plus `censored_wait_ms` for tickets that never started (still queued, cancelled, disconnected or rejected), so abandoned waits are not hidden.
* `actual_concurrency` averaged over the whole window and `active_concurrency` averaged only over `active_ms`, the time when at least one job ran.
* cancellation reasons, the final blocker per ticket and `blocker_ms`, the time accumulated per blocker from each ticket's retained blocker history.
* `utility` groups jobs started in the window by observed agent and short project code. It includes cumulative wait, pressure waits, sampled RSS peaks, reservation error and incidents.
* `external` counts retained external episodes separately. An unavailable ledger is distinct from a measured zero.

`puffkip trend` follows the same figures by day, or by daemon version and policy with `--by policy`, so everyday use shows whether a change helped. See [trend](docs/OPERATIONS.md#trend).

`puffkip timeline 42` shows one ticket's timing and blocker changes. Local jobs with a positive process-tree RSS sample also report a peak and reservation ratio, including commands outside the learning profiles. A missing sample stays unknown. Short spikes can fall between scans. Unclassified commands never train a build profile. Tickets from before the upgrade that introduced timelines have no timing data.

## Dashboard keys

`puffkip top` (or `puffkip dashboard`) stays pinned to the first host it sees. Navigation is read-only. Settings opens a separate editor with confirmation. `NO_COLOR=1` gives monochrome output, and `puffkip top --demo --snapshot 80x24` renders the synthetic demo without a daemon.

| Key | Action |
| --- | --- |
| `Tab` / `Shift+Tab` | Cycle Overview, Jobs, Agents, Learning, History and Settings |
| `Enter` | Open Jobs from Overview, toggle job detail or open the Settings editor |
| `↑`/`↓` or `k`/`j` | Select a job |
| `Home` / `End` | First or last job |
| `PgUp` / `PgDn` | Scroll the visible panel |
| `g` | Groups by agent, session, project or worktree |
| `s` | Edit live policy, integrations and automatic updates |
| `p` | Performance over the last 24 hours |
| `e` | Agents, PATH coverage and external builds |
| `d` | Diagnostics, full host and raw doctor output |
| `i` | Integrations coverage |
| `?` or `h` | Help |
| `Esc` | Close the open panel, then quit |
| `q` or `Ctrl-C` | Quit |

Queue status and host vitals refresh every second. The local process scan runs every ten seconds or every second while Agents or Diagnostics is open. Reopen History to refresh the snapshot.

## Operational reality and honest limits

* **Not a sandbox.** All processes of the same user are trusted peers. Puffkip coordinates cooperating commands and cannot stop a same-user process from bypassing it. See the [threat model](docs/THREAT_MODEL.md).
* **macOS limits are advisory.** Puffkip reserves and measures memory but cannot cap a process on macOS. On Linux, enforcement requires the opt-in `puffkip run --scope` path with a systemd user manager and cgroup v2. Processes that leave the tracked group escape containment.
* **Coverage is incomplete by design.** Absolute tool paths, `command cargo`, custom aliases, clients that reset PATH and unrecognized subcommands bypass shims and adapters. Process scans are sampled and best effort, and a partial or unknown scan cannot prove the host is clear.
* **`Uncertain` is deliberate.** An uncertain reservation can block the queue until you verify and recover it. Puffkip records the operator's assertion and cannot stop or confirm processes itself, especially external Docker builders.
* **Measurements are imperfect.** Sampled tree peaks can miss short spikes and double-count shared pages. Learning never overrides pressure, drain or uncertainty checks, but a reduced reservation can still be too small for atypical work. Use an explicit `--mib` when in doubt.
* **Release signing gate.** SHA-256 sidecars detect corruption, not a compromised publisher or repository. Manual `puffkip update` verifies the checksum, archive member and version (and verifies any `.minisig` signature if present); unattended `puffkip updates enable --mode apply` now refuses releases that fail cryptographic signature verification (`minisign` or `gh attestation verify` against `scastanoh21/puffkip`). Until a signing key is pinned or a signed/attested release is published, unattended `apply` stays closed by design.
* **One host, one user.** There is no distributed scheduling. Separate users consume visible capacity but cannot share grants. Remote work runs through a separately authorized SSH shell, and a transport failure leaves the outcome unknown until you inspect the remote queue.

## Upgrades and removal

Use `puffkip update --check`, then `puffkip update`. Use `puffkip update --background` to return immediately with a private log path. From 0.24.0, compatible daemons can upgrade in place while jobs run and wait. The first upgrade from an older daemon still needs an idle queue. Optional daily checks and unattended upgrades require explicit opt-in with `puffkip updates enable`. `puffkip rollback` restores the previous verified binary without rewinding history. Moving from a JSON-era release (before 0.9) or back to one needs the [stopped SQLite procedure](docs/OPERATIONS.md#sqlite-storage-and-downgrade). Coming from Esclusa, follow the [transition guide](docs/OPERATIONS.md#transition-from-esclusa) first. Puffkip refuses to start a second queue beside legacy state.

`puffkip uninstall` previews removal of managed files and keeps the state directory. See [upgrade and rollback](docs/OPERATIONS.md#upgrade-and-rollback) and [uninstall](docs/OPERATIONS.md#uninstall).

## Build from source

With the pinned Rust toolchain and Python 3.9 or later, run the same checks as CI:

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo test --locked --test local bounded_cli_flow -- --ignored --nocapture
cargo build --locked --bin puffkip
python3 scripts/test_dashboard.py
python3 -B scripts/test_performance.py target/debug/puffkip
python3 -B scripts/test_peak.py target/debug/puffkip
python3 scripts/package.py
(cd target/dist && shasum -a 256 -c *.sha256)
```

The [CI workflow](.github/workflows/ci.yml) lists every isolated script. Each uses temporary homes, private daemons and synthetic readings. `scripts/package.py` builds one native release, packs it twice with fixed metadata and compares the bytes. Reproducibility applies to identical inputs and tools only.

For a local daemon, run `target/debug/puffkip daemon` in the foreground on each execution host with a private, machine-local state directory.

## Further reading

* [Operations guide](docs/OPERATIONS.md): installation, services, policy, storage, upgrades and recovery
* [Agent integrations](docs/INTEGRATIONS.md): Herdr, Orca, Antigravity, MCP, SSH, shims and origins
* [Calibration](docs/CALIBRATION.md): learning modes, sampling limits and project reductions
* [Design](docs/DESIGN.md) and [threat model](docs/THREAT_MODEL.md)
* [Comparison with eight related projects](docs/COMPARISON.md)
* [Roadmap and implementation ledger](docs/ROADMAP.md)
* [Changelog](CHANGELOG.md)

## License

Copyright 2026 Sebastián Castaño. Licensed under the [Apache License 2.0](LICENSE).

Release archives include the notices of bundled dependencies in [THIRD_PARTY_LICENSES](THIRD_PARTY_LICENSES). Run `python3 scripts/third_party.py` after changing `Cargo.lock`.
