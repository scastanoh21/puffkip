# Changelog

User-visible changes by version. Round numbers (R0, R1, …) refer to the [roadmap and implementation ledger](docs/ROADMAP.md), which records the verification evidence for each round. Public releases are tagged `vX.Y.Z` on GitHub. Versions 0.7.0 and 0.8.0 were candidates without a public tag, and 0.1.0–0.3.0 were private builds under the earlier name Esclusa.

## Unreleased

## 0.24.2 · 2026-12-27

* Add `run --heavy` and `plan --heavy` for scripts that need a reservation even when their command is unrecognized.
* Separate observed small Vitest runs from external incidents and show coverage by agent and tool with `puffkip external`.
* Detect script ancestors and changes in child shim priority with `puffkip doctor`. Treat ambiguous file filters conservatively.

## 0.24.1 · 2026-12-24

* With `learning set reduce`, `vitest run` limited to paths shares its measured runs between the worktrees of a repository, per package and worker limit. Before, each new worktree started again near the 5 GiB default on a host with two slots.
* Whole Vitest suites, path selections and other Vitest runs no longer share rows inside one worktree. Ten light selections could size a whole suite, and with `--scope` turn that size into its hard limit. Whole suites start their local rows again after the update.
* A killed run in one worktree now restores the fixed size in siblings without a clean run of their own.

## 0.24.0 · 2026-12-23

* `puffkip update --background` detaches the updater and returns a private log path. The scheduler keeps admitting work during download and verification.
* Compatible busy daemons transfer the queue in place on update and rollback. Existing runners and waiters retain their connections, tickets and reservations. A candidate checks the handoff before taking over. The first upgrade from 0.23.x still requires an idle queue.
* The daily updater can check while busy. Automatic installation still requires a verified signature or provenance attestation.

* `puffkip integrations enable all --hooks --yes` now includes detected Pi and Oh My Pi clients. Their Bash tools queue recognized builds without a launcher or PATH changes. Rollback checks protect both extensions.

## 0.23.2 · 2026-12-23

* With `learning set reduce`, worktrees of one repository share the measured runs of standard commands such as `pnpm typecheck` or `pnpm test`, per package and command. A new worktree or a dependency change starts from what its siblings measured instead of the cold start, until it has ten clean runs of its own. The peaks of both still protect it, and a project that retains a killed run relies on its own rows. `learning explain` shows `scope=repository` while shared runs are in use.
* Vitest limited to named test files with `--maxWorkers=1` has its own series, separate from whole suites, and starts at 40% of the fixed estimate (2 GiB) instead of a slot's share. Before, it asked for 4 GiB on an 18 GiB Mac to use less than 1 GiB and could wait for hours. `puffkip plan -- COMMAND` shows the size.
* A nested build is no longer rejected because its outer command learned a smaller size.
* A red test, or any failure measured from start to end, no longer returns the reservation to 5 GiB. It does not lower it either. Killed, out-of-memory and partially measured runs still restore the fixed size.

## 0.23.1 · 2026-12-23

* A queue that has stood still for 30 seconds with calm memory starts its first job even when the full reservation does not fit. On macOS this applies to automatic sizes, never to an explicit `--mib`. On Linux the reservation may reach into the margin and a quarter of the margin stays free. Before, one job could wait more than an hour on an idle machine for the 5 GiB default. The decision shows `pressure_reason=idle_start`.
* Agent hooks write the stable `~/.local/bin/puffkip` or Homebrew link into the command instead of the versioned binary, so a client permission rule keeps matching after an update.
* The Codex hook has a name in `/hooks`: "Puffkip: queue heavy builds". Updating changes the managed entry, so Codex asks for approval once more.

## 0.23.0 · 2026-12-22

### Agent hooks (R62–R63)

* Opt-in hooks for Claude Code, Codex and OpenCode insert `puffkip run --agent --` before recognized shell builds. Enable or remove them with `puffkip integrations enable all --hooks` and `puffkip integrations disable all --hooks --yes`. Codex asks for approval of the new hook in `/hooks`. Pi, Oh My Pi and Antigravity have no hook yet.
* The shell scanner keeps quoting, operators, redirections and assignments intact and leaves syntax it does not understand unchanged. `puffkip hook explain 'COMMAND'` shows every site and why it was queued or skipped. It was checked against an independent shell parser on 5,811 real commands with no wrong insertion point.
* Hooks leave small Vitest runs over one or two named test files, unrecognized commands, shell script files and tools not found on PATH alone. `PUFFKIP_HOOK=off` disables them. `doctor` and `integrations list` report hook state, and `doctor --fix --yes` repairs stale paths.
* When a pipe or process substitution joins two queued builds, only the first takes a reservation. Both must run at once, so queueing the second would block the first.

### Work without the scheduler (R64)

* `puffkip run --agent` and shims now run the command directly with a notice when the scheduler is unreachable. `PUFFKIP_ON_DAEMON_DOWN=fail` returns the scheduler error instead; `bypass` keeps the explicit direct run for plain `puffkip run` on a missing or refused socket.
* A queued run that reaches `PUFFKIP_MAX_WAIT_SECS` or whose agent client loses the scheduler now exits 75 instead of 1. The command did not start and can be run again.
* Shims and `run --agent` launch a small Vitest run over one or two named test files directly without queueing.
* A slow scheduler turn, such as a busy disk, no longer drops clients whose request had already arrived. Submissions wait up to 30 seconds for a live scheduler before the direct run applies.
* Commands inside the Codex sandbox on macOS can use the queue when the sandbox allows network access. Without it, `run --agent` runs the command directly with a notice.
* `puffkip rollback` to a version before 0.23 refuses while managed agent hooks remain installed. Run `puffkip integrations disable all --hooks --yes` first.

### macOS pressure (R65)

* Under a lasting kernel warning, one idle job may start after ten seconds of stable mild pressure with low swap-out. A second job waits. Severe pressure expires after 30 seconds of quiet samples. `why` shows `mild_pressure_single` or `mild_pressure_wait`.

## 0.22.0 · 2026-12-22

### Reliability (R58)

* A client that leaves while the daemon accepts it no longer stops the macOS service. Only storage errors do.
* On macOS a new Terminal tab can submit while another job runs. Its root-owned `login` ancestor no longer makes the ancestry unknown.
* A client that answers an offer late, for example after swapping, returns to its place in the queue. Before, the ticket was cancelled and the command never ran. A failed recheck also requeues.
* Commands inside a sandbox with its own PID namespace, such as Codex on Linux, can use the queue. The daemon maps their PIDs through `/proc` and accepts only children of the authenticated wrapper.
* Ctrl-Z suspends the whole run, also in a pipeline, and `fg` resumes it. A pager later in a pipeline keeps the terminal. A signal sent after the main process ended reaches the helpers it left behind, and a second one ends the wrapper. Signals ignored by the caller, as with `nohup`, stay ignored.
* `puffkip run` replaces itself with commands that need no reservation, so signals and exit codes reach them directly.
* A permission error while checking leftovers no longer hides the exit code of a finished build.
* An empty SQLite `-shm` file no longer prevents startup.

### Scheduling (R59)

* After three seconds idle, the host runs queued jobs that fit behind one blocked by memory, whatever their size or passes. The blocked job is still tried first at every step. Setting either backfill limit to zero keeps strict order.
* Learned high-water marks come down. Each trusted run closes a sixteenth of the gap to current evidence once the old peak has left the retained rows. Failed runs never lower them, and light runs in other projects never hide a peak a project still retains.
* The second slot stays open while the smallest waiting job fits, instead of closing for an unrelated large one.
* A request that can never fit no longer hides the jobs behind it.
* On macOS a Docker build reserves what its virtual machine can still grow plus 512 MiB, up to the previous 6144 MiB. A remote or stopped engine reserves 512 MiB. The size is read at submission.

### Coverage and diagnosis (R60)

* The standard profile adds an `npx` shim. Run `puffkip shims enable standard --yes` once to link it. `puffkip rollback` to an older version asks you to remove that link first, because older binaries would break `npx`.
* `tsc`, `vite` and `vitest` shims find the project's own copy in `node_modules/.bin` when none is on PATH.
* `npx`, `bunx`, `pnpm dlx` and ESLint over a project are recognized. So are commands behind `env`, `timeout`, `nice`, `nohup`, `mise exec --` and `corepack`. Bare `vitest` counts when its input is not a terminal, where it runs once.
* Lint and test scripts through npm, yarn and bun learn in their own history, as pnpm already did.
* `why`, `wait` and `cancel` accept a ticket number.
* `doctor` reports `coverage_gap=covered_agent` when an agent started covered but its build bypassed the shims, usually because a command put an nvm version first in PATH.
* The macOS process scan reports `complete`. Processes of other users made it always `partial`.

### Continuous measurement (R61)

* `puffkip trend` compares jobs, waits, idle time, reservations and external builds by day. `--by policy` compares daemon versions and policies, whose changes the daemon now records. The latest period with enough jobs also gets findings.
* External build history keeps 4096 rows instead of 512.

### Project

* License Puffkip under Apache-2.0 and ship third-party notices in release archives.

## 0.21.0 · 2026-12-21

* R57 shows live run and queue durations in the job list. Selected running jobs also show their original queue wait.

## 0.20.0 · 2026-12-21

* R53 adds verified agent launch recipes and `puffkip launcher AGENT` for executable-only profiles.
* R54 recognizes known launcher labels on orphaned builds and remembers previously confirmed process identities across short scan gaps.
* R55 reaches the existing Reduce target sooner for tightly clustered, fully trusted project samples.
* R56 groups agent PATH warnings, shows salted session labels when available, and compares live RSS with the reservation in job details.

## 0.19.0 · 2026-12-20

* Record sampled local process-tree peak RSS for unclassified commands in timeline and performance reports, independently of learning (R52).
* Retain measured peaks on client disconnect. Retry transient permission failures during post-exit process-group checks without rerunning the command or releasing its reservation early.

## 0.18.0 · 2026-12-20

* Navigate Overview, Jobs, Agents, Learning, History and Settings using Tab and Shift+Tab. Enter opens a focused job or the existing settings editor. Navigation never saves changes (R50).
* Review cumulative wait, pressure waits, external episodes and sampled reservation error in History and `performance`. Compare activity by agent and short project code on the same host (R51).

## 0.17.0 · 2026-12-20

* Separate Cargo and JavaScript dependency generations for learning while keeping project statistics together. Publish daemon readiness after database recovery (R47).
* Reduce adaptive slots under sustained CPU or memory pressure and recover gradually within the configured maximum (R48).
* Show estimated queue delay, evidence and memory deficit in plan and ticket decisions. Missing history and unstable scheduling order can leave the estimate unknown (R49).

## 0.16.0 · 2026-12-20

* Detect agents, preview launcher setup and repair missing managed files in manual, project or global workflows (R44).
* Inspect PATH, launcher, attributed executions and distinct session counts with `agents check` or the Agents panel (R45).
* Review confirmed outside builds and memory snapshots with `external`. Observe records local evidence. Guard also holds new grants (R46).
* Allow up to 100 ms for a previous daemon lock to clear during restart. Exclusive ownership is still required.

## 0.15.0 · 2026-12-20

### Recovery, sizing and integration (R36–R43)

* Recover verified dead launches, quarantine uncertain external builds and bound IPC waits. Preserve child exit codes.
* Track memory through process churn, damp adaptive credits and expose peak RSS. Backfill now supports up to 4096 MiB.
* Check individual tools with `herdr check --tools`. Recognize omp, more package managers and additional Cargo and Docker commands.
* Unattended updates require verified provenance or a trusted signature. Manual installation remains available with checksums.

### Performance report (R42)

* `puffkip performance` and the `p` panel add `censored_wait_ms` for tickets that never started (still queued, cancelled, disconnected or rejected), including how many are still waiting. `wait_ms` still covers started jobs only.
* `active_ms` and `active_concurrency` give the average number of simultaneous jobs while at least one job was running. `actual_concurrency` keeps its whole-window average, idle time included.
* `blocker_ms` accumulates time per blocker from each ticket's retained blocker history. Every `top_blockers` entry gains an `ms` field. Its `count` still counts the final blocker per ticket. Existing JSON fields are unchanged.

### Dashboard (R42)

* `g` opens Groups from every view and never moves the selection. Jump to the first or last job with `Home` and `End`. The `g`/`G` jump keys are removed, which ends the conflict with Groups.
* Panels are mutually exclusive. Opening help, performance, diagnostics, agents or integrations closes any other panel. `Esc` closes the open panel and quits only from the job view. `s` and `g` work from inside any panel.
* Queue status still refreshes every second. Host vitals and the client-side process scan now refresh every ten seconds, and every second only while the agents (`e`) or diagnostics (`d`) panel is open. Opening either panel reads them immediately.
* The dashboard, Groups, Settings and the setup checklist share one palette, `NO_COLOR` handling and terminal guard.

### Project (R43a)

* CI runs the duplicate advisory and session fairness smoke tests.
* The README is now a product guide. Version history moved to this file. The threat model describes SQLite storage, adaptive admission, learning modes and the unsigned update path.

## 0.14.0 · 2026-12-19

### R35 · Launcher coverage and terminal readability

* `doctor` and the `e` panel distinguish mixed PATH coverage and keep verified launcher priority. See [launcher coverage](docs/INTEGRATIONS.md#r35--launcher-coverage).
* The terminal shows [local checkout names](docs/INTEGRATIONS.md#worktree-display) for new Git jobs. Set `PUFFKIP_PRIVATE=1` to suppress automatic names.
* macOS vitals show native memory pressure and available swap. Linux keeps PSI stall percentages.

## 0.13.0 · 2026-12-19

### R30–R34 · Adaptive sizing and visibility

* R30 sets the initial reservation of a cold project from static hardware and slot limits in adaptive Reduce mode.
* R31 uses early evidence from the same project and host in Reduce mode. See [project reductions](docs/CALIBRATION.md#project-reductions).
* R32 identifies external JavaScript builds and per-agent coverage gaps in `doctor`.
* R33 records queue, grant and completion times, cancellation reasons and a bounded blocker history for each retained ticket. Inspect one ticket with `puffkip timeline 42`.
* R34 adds wait percentiles, cancellations, blockers and measured concurrency to `puffkip performance --hours N` and the `p` panel in `puffkip top`. Timing history starts with this upgrade. Earlier tickets have no recorded timing.

## 0.12.0 · 2026-12-19

### R28 · Detached build reservations

* A detached web server build, such as Vite started by Playwright in a new session, reuses a verified parent grant or is rejected before queueing with both sizes. It no longer waits behind its own parent. Follow [the Playwright and Vite runbook](docs/OPERATIONS.md#playwright-and-a-detached-vite-build).
* Reservations are retained while a detached group tears down and rechecked for up to three seconds before release. Afterwards the daemon returns an explicit error and keeps uncertain ownership.

### R29 · Local job labels

* `puffkip top` shows the submitting agent, launcher and worktree in the queue. Select a ticket for branch, project and session details.
* Preview a private name with `puffkip alias 42 worktree checkout-ui`, then repeat with `--yes` to save it on this host. Names stay out of machine output and admission. See [local names](docs/INTEGRATIONS.md#local-names).

## 0.11.0 · 2026-12-18

### R22 · Enqueue provenance

* Each new ticket records agent, launcher, session, project, worktree and branch at enqueue time as salted digests with a source and confidence per field. Older records keep only what they knew.
* `puffkip origin` previews this shell's evidence. `puffkip origin 42 --json` reads ticket 42 as submitted, even after a branch change. See [submission origin](docs/INTEGRATIONS.md#submission-origin).

### R23 · Grouped queue views

* `puffkip status --mine` and `puffkip history --mine --since 7d` filter to the calling session. With no reliable session both return an empty result and an explanation.
* Press `g` in `puffkip top` to [group tickets](docs/INTEGRATIONS.md#grouped-queue-views) by session, agent, project or worktree. Enter shows ticket details and `r` resets. The host-pinned MCP status tool accepts the same filters.

### R24 · Duplicate advisories

* A recognized command that matches an earlier live ticket prints a [possible duplicate warning](docs/INTEGRATIONS.md#duplicate-advisories). Both commands keep their own reservations, output and exit status. Set `PUFFKIP_DUPLICATE_WARNINGS=0` on a client to exclude its tickets.

### R25 · Optional session fairness

* `puffkip policy set --fair --max-passes 2 --aging-seconds 30 --yes` rotates between attributable sessions without adding slots. `puffkip policy set --no-fair --yes` restores the previous ordering. Inspect a waiting ticket with `puffkip why ID`. See [session fairness](docs/OPERATIONS.md#session-fairness).

### R26 · Live session I/O

* `puffkip status --group-by session` and the Groups panel report [live session I/O](docs/INTEGRATIONS.md#live-session-io) per interval with source and coverage. Linux measures logical I/O. macOS reports disk bytes attributed to processes.

### R27 · Installation ownership and handoff

* `puffkip onboard` previews the active binary, competing copies, shims, service target and updater before you change installers. See [installation ownership and handoff](docs/OPERATIONS.md#installation-ownership-and-handoff), including local Homebrew formula evaluation.
* **Before returning to a version earlier than 0.11**, inspect `puffkip policy show`. Older daemons reject a saved `fairness` field, and `puffkip rollback` refuses to switch while it is present.

## 0.10.0 · 2026-12-17

### R21 · Live Settings

* Press `s` in `puffkip top` for Settings. Move with ↑/↓, adjust with ←/→ or Enter, press `S` to review and Enter to confirm. `Esc` backs out. Try it without writes in `puffkip top --demo`. The Settings editor requires 0.10.0 on both client and daemon.
* `puffkip policy set --adaptive --max-active 2 --yes` and `puffkip policy set --serial --yes` apply live and persist. Running jobs keep their slots. `policy show --live`, `policy reload`, `policy reset` and `--if-revision` guard concurrent edits. See [live settings](docs/OPERATIONS.md#live-settings-in-010).

## 0.9.0 · 2026-12-17

### R19 · Transactional local storage

* Scheduling state, history and learning move to bundled SQLite (`puffkip.db`). The first daemon start imports the JSON state and leaves a `state.json` marker that older daemons reject.
* **Back up the stopped private state directory before upgrading.** Older binaries need a [stopped export](docs/OPERATIONS.md#sqlite-storage-and-downgrade) with `puffkip db export-legacy --yes` before rollback.
* New read-only reports: `puffkip history --since 7d`, `puffkip stats --json` and `puffkip incidents --since 24h`. `puffkip db compact` vacuums a stopped database.

### R20 · Project-specific sizing

* `puffkip stats --project .`, `puffkip learning explain typecheck` and `puffkip plan -- pnpm typecheck` explain sizing for the current project.
* `puffkip learning set reduce --yes` explicitly enables evidence-based project reductions. Switch back with `puffkip learning set observe --yes`. The default only observes. Review [the sample requirements and limits](docs/CALIBRATION.md#project-reductions) first.

## 0.8.0 · 2026-12-17 · candidate

### R17 · Local reservation learning

* The daemon records bounded private process-tree peaks. Compare them with the automatic reservation with `puffkip learning show typecheck`. The default observes only. `puffkip learning set apply --yes` permits conservative increases. Explicit MiB settings always win. See [sampling limits and controls](docs/CALIBRATION.md#local-tree-history).

### R18 · Local prevention

* `puffkip doctor` and the `e` panel report untracked builds. The read-only MCP status tool gives agents the same next steps.
* Optional [prevention controls](docs/OPERATIONS.md#local-prevention) (`puffkip prevention set guard --yes`) pause new grants after confirmed external work or sustained pressure and cool down repeated identical failures. They never replay commands.

## 0.7.0 · 2026-12-17 · candidate

### R15 · Resource visibility and Antigravity

* `doctor` and the dashboard show host CPU and load and per-job process-tree usage.
* [Antigravity CLI](docs/INTEGRATIONS.md#antigravity-cli) discovers the shared skill. `puffkip agent -- agy` starts it with verified shims, and `puffkip integrations enable agy` manages its optional MCP registration.

### R16 · Opt-in adaptive admission

* A new queue still runs one heavy job at a time. Try two slots in a foreground daemon on an isolated host with `puffkip daemon --adaptive --max-active 2`. For a managed service, preview `puffkip policy set --adaptive --dry-run` and review [the limits](docs/OPERATIONS.md#adaptive-admission). `puffkip policy show --live` shows the running policy and `puffkip policy show` the saved one.

## 0.6.0 · 2026-12-17

### R13 · Updates and maintenance

* `puffkip update --check` queries the latest stable GitHub release and `puffkip update` upgrades after verifying the archive, waiting for an idle queue and preserving drain. `puffkip rollback` restores the previous verified binary.
* Daily checks (`puffkip updates enable --mode notify`) and unattended upgrades (`--mode apply`) are separate opt-ins. See [upgrade, scheduling and rollback](docs/OPERATIONS.md#upgrade-and-rollback), including the manual transition from 0.5.0.

### R14 · Herdr coverage and pressure diagnostics

* With Standard shims enabled, `puffkip herdr run -- claude` or `puffkip herdr run -- opencode` launches an agent in Herdr Core with verified shims first in PATH. See the [Herdr app template](docs/INTEGRATIONS.md#herdr-app-agent-template).
* `doctor` and the dashboard distinguish external build trees from managed work and show observed agent coverage and swap recovery.

## 0.5.0 · 2026-12-17

### R11 and R12 · Local client setup

* `puffkip init` and `puffkip setup` manage MCP registrations for Claude Code, Codex, OpenCode and Pi by client and host, with optional agent instructions and one shared skill. Every change previews first and can be reversed. See [client setup and removal](docs/INTEGRATIONS.md#optional-installation).
* `puffkip shims enable standard|extended` installs reversible build shims. `doctor` previews repairs and the dashboard's `i` panel reads coverage on demand.

## 0.4.0 · 2026-12-17

### R9 · Puffkip

* Esclusa is renamed Puffkip. Follow the [transition guide](docs/OPERATIONS.md#transition-from-esclusa) on each host before installing. Puffkip refuses to start a second queue when it detects legacy state or service definitions.
* The dashboard pufferfish sleeps when idle, swims while work runs, inflates under pressure, alerts on blocked work, deflates on recovery and signals drain. `puffkip top --demo` plays six synthetic scenes.

### R10 · Public release installation

* `curl -fsSL https://github.com/scastanoh21/puffkip/releases/latest/download/install.sh | sh` installs a pinned public release. Releases are manual publications from exact tags with all assets verified first. Release files are unsigned.

## 0.3.0 · 2026-12-16 · Esclusa

### R8 · Private distribution and operator setup

* User-local packages, offline install, opt-in setup, user services and a redesigned read-only dashboard with a synthetic demo.

## 0.2.0 · 2026-12-16 · Esclusa

### R7 · Web builds and launch reliability

* Shell adapters and calibration cover one-shot JavaScript builds (pnpm scripts, tsc, Vite, Vitest) and Docker Compose builds. Watchers, development servers and ordinary Compose startup bypass admission. See the [classification matrix](docs/INTEGRATIONS.md#r7-command-coverage).
* Hardened macOS launch authentication and pressure recovery. A bounded 100-client CLI flow validates FIFO with no overlapping grants.

## 0.1.0 · 2026-12-16 · Esclusa

### R0–R6 · Foundations

* R0: typed admission policy, deterministic replay and Linux and macOS CI.
* R1: one daemon per user and host with durable FIFO grants over authenticated Unix-socket IPC, native Linux and macOS samplers, and `run`, `plan`, `status`, `why`, `wait`, `drain`, `resume`, `cancel` and `doctor`.
* R2: protocol v2 failure containment. A scheduled client prepares a separate process group and waits for the daemon to persist the launch identity before releasing the command. Admission expires if the child is not registered within ten seconds. A nested request must fit the verified parent reservation. Lost clients and restarts leave `Uncertain` reservations, resolved only with `puffkip recover ID --ticket N --verified-stopped`. On Linux, `puffkip run --scope` sets `MemoryHigh`, `MemoryMax` and `MemorySwapMax` in a systemd user scope and verifies them before launch. Docker builds are external reservations.
* R3: Herdr, Orca and Git attribution hints and a host-pinned read-only MCP server with `status`, `plan`, `why` and `events`.
* R4: bounded per-host calibration (`puffkip run --mode cold|incremental`, `puffkip estimate`) compared against fixed FIFO. Predictions never authorize execution.
* R5: the host-pinned terminal dashboard and opt-in Bash and Zsh adapters (`puffkip adapters bash|zsh`).
* R6: reproducible native release archives, the operations guide and the threat model.
