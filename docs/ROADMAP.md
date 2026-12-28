# Puffkip roadmap

## Release map

| Rounds | Release | Scope |
| --- | --- | --- |
| R36–R43 | [0.15.0](https://github.com/scastanoh21/puffkip/releases/tag/v0.15.0) | Recovery, admission, attribution and provenance |
| R44–R46 | [0.16.0](https://github.com/scastanoh21/puffkip/releases/tag/v0.16.0) | Agent setup, coverage and external episodes |
| R47–R49 | [0.17.0](https://github.com/scastanoh21/puffkip/releases/tag/v0.17.0) | Dependency generations, adaptive limits and queue forecasts |
| R50–R51 | [0.18.0](https://github.com/scastanoh21/puffkip/releases/tag/v0.18.0) | Dashboard navigation and resource statistics |
| R52 | [0.19.0](https://github.com/scastanoh21/puffkip/releases/tag/v0.19.0) | Sampled peak RSS for unclassified work and post-exit checks |
| R53–R56 | [0.20.0](https://github.com/scastanoh21/puffkip/releases/tag/v0.20.0) | Agent launchers, external incidents, learning and session visibility |
| R57 | [0.21.0](https://github.com/scastanoh21/puffkip/releases/tag/v0.21.0) | Live queue and execution times |
| R58–R61 | [0.22.0](https://github.com/scastanoh21/puffkip/releases/tag/v0.22.0) | Reliability, idle-host scheduling, wider coverage and continuous measurement |
| R62–R65 | [0.23.0](https://github.com/scastanoh21/puffkip/releases/tag/v0.23.0) | Agent hooks, work without the scheduler, mild macOS pressure |
| R66 | [0.23.1](https://github.com/scastanoh21/puffkip/releases/tag/v0.23.1) | Idle start, stable hook path and named Codex hook |
| R68 | [0.23.2](https://github.com/scastanoh21/puffkip/releases/tag/v0.23.2) | Repository-wide learning, bounded Vitest and neutral red runs |
| R69–R70 | [0.24.0](https://github.com/scastanoh21/puffkip/releases/tag/v0.24.0) | Pi and Oh My Pi hooks, live upgrades |
| R71 | [0.24.1](https://github.com/scastanoh21/puffkip/releases/tag/v0.24.1) | Shared evidence for partial Vitest runs |
| R72 | [0.24.2](https://github.com/scastanoh21/puffkip/releases/tag/v0.24.2) | External build coverage |

## R72 · Observed build coverage (0.24.2)

Compare started tickets and external trees by agent and tool. Small Vitest commands have a separate bounded ledger. The live scan records only aggregate script and PATH diagnostics. Older incidents cannot be reclassified. Dedicated launchers can request a standard build estimate for an opaque script with `--heavy`. The estimate follows the existing idle-start policy. A fixed size remains strict. Synthetic tests cover broad parent and child commands, deduplication, unknown attribution and handoff from the earlier tuple format.

Local verification on Apple Silicon, 2026-12-27. All 880 library tests, formatting and strict Clippy passed. Native packaging and integration checks run on CI.

## R71 · Shared evidence for partial Vitest runs (0.24.1)

| Round | Operator question | Outcome | Metric it should move |
| --- | --- | --- | --- |
| R71 | Why does a 1.2 GiB test selection reserve 5 GiB in every new worktree? | `vitest run` with paths shares measured runs per repository package and worker limit, apart from whole suites | `R/P` and queue wait in `puffkip trend` |

Within one worktree, whole suites, path selections and other Vitest runs also keep separate rows. A killed shared run now reaches worktrees without rows of their own. A cold start from host-wide peaks was rejected: light runs in one repository would size a heavy suite in another. Requires `reduce`. Explicit `--mib` values are unchanged.

Local verification on Apple Silicon, 2026-12-23. Formatting, strict Clippy, 874 library tests, the integration tests and thirteen black-box suites passed, including a new one for keys across real Git worktrees. Not run on Linux. Open: a learned reduction ignores dependency changes in sibling worktrees, and nested work may exceed a reduced outer reservation.

## R70 · Live upgrades (0.24.0)

The CLI stages a verified release while the daemon continues to schedule. A compatible busy daemon re-execs between turns with the same listener, lock and active client sockets. The trial process checks the anonymous transfer file, socket inventory, host and tickets. The scheduler only resumes normal admission after a successful restore. Incompatible versions retain the idle-only path. The previous executable is the recovery target for a failed restore.

Local verification on Apple Silicon, 2026-12-23. Formatting, strict Clippy, 870 library tests, update discovery, hooks, setup and onboarding passed. The maintenance fixture ran a native daemon under a simulated service manager in a private home. Two distinct images of the candidate (one re-signed locally for the test) performed an update, rollback and detached update with one running and one queued command. Host, PID, tickets, IDs, byte reservations and phases matched throughout. Both clients completed and the waiter ran once. An incompatible generation, failed live probe and missing unattended signature left the queue intact. The Linux unit matcher was tested with synthetic input. Native Linux verification remains with CI.

## R69 · Pi and Oh My Pi hooks (0.24.0)

Both agents share the shell decision protocol. The managed extensions update Bash calls through the respective client APIs. OMP is available only for hooks. Hook installation remains opt-in.

Local verification on Apple Silicon, 2026-12-23. Formatting, strict Clippy, 869 library tests and the hook, integration, setup, agent coverage and rollback suites passed. Synthetic homes exercised real extension discovery in Pi and OMP with a loopback model simulator and a fake build tool. The maintenance fixture checked a busy scheduled update, a manual timeout, a successful wait for a running job and recovery after startup failure. No live service or client configuration changed.

## R68 · Repository-wide learning

| Round | Operator question | Outcome | Metric it should move |
| --- | --- | --- | --- |
| R68 | Why does a light test reserve 4 GiB in every new worktree? | Worktrees share measured runs per package, bounded Vitest is sized apart from whole suites and a red test no longer restores 5 GiB | `R/P` and `LOST` in `puffkip trend` |

R67 is a separate, unreleased branch.

## R66 · Idle start

| Round | Operator question | Outcome | Metric it should move |
| --- | --- | --- | --- |
| R66 | Why does one job wait an hour on an empty machine? | After 30 idle seconds with calm memory the first job starts without its full reservation: automatic sizes on macOS, any size into the margin on Linux | `IDLE` in `puffkip trend` |

## R62–R65 · Agent hooks, scheduler fallback and mild macOS pressure

| Round | Operator question | Outcome | Metric it should move |
| --- | --- | --- | --- |
| R62 | Can Puffkip rewrite a shell command without breaking it? | A pure scanner reports safe command offsets and leaves quoting, operators, redirections, assignments and unsupported syntax alone. Checked against an independent shell parser on 5,811 real commands with no wrong insertion point | External builds |
| R63 | Why do agent builds still run outside the queue? | Opt-in hooks for Claude Code, Codex and OpenCode insert `puffkip run --agent --` before recognized builds. `puffkip hook explain` shows every queued and skipped site. Small named Vitest runs stay direct | External builds |
| R64 | What happens when the scheduler is unreachable or the wait is too long? | `run --agent` and shims run directly with a notice when the scheduler cannot be reached. Queued runs that lose the scheduler or reach `PUFFKIP_MAX_WAIT_SECS` exit 75 instead of 1 without starting | `LOST` / never started tickets |
| R65 | Why do jobs wait on a Mac that reports lasting mild pressure? | After ten seconds of stable mild warning pressure with low swap-out and an idle queue, one job that fits may start. Severe pressure expires after 30 seconds of quiet samples | p95 wait on macOS |

Workers implemented these rounds. The coordinator reviewed and integrated the changes.

## R58–R61 · Reliability and continuous measurement

| Round | Operator question | Outcome | Metric it should move |
| --- | --- | --- | --- |
| R58 | Why did a command disappear, or the service stop? | Client disconnects never stop the daemon. Late answers requeue. Ctrl-Z, Ctrl-C and SIGTERM act on the whole run. Sandboxes with a PID namespace and new Terminal tabs can submit | `LOST` tickets, weekly `Uncertain` events |
| R59 | Why is the host idle with jobs waiting? | After three idle seconds any fitting job may pass one blocked by memory. High-water marks fade. Docker on macOS reserves what its virtual machine can still grow | `IDLE`, p95 wait, `reserved / actual_peak` ratio |
| R60 | Why did this build bypass the queue? | `npx` shim, project binaries, wrapped commands and more tool forms. Doctor names covered agents whose builds escaped | External builds, per-tool coverage % |
| R61 | Did the last change help? | `puffkip trend` by day, or by daemon version and policy | All of the above |

Left out on purpose: splitting `dashboard.rs`, which changes nothing for operators, crediting resident memory on macOS, and a separate Docker limit. Resident credit and the Docker limit need evidence from `trend` first.

The coordinator implemented these rounds directly, without workers.

## R57 · Live job clocks

The overview and Jobs list show running time since start or waiting time since submission. Open a running job with Enter to see both Elapsed and the wait before it started. Durations use MM:SS, then H:MM:SS, with a day count for runs over 999 hours. Missing, inconsistent or foreign timestamps leave the original status intact. Timers reuse the local timeline on phase changes without per-frame database reads or wire changes.

[Linux and macOS verification](https://github.com/scastanoh21/puffkip/actions/runs/50872530421) passed on 7fce641. Rust tests cover clock boundaries and missing timestamps. The isolated terminal test observes a running and a waiting job ticking together.

## Outcome metrics

Rounds are judged by what operators observe on real hosts, not by features shipped. Normal use supplies the data and no measuring period holds back the next round. `puffkip trend --by policy` compares each version and policy with the previous ones. Read these five numbers on each execution host before and after a round. A round that moves none of them needs a stated reason.

| Outcome | Target direction | Where to read it today |
| --- | --- | --- |
| Weekly `Uncertain` events | Down, and none left for an operator to resolve by hand | `puffkip incidents --since 7d --json`, rows with `kind` `uncertain`. Compare with events whose reason is `reconciled_dead` or `quarantine_expired`, which closed without an operator |
| Per-tool coverage % | Up, per agent and per tool | `puffkip herdr check --tools --json -- AGENT`, `coverage.effective.covered / total`, and the `e` panel of `puffkip top` for observed processes |
| p95 wait, with censored waits | Down, and never by hiding abandoned tickets | `puffkip performance --hours 168 --json`: `wait_ms.p95` for started jobs beside `censored_wait_ms.p95`, `count` and `waiting` for tickets that never started |
| `reserved / actual_peak` ratio | Toward 1 from above, never below 1 | Read `reserved_vs_peak_ratio` in `puffkip timeline 42 --json` for a sampled ticket. Compare over- and under-reservations in `performance` under `utility` |
| Pressure incidents | Down to zero | `scope_oom` rows in `puffkip incidents`, and `blocker_ms.by_reason.pressure` in `puffkip performance` for time admission stayed closed |

These measures cover one host and retained data. External observations can
expose gaps in coverage but do not reconstruct missing jobs. A sampled RSS
peak may miss short spikes. Keep the sample count alongside any comparison.

## R36–R43 · Stabilization milestone

Both waves shipped in 0.15.0. The verification ledger below records
the follow-up tests and the remaining signing limitation.

| Round | Operator question | Outcome | Metric it should move |
| --- | --- | --- | --- |
| R36 | Why is a dead job still holding memory? | A local `Uncertain` launch whose process group is verified dead resolves by itself as `reconciled_dead`. An external builder is quarantined for 90 s and released as `quarantine_expired` only on a fresh, unpressured sample | Weekly `Uncertain` events |
| R38 | Why did sizing jump back up, and why did readings vanish? | Reduce is monotonic from a clean streak toward the evidence target and rebounds only on a real failure. The usage tracker keeps stable jobs measured while short-lived children come and go. Backfill accepts up to 4096 MiB | `reserved / actual_peak`, pressure incidents |
| R40 | Which of my agents and tools are actually covered? | One open agent catalog including `omp`, any safe executable name as an agent, `herdr check --tools` with per-tool coverage, shims for `npm`, `yarn`, `bun` and `go`, and Cargo alias, nextest and Docker build variants in one classifier | Per-tool coverage % |
| R42 | Is the queue fast, or do waits just disappear? | `censored_wait_ms`, `active_ms`, `active_concurrency` and `blocker_ms` in `puffkip performance` | p95 and censored wait |
| R43a | Can I find what changed? | README as product guide, `CHANGELOG.md`, threat model for SQLite, adaptive admission and the update path. CI runs the duplicate and fairness smoke tests | None directly |
| R43b | Can a timer install something nobody authenticated? | Unattended `apply` refuses a release without a verified minisign signature or build provenance. Every Action is pinned to a commit. A live Linux harness checks `--scope` limits and kernel OOM evidence | Pressure incidents (evidence), supply chain |

Release verification and limitations

* No release signing key is provisioned. `PUFFKIP_PUBKEY` in `install.sh` is empty, so minisign verification is implemented and tested against synthetic tools only. Until a key is pinned, unattended apply depends on `gh` and build provenance.
* GitHub build provenance is available starting with 0.15.0. Earlier releases through 0.14.0 lack this evidence.
* The Linux control and OOM checks are recorded in the R36–R43 acceptance follow-up.

## R22–R35 · Earlier rounds

**0.11.0 · R22 and R23.** See [grouped queue views](INTEGRATIONS.md#grouped-queue-views) for the implemented interface. R24 adds duplicate advisories and R25 adds [opt-in session rotation](OPERATIONS.md#session-fairness). R26 adds read-only [session I/O](INTEGRATIONS.md#live-session-io). R27 adds [installation inventory and handoff](OPERATIONS.md#installation-ownership-and-handoff) with local formula evaluation only. The [implementation ledger](#implementation-ledger) records what has actually shipped or passed validation. See the [eight-project comparison](COMPARISON.md) for the design choices and [future evaluation](COMPARISON.md#future-evaluation) for the measurement protocol.

| Round | Operator question | Intended outcome |
| --- | --- | --- |
| [R22](#r22--capture-provenance-at-enqueue) | Who submitted this job, and how do we know? | Private evidence captured at submission |
| [R23](#r23--aggregate-and-filter) | What belongs to my session? | Consistent filters and totals across CLI, TUI and MCP |
| [R24](#r24--warn-about-possible-duplicates) | Is someone already doing similar work? | Advisory matches between distinct tickets |
| [R25](#r25--optional-fairness-and-bounded-waiting) | Can one busy session monopolize the queue? | Optional fairness with a bound on overtaking |
| [R26](#r26--attribute-io-by-session) | Which session is generating I/O? | Read and write deltas with explicit coverage |
| [R27](#r27--homebrew-and-onboarding) | How do I install and upgrade once? | One installation owner and a guided Homebrew path |
| [R28](#r28--detached-build-reservations) | Can a detached build wait on its own parent? | Reuse a verified grant or explain why the child cannot run |
| [R29](#r29--local-job-labels) | Who started each job? | Visible origins and optional private names |

## R22 · Capture provenance at enqueue

Today a submission can carry a source, digests for the terminal, parent and workspace, and a degraded flag. Live process observations provide separate clues. Preserve the evidence available **when the ticket is created** so later changes to the shell, branch or process tree cannot rewrite its origin.

* Record agent and launcher independently. A coding agent can run inside Herdr, Orca or a shell. A terminal can host multiple sessions, and a session can change terminals. A parent terminal is not proof of an agent session.
* Keep project, worktree and branch distinct. Capture the branch at submission when available. Detached HEAD, unavailable Git and conflicting sources must remain distinguishable. Attach a source and confidence to **each field**. Distinguish direct local evidence, client declarations, inference and unknown. Never turn attribution into authorization.
* Use separate, host-salted digests for identifiers and allowlisted labels for tools. Never persist raw paths, branch names, session handles, command arguments, environment values, prompts, transcripts or output. Keep lookups local and time-bounded. Preserve the original degraded flag and legacy digest semantics.
* Give each entity a short, typed display alias such as `S-7K` for a session, `T-2F` for a terminal and `W-9M` for a worktree. Derive these locally from separate digests. Extend colliding prefixes and never use a display alias as an identity key. Let the operator optionally assign local nicknames to digests without recording the underlying names, paths or IDs.
* Allow ephemeral lookups for the local interactive view only. Check ownership, host and the matching worktree digest before displaying a current label. Reject control characters and stale or ambiguous matches. Drop lookup results when the view closes. Never fill in missing enqueue evidence from a later lookup.
* Version optional IPC fields and migrate the database transactionally. An old client or record supplies only what it actually knew. Leave new fields unknown. Preserve host identity, tickets, phases, events and cursors. Test rollback using a stopped private backup.

**Acceptance.** Use synthetic fixtures with two agents behind one launcher, two sessions in one terminal, one session across terminals, two linked worktrees and a branch switch after enqueue. Repeat with conflicting and missing evidence. Require zero false session merges, unchanged captured fields after restart and zero raw canary strings in storage, CLI, TUI, MCP or logs. Migrate a 0.10 fixture twice and interrupt migration before commit. Compare all original tickets and cursors after recovery.

## R23 · Aggregate and filter

Build one read model over R22. Group by agent, session, project or worktree. Show queued and running counts, reserved bytes and observed tree usage separately. Let users drill down from a group to its tickets and the reason each is waiting. CLI filters include `status --mine` and `history --mine`. Resolve the calling session locally. If ambiguous, explain why and return no matches rather than widening the query.

Keep **managed** reservations and **observed** external trees in separate sections. Exclude known wrappers and managed descendants from external totals. Show uncertain ownership separately and never add RSS to reserved bytes. Carry sample age, partial coverage and unknown values through CLI JSON, the TUI and host-pinned read-only MCP. An MCP server must not assume its own terminal identifies the caller. Filters narrow views and grant no additional access.

### Job detail design at 80 columns

Synthetic example for the local TUI. The arrow reads **agent → launcher**. All aliases are invented. The job was enqueued on one branch and the same worktree has since switched to another.

```text
#42  typecheck     QUEUED    Managed     Request 5 GiB
Claude Code → Herdr Core     Session S-7K     Terminal T-2F
Project P-3Q    Worktree W-9M    Branch at enqueue B-4A
Waiting for memory     3 GiB available after the protected margin
Current branch B-8N    Local lookup only
Agent declared · medium confidence    Launcher verified · high confidence
```

At 80×24, keep the first four lines visible together. Move optional live context and per-field evidence into scrollable detail before truncating a blocker or merging labels. Preserve text labels without color. If the enqueue branch is unknown, show `Branch at enqueue unknown` even when the current branch resolves. Keep user nicknames and live labels out of machine-readable output, logs, exports and MCP. MCP returns only allowlisted categories, opaque host-scoped references, confidence and aggregate measurements.

**Acceptance.** Replay two sessions, three managed tickets, one external tree, one wrapper and a reused PID. Require exactly three managed tickets and one external tree on every surface, zero duplicates across pages and matching filtered totals. Test ambiguous identity, stale samples, wrong-host queries and mutation attempts. Exercise drill-down and filter reset in 80×24 and 120×36 PTYs with and without color. Check cell widths with long Unicode nicknames and colliding aliases. Require all four essential lines to fit without wrapping at 80 columns, distinct enqueue and current branch labels after a switch, and zero local nicknames or resolved names in MCP responses.

## R24 · Warn about possible duplicates

Request-ID replay protection and verified nested reuse already exist. Compare **different tickets** using a short-lived, host-keyed fingerprint of a recognized workload, project, worktree and relevant inputs. Scope comparisons to active or queued candidates. Explain uncertainty when inputs or the working tree may differ. Never expose the input text. A warning must leave both tickets, reservations, outputs and exit codes independent.

**Acceptance.** In a labeled trace, warn on identical eligible pairs and count false positives and misses for changed flags, branches, dirty inputs, different worktrees and missing evidence. Require zero cross-project matches, zero suppressed launches and identical grant order with warnings enabled or disabled. Defer coalescing and result reuse until input equivalence, side effects, cancellation and output ownership have separate guarantees.

## R25 · Optional fairness and bounded waiting

Keep FIFO and existing bounded backfill as the default. Support opt-in rotation among attributable sessions, FIFO within each session and a shared fallback for unknown origins. Publish a maximum number of eligible passes and an aging threshold. At either bound, protect the oldest eligible waiter from further overtaking. Explain passes, elapsed wait and current blockers in `why`. A wall-clock start cannot be guaranteed while capacity is unavailable.

**Acceptance.** Replay continuous arrivals from three sessions with one large waiter and a configured two-pass cap. Require at most two eligible passes, admission at the next safe opportunity once protected, and no bypass of drain, pressure, uncertain work or memory margins. Compare median, P95 and maximum wait per session against FIFO. Verify unchanged default ordering and behavior across restart and cancellation.

## R26 · Attribute I/O by session

Start with read-only accounting. Report interval, unit, source and coverage alongside per-session read and write deltas. Keep logical process I/O distinct from physical storage traffic.

| Platform | Proposed evidence | Boundary |
| --- | --- | --- |
| Linux | Per-thread logical bytes in verified process trees | Select one source per tree. Missing delegation, access denial or a shared scope limits attribution. |
| macOS | Native process disk counters on Apple Silicon | Publish only validated fields. Mark unsupported metrics unavailable and document differing semantics. |

**Acceptance.** Feed deterministic counter traces on both platforms. Cover overlapping trees, short-lived children, PID reuse, resets and permission failures. Require exact sums for complete traces, no negative or duplicate deltas, and explicit partial or unknown coverage for every incomplete trace. Measure sampling cost and missed intervals. Do not infer disk pressure from bytes alone or enable I/O throttling in this round.

## R27 · Homebrew and onboarding

Evaluate a Homebrew formula alongside the existing release installer. Before offering changes, identify the active executable, installation owner, competing PATH entries, shims, service target and automatic updater. Send upgrades and removal to the owning installer. If ownership conflicts, show a migration preview and stop until the user chooses. Preserve private state and make agent setup a separate opt-in step.

**Acceptance.** In temporary homes with simulated package managers, exercise clean install, repeated setup, both migration directions, interrupted upgrade, rollback and uninstall. Include paths with spaces, symlinks and two existing binaries. Require one effective executable, at most one service and one updater, unchanged queue identity and history, and zero writes to foreign files. Verify preview makes no changes. Publishing a formula requires a separate release decision.

---

## R28 · Detached build reservations

Follow [the Playwright and Vite runbook](OPERATIONS.md#playwright-and-a-detached-vite-build)
when the web server starts in a new session. Check live ancestry before
queueing, persist verified extra groups before reuse and reject oversized
children with both sizes. Keep independent submissions eligible for normal
scheduling. An uncertain group blocks release and recovery.

## R29 · Local job labels

Show submission evidence on the main dashboard. Support preview, naming
and removal by ticket with [local names](INTEGRATIONS.md#local-names).
Keep names out of machine output and admission logic.

## R30–R34 · Adaptive sizing and visibility

* R30 sets the initial reservation using static hardware and slot limits.
* R31 uses early evidence from this project and host in Reduce mode.
  See [project reductions](CALIBRATION.md#project-reductions).
* R32 identifies external JavaScript builds and per-agent coverage gaps.
* R33 records queue, grant and completion times, cancellation reasons and
  bounded blocker history for each retained ticket.
* R34 shows wait percentiles and measured concurrency in the CLI and TUI.
  See [history and coverage](OPERATIONS.md#history-and-coverage).

## R35 · Launcher coverage and terminal readability

Identify mixed PATH coverage, preserve verified launcher priority and
show readable checkout names and platform-specific host metrics.

# Implementation ledger

Start each round from the previous accepted milestone. Record tests, platform, evidence and unresolved limitations for each. Check off only verified behavior.

- [x] **R0 · Contracts and simulation.** Bootstrap Rust 2024, reproducible toolchain, lockfile, Linux and macOS CI. Define typed policy input, decisions and reasons. Reproduce three competing builds against synthetic traces. Document a repeatable comparison with ATS and aq. No benchmarks on shared hosts.
- [x] **R1 · Local execution on both platforms.** FIFO policy, single host daemon per user, IPC versioning, durable grants, run, doctor, plan, status, why, wait, drain, cancel. Implement native Linux and macOS measurements in separate tasks after agreeing the interface. Check 100 concurrent lightweight requests with zero overlap for exclusive grants. Two isolated daemons must make independent progress.
- [x] **R2 · Failure containment.** Descendants, nested execution, signal handling, stale permissions, recovery and idempotence. Linux systemd user scopes with verified limits, macOS process identity and explicit advisory limits. Docker external reservation. Simulate lost clients and daemon restarts. No OOM tests outside disposable environments.
- [x] **R3 · Agent integrations.** Shared skill, Herdr Core attribution on both machines, optional Herdr TUI adapter when detected, Orca workspace resolution, read-only MCP over stdio including SSH examples. Exercise missing tools, stale handles, host mismatches, redaction and event deduplication.
- [x] **R4 · Calibration.** Per-host profiles, dry-run estimates, bounded history, cold/incremental separation. Compare to fixed FIFO on identical traces and document errors before enabling adaptive admission.
- [x] **R5 · Operator experience.** Ratatui view, diagnostics and opt-in command adapters with nested execution tests. Preserve shell semantics and mise. Measure overhead.
- [x] **R6 · Release readiness.** Linux and macOS end-to-end gates, compatibility matrix, install/uninstall and rollback docs, CLI examples, threat model, packaged artifacts and validation of reproducible checks. Prepare release locally without publishing or deploying.

- [x] **R7 · Web builds and launch reliability.** Classify one-shot JavaScript and Compose work, extend shell adapters and calibration, exercise bounded queue stress, harden macOS launch and pressure handling and validate Herdr Core address identity.

- [x] **R8 · Private distribution and operator setup.** User-local packages, offline lifecycle, explicit integrations, user services and a read-only dashboard with a synthetic demo.

- [x] **R9 · Puffkip.** Rename the product, protect legacy queues, add the pufferfish to the read-only dashboard and enable manual artifacts on the public repository.

- [x] **R10 · Public release installation.** Pin the bootstrap to the packaged version and gate public releases on manual dispatch, exact tags and verified assets.

- [x] **R14 · Herdr coverage and pressure diagnostics.** Launch new agents with verified shims, distinguish external build trees from managed work and show observed coverage and swap recovery in doctor and the dashboard.

For each Rust milestone run formatting, Clippy with warnings denied and the workspace tests. Use platform CI for native coverage. Distinguish skipped tests and pending CI from passing results.

## R0 evidence

Rust 1.94.0 on macOS arm64 passed workspace formatting, Clippy on all targets with warnings denied and 12 locked tests. FIFO grants at 0, 100 and 200 ms shifted by 100 ms under temporary unrelated load. No grant at 913 MiB. Replay retains grant evidence but omits wait history. See [comparison protocol](COMPARISON.md) for unmeasured baselines. Hosted CI passed on Ubuntu and macOS for 1bd9bf9.

## R1 evidence

Rust 1.94.0 on macOS arm64 passed formatting, all-target Clippy with warnings denied and 89 workspace tests. Includes 18 Linux fixture tests and 15 macOS sampler tests. Temporary daemons with fake readings handled 100 outstanding sockets in ticket order, with zero overlapping grants in persisted events, and two independent queues held simultaneous grants. CLI tests preserved streams, argument boundaries and exit 23. IPC verified child PID and cancellation. Hosted CI passed on Ubuntu and macOS for d282c72. No live pressure or system limits tested. Snapshot history grows with requests. Uncertain grants block admission pending R2 recovery.

## R2 evidence

Rust 1.94.0 on macOS arm64 passed workspace formatting, strict Clippy and 137 tests. Isolated CLI tests covered signal forwarding, group descendants, nested reuse and upgrade denial, duplicate IDs, daemon restart, disconnected external reservations and audited release. Protocol v2 checks the launch identity and refuses expired registration. Synthetic tests exercised cgroup limits, OOM counters, boot and PID reuse. Real systemd, Docker, OOM and interactive PTY behavior were not exercised. Escaped process groups remain a limitation. Bind failures and uncertain external builds may require operator recovery. Hosted CI passed on Ubuntu and macOS for 520ddd2.

## R3 evidence

Rust 1.94.0 on macOS arm64 passed workspace formatting, strict Clippy and 162 tests. Context fixtures cover Herdr Core and TUI, managed Orca on both systems, Git, stale handles and absent binaries. An isolated MCP subprocess rejected mismatched hosts and mutation, returned consecutive event pages without duplicate sequences, omitted request and terminal IDs, and left daemon state unchanged. Shared skill structure validated. SSH examples only. No live Herdr or remote sessions exercised. Hosted CI passed on Ubuntu and macOS for d457e37.

## R4 evidence

Rust 1.94.0 on macOS arm64 passed workspace formatting, strict Clippy and 179 tests. A synthetic executable verified successful-only observations, mode and host separation, persistence across restart and fixed admission. Calibration retains 32 samples per bucket. The [offline comparison](CALIBRATION.md) found margin breaches of 1904 and 1454 MiB under predicted reservations, so adaptive admission stays disabled. Main-child peak RSS cannot measure simultaneous tree or external builder usage. Hosted CI passed on Ubuntu and macOS for bba20b5.

## R5 evidence

Rust 1.94.0 on macOS arm64 passed workspace formatting, strict Clippy and 198 tests. Both Bash and Zsh passed synthetic shim, nested ownership and cleanup checks. The [adapter measurements](INTEGRATIONS.md#adapter-coverage) include PATH emulation of mise. Shell tests skip absent interpreters. Dashboard tests used an in-memory terminal and checked wrapped scrolling and host pinning. An isolated CLI rejected noninteractive use and recursive shims. Restart tests now wait for a listening socket and passed three repeated runs. Hosted CI passed on Ubuntu and macOS for f1fd6ca.

## R6 evidence

Rust 1.94.0 on macOS arm64 passed workspace formatting, strict Clippy and 198 tests. The native 0.1.0 package passed archive manifest, metadata, byte repeatability, extracted CLI, SHA-256 and temporary-home install and uninstall checks. The [operations guide](OPERATIONS.md) covers compatibility and rollback. The [threat model](THREAT_MODEL.md) records trust and remaining gaps. No live services, cross-version downgrade, signing, publishing or deployment were tested. CI builds disposable native packages after the integration tests on Ubuntu and macOS. Hosted CI passed all checks including native release packaging on Ubuntu and macOS for 7b18039.

## R7 evidence

Version 0.2.0 on macOS arm64 with Rust 1.94.0 passed formatting, strict Clippy and 231 regular tests. The additional bounded CLI test ran separately, completing 100 distinct jobs in 12.65 seconds with up to eight real clients, synthetic readings, 32 MiB reservations and 30 ms sleeps. The persisted events showed exact FIFO and zero overlapping grants. The regular suite also covered 100 outstanding sockets, a delayed authenticated helper, premature gate closure, Bash private-file loading, a closed output stream, both shells, profile isolation, nested reuse and external refusal. See [reproduction commands](INTEGRATIONS.md#r7-command-coverage).

The helper now acknowledges authentication before the parent can release it. This addresses an operator reproduction of macOS ENOTCONN when the parent closed its endpoint before authentication. The gate never retries a launch. Boot identity uses kern.bootsessionuuid. A legacy timestamp mismatch requires independent group absence checks. The macOS sampler reconciles retained notifications with normal kernel readings and low swap for a full calm window. Synthetic regressions cover repeated warnings, missing inputs, stale intervals and the exact boundary. A real R6 trace also reopened after 30 seconds of calm. A permanently stuck warning was not established.

### Operator QA reported during R7

- A macOS debug run with 100 simultaneous CLI clients and an exclusive directory marker finished in 14.91 seconds including preparation. All 100 were unique and FIFO with zero errors or overlaps.
- Small project tests with 512 MiB reservations covered pnpm, TypeScript, build, Vitest, external Docker Compose, cancel, drain, resume, nesting, exit 23 and MCP. Six simultaneous Bash 3.2 and Zsh calls loaded from private files completed in FIFO order with one external reservation.
- Interactive dashboard in a PTY, Orca and Herdr Core 0.1.21 passed. Both parent and child reported non-degraded Core attribution with a parent digest only on the child. Two isolated daemons admitted the same ID concurrently. InsufficientMemory, BehindHead, cancellation and replay without duplication passed.

Linux x86_64 and arm64 musl binaries were cross-compiled locally. Execution of those specific binaries on a VPS is outside this validation. Hosted native CI checks both operating systems. Reservations remain conservative by default. Local CPU and memory saturation, live OOM and deployment are outside the test scope.

## R8 evidence

Version 0.3.0 on macOS arm64 passed formatting, strict Clippy and 259 regular tests. The additional bounded test completed 100 CLI jobs in 12.47 seconds with at most eight clients. The native archive passed repeat packing, extraction and executable checks. The [operations guide](OPERATIONS.md) covers private Actions downloads, offline install and recovery.

- Real pseudo-terminals at 120×36, 104×28 and 80×24 showed the complete header. Checks covered RGB and monochrome, diagnostics, help and restoration. Rust snapshots include narrow layouts. Live sample age uses the daemon’s explicit age field. Demo data is synthetic.
- Temporary homes covered offline installation, corrupt checksums, lock contention, updates, modified binaries, rollback, preserved state and edited files. Fake GitHub CLI and service managers exercised private downloads, token redaction and the service lifecycle. An isolated daemon verified the drain guard.
- Operator QA independently confirmed offline installation in a path containing spaces and an ampersand, checksum refusal, idempotent shell, skill and MCP setup, service mocks, a local daemon and uninstall preserving state and shell configuration. PTY feedback drove the second visual pass and final corrections.

No release, tag, deployment, global setup or live service manager changes. Private artifact generation is a separate manual workflow with three independent runners. Linux arm64 smoke testing there uses emulation. Checksums do not authenticate the publisher.

## R9 evidence

Puffkip 0.4.0 replaces Esclusa 0.3.0. Follow the [transition guide](OPERATIONS.md#transition-from-esclusa) separately on each host. A synthetic directory transition retained the host ID, drain flag, ticket and exit code. Temporary fixtures covered legacy state, environment overrides, launchd and systemd definitions and broken symlinks. No legacy data is moved automatically. Custom locations outside the documented checks still require operator verification.

On macOS arm64, formatting, strict Clippy and 280 regular tests passed. The separate bounded queue test completed 100 CLI jobs with at most eight clients in 11.89 seconds.

The 16×6 sprite uses two frames for each of six moods. Animation is independent of host sampling and admission. Captured all six demo states on an 80×24 PTY. RGB and monochrome checks exercised diagnostics, help, quitting and terminal restoration. The wider layouts were checked at 104×28 and 120×36. The README uses a standalone static SVG.

The native archive passed repeat packing, executable smoke checks and checksum verification. Isolated installation checks covered the renamed skill, MCP fragment, shell wrappers, mock services, update, rollback and uninstall.

The public package workflow supports manual builds for Apple Silicon and Linux amd64 and arm64. R9 restricted release publication to private repositories. No deployment or release is part of this milestone.

## R10 evidence

Puffkip 0.4.0 retains the Rust CLI and embeds the public installer. The archive build checks the installer pin against Cargo. Isolated tests cover anonymous downloads, explicit versions, truncated input, malformed checksums, minimal offline PATH, GitHub CLI fixtures and rollback. Synthetic artifacts exercise rejection of a mismatched tag, installer, checksum and unexpected files before staging the eight release assets. The release workflow checks the public repository and tag commit before publication. Local tests do not publish or verify a live release.

## R11 and R12 evidence

Operator QA confirmed two independently managed 0.4.0 hosts. R12 targets 0.5.0. Its local inventory and reversible manifest manage registrations by client and host, optional guidance separately, and links to the shared skill. The checklist includes a separate service preview. Standard and Extended shims use the existing admission and nesting rules. Doctor previews repairs and the dashboard reads coverage on demand.

The coordinator scheduled local Cargo checks, tests, Clippy and native packaging through the installed 0.4.0 CLI, one build at a time with CARGO_BUILD_JOBS=1. The incremental suite used a 1536 MiB reservation. Plan granted it with the original host margin and why confirmed completion on the same host. The successful regular suite peaked at about 470 MiB maximum process RSS on macOS arm64. Workers performed source and fixture work only. No queue identifiers are recorded here.

The first complete local pass included 320 regular tests plus 100 bounded CLI completions with up to eight clients in 15.18 seconds. PTY checks used a private daemon and simulated service managers. A synthetic pnpm build invoked nested tsc under one reservation. An explicit Compose build reached a fake Docker executable once. Ten debug timing samples gave medians of 3.94 ms direct, 5.91 ms via an installed shim and 8.04 ms via shims exec. These are local observations. CI checks behavior without a timing threshold.

Temporary fixtures cover exact R11 adoption, v1 skill ownership, both Codex profiles, inactive profile isolation, missing and edited resources, writable ancestors, reversible instructions and injected transaction failure. Separate operator QA reported four connected Pi tools and OpenCode v2 loading the local entry. Real user services and global agent files are outside automated acceptance.

## Operational acceptance before R13

Three simultaneous local Orca OpenCode workers resolved pnpm through Standard shims in both their natural shells and interactive zsh. The first barrier aborted before submission due to an incorrectly positioned JSON flag. The job count stayed unchanged. After the corrected barrier, each worker ran one offline pnpm build. Each Node fixture hashed 1,401 bytes and waited three seconds. Against 3,132 MiB of reported budget, the synthetic reservations used 59%, 60% and 61%. Three new reservations finished successfully in FIFO ticket order with no overlap. The gap between builds was 515 ms then 521 ms. All clients returned within 11.15 seconds. The scheduler reported capacity and memory blockers, plus head-of-line waiting. No cancellation or margin changes were needed. The test measures admission and shim behavior with synthetic reservations, not physical memory stress.

## R13 acceptance

The 0.6.0 development build resolves stable releases, stages verified artifacts before service maintenance, waits for an idle queue and preserves drain across a managed restart. Daily notice and apply policies are opt-in. The coordinator used the installed Puffkip 0.5.0 queue with one Cargo job, 1536 MiB for incremental builds, Clippy and tests and 2048 MiB for native packaging. Each operation was checked against the same scheduler after completion. Workers handled independent source and fixture changes without builds.

Local macOS acceptance passed strict Clippy and 353 regular tests. A separate bounded run completed 100 CLI jobs with at most eight clients in 13.52 seconds. Temporary homes and simulated downloaders and service managers exercised pinned checksums, stable-version skips, one failed startup followed by restoration, busy waiting, a mismatched manager PID, both admission states, schedule removal and rollback to a real 0.5.0 executable.

Independent macOS QA also confirmed an anonymous GitHub check, a synthetic newer build in a home with spaces, notify to apply transitions, busy skips, a bare update, startup failure recovery and rollback to 0.5.0. No production timer or service was changed by the implementation tests.

## R14 acceptance

Independent Linux ARM64 QA used a disposable container, emulated x86-64 Herdr Core 0.1.23 and synthetic Node tools. Core started without the shim directory in PATH. An unwrapped agent showed missing coverage and one attributed TypeScript tree. An initial false positive came from the supervising shim's argv. After filtering by executable identity, both `pnpm exec tsc -b` and `pnpm typecheck` produced one reservation each and no external alert. A mixed run reported just the unwrapped tree. Three simultaneous launches with synthetic 320 MiB requests showed three covered agents, one running job, two waiting jobs and zero external builds. All three exited successfully.

On macOS arm64, formatting, strict Clippy and 387 regular Rust tests passed. A separate bounded run finished 100 CLI jobs with at most eight clients in 14.25 seconds. The local Herdr fixture used an old PATH, synthetic agents and actual Puffkip shims. Six builds yielded six reservations. Native executable identity and synthetic procfs tests distinguish wrappers from tools with identical arguments. Five demo PTY sessions covered 80, 100, 104 and 120 columns, including monochrome at 80. Render tests check swap in both the main and agent views at 80×24 and 100×28. The coordinator serialized Cargo under the installed scheduler with an isolated PATH, one build job and 1536 MiB incremental reservations. Workers ran no builds.

Pressure tests cover interrupted recovery, strict boundaries and missing measurements without inducing real pressure. macOS argument parsing used fixtures and the executable identity check inspected the test process only. Live third-party agents and existing sessions were outside local acceptance. No scheduler policy thresholds changed.

The hosted macOS install fixture exceeded the Unix socket path limit. Local macOS reproduced the failure during offline update with a 179-byte TMPDIR. Both install and release fixtures passed with that same TMPDIR after anchoring their temporary roots in `/tmp`. The synthetic home names retain spaces and the install case retains punctuation. All assertions remain intact.

## R15 · Resource visibility and Antigravity

On Apple Silicon the coordinator ran formatting, strict Clippy, 408 regular Rust tests, five dashboard PTY cases and the isolated integration and setup scripts under the installed scheduler with one Cargo job and a 1536 MiB reservation. The workers supplied metrics, native parsing and UI changes without running builds. The integrated collector uses a single bounded metadata pass and reads detailed counters only for matching descendants. Linux parsers use synthetic fixtures here. Missing PSI, inaccessible counters and initial deltas stay unknown. Tests use synthetic agents and disposable homes. Real Antigravity connections are outside this gate.

Independent R15 QA on macOS and Linux reported successful Antigravity MCP listing, tree RSS and PTY checks. Both hosted runners exposed a fixture error after disabling Pi while Antigravity was still enabled. R16 checks retention until the last shared skill consumer is removed and preservation of unrelated configuration.

## R16 · Opt-in adaptive queue and 0.7.0 candidate

Two OpenCode workers supplied the persisted configuration and CPU hysteresis. The coordinator serialized validation through Puffkip with an isolated PATH and one Cargo build job. Apple Silicon passed strict Clippy and 435 regular Rust tests. A separate bounded serial run completed 100 CLI jobs with at most eight clients in 15.87 seconds. The adaptive test used real CLI processes and fixed readings. Two 32 MiB requests overlapped, the second reused its own reservation for a child and the 6320 MiB waiter started after both finished. These are synthetic reservations without corresponding allocations. Deterministic tests cover recovery, safety gates and pass limits. Five PTY checks and setup, integration, shim and update fixtures passed.

The isolated policy test used a checksummed 0.6.0 binary in both client and daemon roles. The same temporary queue retained its identity across policy changes, a serial override, rollback and reset. Run `python3 scripts/test_policy.py` after a debug build and supply a trusted 0.6.0 binary as the optional first argument for cross-version checks. CI also runs the offline installation, release and maintenance fixtures. No live service or agent changes are needed.

Apple Silicon release packaging passed with a 1792 MiB reservation. The offline installer explicitly verified skill retention for Antigravity after Pi removal and cleanup after the last client. Release asset checks, simulated downloads, maintenance recovery and SHA-256 verification all passed locally.

Independent Linux QA of `92f6e70` used an isolated home and daemon. A short sleep under `run --scope --mib 128` completed with exit status 0 in a real cgroup. Readback showed 134217728 bytes each for `memory.high`, `memory.max` and `memory.swap.max`. The test did not trigger an OOM event.

## R17 · Local tree learning

Two OpenCode workers implemented bounded statistics and pnpm script detection. The coordinator integrated daemon sampling, explicit controls and separate storage, then serialized checks through Puffkip with an isolated PATH. Apple Silicon passed 446 regular Rust tests and a separate 100-job serial exercise. Five PTY checks, setup, integrations, update and shims passed. Isolated 0.6.0 and 0.7.0 rollback checks used local verified binaries and preserved the host and the 0.8 learning setting.

The regression suite covers low empirical estimates, high outliers, failed and partial rows, profile separation, explicit overrides and clearing or disabling during a running command. Fixed readings and synthetic commands avoid real workload pressure. The empirical estimate cannot lower the automatic baseline. See [calibration](CALIBRATION.md#local-tree-history) for the sampling and confidence limits.

## R18 · Local prevention and recovery

R17 passed hosted Ubuntu and macOS verification. Three R18 OpenCode workers supplied the guard, bounded failure tracker and read-only scope capability checks. The coordinator integrated local IPC, agent guidance, queue selection, timer evidence and scoped recovery. Validation ran serially through Puffkip with temporary state, an isolated PATH and one Cargo build job. Apple Silicon passed strict Clippy and 492 regular Rust tests. A separate bounded serial run completed 100 jobs with up to eight clients in 15.49 seconds.

Tests cover sustained and interrupted pressure, partial scans, PID reuse, direct absence checks, verified counter deltas, cooldown expiry, unrelated admission and absence of automatic retries. A transient child was reaped before checking its native identity. MCP status tests use disabled process scanning and verify the unknown case. Independent macOS QA first reported a blocked external build after exit. The follow-up build showed scoped absence and recovered after calm. Cooldown and no replay also passed. Independent Linux QA found another external compiler still running after the fixture exited. Regression tests cover consecutive builds, status reads every 150 ms and transient plan processes during partial scans. Strict Clippy passed for both Linux musl targets. Local installation, release fixtures, maintenance rollback and package checksum checks passed. Synthetic fixtures exercise scope and OOM behavior without inducing real memory pressure, killing unrelated processes or changing any service.

## R19 · Transactional local storage

Two OpenCode workers supplied the redacted reports and incremental learning storage. The coordinator integrated bundled SQLite schema 1, queue transactions, the downgrade fence and stopped maintenance. Serial Apple Silicon checks under Puffkip passed strict Clippy and 509 regular Rust tests, including transaction fault injection and symlink refusal. Zig 0.13.0 and rust-lld produced static x86_64 and ARM64 musl ELF binaries locally. The Mac cross-build check did not run these binaries. The synthetic migration fixture exercised failed import, a cut before the final rename, the live lock, corruption, schema refusal and 4200 jobs with 16800 events. The test checks a fresh MCP cursor, a stale cursor and continuation. Local rollback exercises used 0.6, 0.7 and 0.8 binaries in isolated homes.

Independent Mac and Linux checks covered 0.6 and 0.8 import, 0.6 export and reimport, daemon failure, offline compaction, corruption, private snapshots and cursor retention with 5600 jobs and 16800 events. Retention can prevent lossless JSON export. The [operator guide](OPERATIONS.md#sqlite-storage-and-downgrade) describes the cutoff, backups and recovery.

## R20 · Project-specific sizing

Two OpenCode workers supplied the bounded project-root search and pure reduction rules. The coordinator integrated the database salt, restricted workload labels, CLI explanations, client checks, sample eviction and explicit opt-in. Apple Silicon passed 532 regular Rust tests with a separate 100-job bounded exercise. An isolated adapter launch matched the plan at 4864 MiB after ten synthetic rows. The next explicit adapter override stayed at 19 MiB. Stopped JSON export and reimport through 0.6, 0.7 and 0.8 disabled reductions.

Independent preliminary Mac and Linux checks used 25 measured synthetic processes per machine. The 5 GiB baseline fell to 4.75, 4.5, 4.25 and 4 GiB after 10, 15, 20 and 25 qualifying runs. Separate projects, restart, failure rebound, off, clear and privacy checks passed. See [project reductions](CALIBRATION.md#project-reductions) for limits.

The R19 Ubuntu maintenance fixture outlived its four-second sleep during archive verification. The replacement holds the child behind a bounded release file, checks the original binary, service trace and live child during the no-wait refusal, then releases only after the simulated manager observes the waiting update. Local maintenance verification passed.

## R21 · Live Settings in 0.10.0

Two OpenCode workers supplied the Ratatui editor and isolated PTY fixtures. The coordinator integrated local authenticated settings requests, live CLI policy writes, a guarded reload, schedule controls and setup access. The daemon owns the revision and serializes changes with admission. Lowering the limit preserves active reservations. Changes to CPU thresholds or mode on an initialized meter require a fresh calm window. The memory margin stays read-only. Demo saves are simulated and MCP remains query-only.

Local Apple Silicon validation ran serially through Puffkip in temporary homes. Formatting, strict Clippy, 504 library tests, 47 integration tests and a separate bounded CLI queue run passed. Tests covered stale revisions, changed files, a mismatched host, failed SQLite writes with both files restored, invalid reload, two live grants reduced to one slot, a waiting third grant and drain. The Settings PTY suite checked live apply, discard, stale save, reload, preview screens, terminal restoration and a read-only demo. A 0.9 daemon rejected live edits safely and an old client could write a policy for explicit reload. Older 0.6–0.8 interoperability fixtures also passed.

Independent preliminary macOS and Linux QA covered 80, 100 and 120 columns, live changes without a new daemon PID, persistence of seven fields, rollback on SQLite failure, setup cancellation and off → notify → apply → off with simulated user managers. No live scheduler changes were required. Files and SQLite have separate durability boundaries. See the [recovery instructions](OPERATIONS.md#live-settings-in-010).

The native Apple Silicon archive passed offline install, update, rollback, release asset, checksum and maintenance fixtures. Linux x86_64 and ARM64 musl release builds used Zig 0.13 and bundled SQLite. Both produced static ELF binaries. Native Linux execution remains a separate QA step. The final package and cross-build pass used one 1792 MiB reservation with one Cargo build job. No releases or tags were created.

## R22 evidence · enqueue provenance

Two OpenCode workers supplied the local Git reader and collision-aware alias utilities. The coordinator integrated the launcher environment, per-field evidence, versioned attribution, additive database migration and `origin` command. New submissions retain salted references and old records remain unchanged. A provider session takes priority over an Orca fallback. Git alone leaves the launcher unknown.

Apple Silicon validation passed formatting, strict Clippy, 523 unit tests, 47 integration tests, the database fixture and the [origin smoke test](../scripts/test_origin.py) with both a 0.10 binary and a generated fixture. Coverage included interrupted migration, two opens, backup restoration, stable tickets and cursors, linked worktrees, a branch switch, missing and conflicting evidence, lowercase hexadecimal Herdr handles and redaction. The Linux x86_64 musl build produced a static PIE with Zig 0.13. Local heavy checks ran through one Puffkip reservation at a time with a single build job. Interactive current-branch evidence and cross-surface checks follow in R23.

Independent R22 QA passed 13 checks per platform on macOS and Linux. Both CI jobs passed for `8fba5d6`.

## R23 evidence · grouped queue views

Two OpenCode workers supplied the Ratatui browser and MCP tool extension. The coordinator integrated the shared ticket reader, host checks, daemon measurements, pagination and local branch lookup. Session conflicts return no matches for `--mine`, including different providers declaring the same token. A full reference selects a group even when names collide. Read-only MCP requires explicit filters and carries the filtered total on every page.

The [group smoke test](../scripts/test_groups.py) submitted three synthetic tickets in two sessions, checked CLI and MCP pages of two and one with totals of three, rejected mutation and wrong-host requests, and exercised offline history. Four isolated PTYs checked drill-down, reset and restoration at 80×24 and 120×36 with and without color. Synthetic process and read-model fixtures separately exercised three managed roots, one external tree, wrapper exclusion, PID reuse, stale usage, collision handling and partial coverage. Process scans were disabled during the PTY run. No external process fixture depended on a live agent.

Apple Silicon validation passed formatting, strict Clippy, 536 unit tests and 48 integration tests, including the separately invoked bounded flow and the live three-ticket drain fixture. The latter held two tickets behind one grant and verified that only the grant counted toward reserved bytes. The smoke passed with debug and optimized binaries. Settings compatibility used a pre-Settings daemon and origin migration used 0.10. Offline install, release validation, maintenance, rollback and checksums passed. Heavy checks ran serially through Puffkip with one Cargo build job. Zig 0.13 produced an x86_64 Linux musl static PIE for independent native QA.

Independent R23 QA passed 18 checks per platform, including SQLite, branch changes, four PTY combinations and MCP pagination. The macOS CI Settings fixture later timed out searching for a contiguous word in a differential repaint. The fixture now requests a full redraw and verifies the configured mode is off. The complete Settings smoke passed locally with the same product binaries.

A second differential repaint in native Linux QA affected the mode label. The fixture now reconstructs the terminal grid across cursor movements and split UTF-8 writes instead of relying on forced redraws. All three Adaptive transitions require the mode row and an unsaved-change indicator. Settings and group PTYs passed locally with both debug and optimized binaries. Use `python3 scripts/test_settings.py --binary PATH` for native checks.

The final Settings fixture synchronizes navigation on the selected row, panel title and footer, distinguishes Review from preview and resolves the daemon binary at call time. Twelve local preview cycles passed, including ten consecutive optimized repetitions. Three additional optimized passes each covered live save, stale rejection and Esc discard. Independent Linux QA with a separate terminal emulator confirmed the underlying transitions.

R23 CI passed on Ubuntu and macOS at `9da53ac`. Native QA confirmed the final script and five additional preview repetitions per platform.

## R24 evidence · advisory duplicate detection

One OpenCode worker supplied the private matcher and another supplied the two-client integration test. The coordinator wired live reply copies and CLI, dashboard and grouped views. No scheduling or launch decision reads the index. Freshness ends after five minutes, and the index retains at most 160 entries.

In the eight-pair synthetic trace, the identical pair warned. Changing the project, flags, branch, checkout or workload produced five correct negatives and zero cross-project matches. Against actual input equivalence there was one deliberate false positive after a dirty edit and one miss with missing evidence. These are fixture counts, not measured production rates. The warning explicitly allows for unobserved inputs.

Apple Silicon passed formatting, strict Clippy, 544 unit tests, 49 integration tests and the origin, group and duplicate smoke scripts. The bounded stress case runs separately in the batch gate. With advisories on and off, two independent clients retained FIFO order, independent streams and exit codes. The fixed-sampler test observed 0 and 7. The native fake-tool smoke observed 7 and 9 with no suppressed launches or persisted warning field. Heavy checks used serialized Puffkip reservations.

Independent R24 preliminary QA also exercised two sessions, changed arguments and a second worktree. The four invocations returned 0, 17, 0 and 0 independently.

## R25 evidence · bounded session rotation

One OpenCode worker implemented policy configuration and one implemented the pure selector and replay. The coordinator integrated selection, live and offline policy edits, decision evidence, dashboard and CLI output, restart handling and smoke tests. Rotation defaults to off. The selector prioritizes previously unseen sessions and then the least recently served session, preserving eligible FIFO within each session and one shared fallback lane.

The deterministic replay in `src/rotation.rs` submits a large A ticket at time zero with two seconds of service. It first fits at 3 s. Fourteen smaller tickets arrive one per second starting at zero, cycling B, C, A with one second of service each. The replay compares strict FIFO against rotation with two passes, a 60 s aging threshold and small jobs allowed to backfill. B and C each pass the large ticket once. At 2 s no third ticket can pass. A starts at 3 s. These five waits per session describe this synthetic trace only.

| Session | FIFO median / P95 / max (s) | Rotation median / P95 / max (s) |
| --- | --- | --- |
| A | 5 / 5 / 5 | 5 / 5 / 5 |
| B | 5 / 5 / 5 | 2 / 2 / 2 |
| C | 5 / 5 / 5 | 2 / 2 / 2 |

Fixed readings covered shared unknown origins, cancellation of an earlier ticket, memory limits, disabled backfill, CPU closure and recovery, pressure, drain and uncertain work. The isolated daemon test changed maximum concurrency with and without a mode flag, returned to serial, restarted with saved rotation, and counted two passes before granting the protected ticket. A second restart cancelled the outstanding queued request and retained the uncertain grant as a blocker. No command was replayed.

The native smoke in `scripts/test_fairness.py` ran five 32 MiB requests per case. Serial FIFO, zero passes and the one-second age barrier produced A1 A2 B1 C1 A3. Two passes with a 60-second threshold produced A1 B1 C1 A2 A3. The coordinator ran formatting, strict Clippy, 557 unit tests, 50 integration tests and a separate 100-client fixture in batches of eight on Apple Silicon. Heavy checks ran serially through Puffkip.

The 80-column live Settings test switched from serial to adaptive and verified that one pass and a 42-second threshold remained in both the running and saved policies. Additional checks passed for legacy policy files, PTY restoration, stale edit rejection, SQLite, origin, grouped MCP queries, integration management, offline installation, release assets, mocked downloads and maintenance rollback. No real service or release was changed.

Both duplicate and rotation smoke scripts passed against the optimized Apple Silicon binary. The Linux x86-64 musl build cross-compiled with bundled SQLite and was checked as a static PIE. Cross-compilation does not exercise the Linux runtime.

Independent QA for R24 and R25 passed 29 checks on each platform, including cancellation-independent launches, interactive settings, restart and two-pass protection in `why`. [The batch workflow](https://github.com/scastanoh21/puffkip/actions/runs/50227783761) passed Ubuntu and macOS at `d8e4b4e`.

## R26 evidence · live session I/O

Two OpenCode workers supplied the native counters and endpoint attribution. Integration added stable Linux thread sets to avoid counting reaped child activity again and passed the full Darwin V2 structure address to the kernel. A tree uses one source. The nearest verified root owns each observed member. Aggregates reject mismatched sample windows.

Synthetic tests exercised exact sums, real zero versus unknown, overlapping and ambiguous roots, PID and thread reuse, new and vanished children, ownership transfer, denial, overflow, resets and stale gaps. The Apple Silicon smoke ran a single 48 MiB reservation with a temporary reader/writer. The first five distinct valid intervals showed 4,605 µs median and 5,277 µs maximum shared scan cost, zero rejected intervals and up to 81,920 attributed write bytes in an interval. This measures the whole usage scan on one fixture. Linux logical bytes and Darwin disk bytes are intentionally incomparable. Invisible short-lived children remain a blind spot.

A repeat after the demo changes measured 7,615 µs median and 11,790 µs maximum across five intervals, again with zero discarded intervals. Strict Clippy, 575 unit tests, 50 integration tests, the grouped PTY and MCP suite and all four fairness orders passed locally. The separately gated stress case runs in the batch suite.

## R27 evidence · installation ownership and rollback

Two OpenCode workers supplied inventory and local formula generation. The coordinator integrated the [handoff preview](OPERATIONS.md#installation-ownership-and-handoff), stable opt links, setup and owner checks, and explicit removal of managed integrations. Discovery covers the current executable, user release link, PATH and declared Homebrew prefix. Definitions describe configured targets. They cannot establish which process a manager currently runs.

Independent macOS QA reproduced an offline rollback that switched the link successfully but left 0.10 unable to read saved session fairness. The candidate now checks compatibility before changing admission or links. With a simulated service manager, rejection kept the manager trace, PID, drain state, active and previous links and saved policy unchanged. With a real 0.10 binary in temporary state, explicit `policy set --no-fair --yes` preserved CPU, concurrency and backfill settings and allowed startup. Independent macOS QA confirmed the offline fix.

One parallel local run timed out during the restart in `estimates_survive_restart_and_never_change_fixed_admission`. Cleanup reported `WouldBlock`. The serial repeat passed 586 unit tests, 50 integration tests and a separate 100-client flow in batches of eight. Formatting, strict Clippy, PTY checks, installation, archive checksums, release validation, failed-start recovery and bounded maintenance passed under serialized Puffkip reservations.

After the full gate, a separate `cargo test --locked --test local -j1` with default test parallelism passed all 30 enabled cases in 19.46 seconds, including the restart. The only ignored case was the separately exercised bounded flow. The initial failure did not recur. Its cause remains unconfirmed.

The optimized Apple Silicon smoke captured five I/O intervals with zero missed, median 5,257 µs and maximum 7,582 µs. A temporary release-to-Cellar-to-release handoff preserved host identity, ticket history and foreign files across competing paths, repeated setup and an interrupted opt link. Formula tests passed 524 checks with a local Ruby stub. A formula generated from the native archive passed Ruby syntax validation. No real Homebrew installation or publication was exercised. The x86-64 Linux musl binary was cross-compiled for independent native QA.

Independent Linux QA found that the onboarding fixture inherited umask 0002 and left group-writable parent directories after removing its mock definitions. The inventory correctly refused to trust them. The fixture now creates each private component with mode 0700, deliberately sets the empty definition directory to 0775, checks conflict and unverified updater status without writes, then restores 0700 and checks recovery. The complete Apple Silicon fixture passed under both 0002 and 0077. Production permission checks and candidate binaries are unchanged.

Independent Linux QA passed 41 checks under 0077, including two jobs in one I/O session and real downgrade. Under 0002 the separate offline rollback fixture created writable installation parents and correctly hit the ownership guard first. It now creates and verifies all four directories at 0700. A single queued Apple Silicon run passed the I/O, formula, onboarding and rollback scripts under both masks, including both simulated and real 0.10 targets. CI repeats the four scripts with both masks in subshells using the simulated prior target.

Independent QA passed 41 controls on each platform with the corrected fixtures. Ubuntu CI then exceeded the setup PTY's 2.5-second manager polling window. The log did not establish the underlying delay. The fixture now checks for zero manager calls before consent, drains the PTY while waiting up to 30 seconds for an actual simulated start command and reports child exit, manager trace and PTY tail on failure. The separate integration confirmation and nested reservation checks remain. Setup passed in debug with both masks locally, followed by the update suite. The update harness has a separate 25-second command timeout and no equivalent manager polling loop.

## R28 evidence · detached groups

The serial fixture in `scripts/test_detached.py` reproduced a second ticket
and a timeout with 0.11.0 on macOS arm64 and Linux x86_64. With the candidate,
the same real shim and synthetic pnpm rejected a 50 MiB build under 30 MiB
before queueing. Under 50 MiB it ran exactly once with one outer ticket.
These scaled tests exercise scheduling, not browser resource sizing.

One initial independent-submission test timed out. Ancestry walks now stop
at processes older than the leader. The duplicate scenario and complete
Rust suite then passed on macOS (591 unit and 52 integration tests), including
a simulated restart with a live detached group. Clippy passed with warnings
denied. No installed policy or binary was changed.

## R29 evidence · dashboard labels

Both macOS arm64 and Linux x86_64 passed the isolated dashboard checks
at 80×24 and 140×40, including preview, apply, removal during refresh,
unchanged origin JSON, grouped MCP privacy and rejection of missing tickets.
A compact snapshot initially clipped an existing job name. The revised
row reserves extra cells only for long tickets or memory values. A launcher
lookup sometimes returned declared rather than verified Orca evidence.
The test checks the corresponding confidence and unchanged submission record.
The grouped PTY suite and detached server regression also passed on both hosts.
Local Rust checks passed 597 unit and 52 integration tests, formatting and
Clippy with warnings denied. Tests used synthetic origins and temporary homes.

## R28–R29 release verification

The detached Vite fixture exposed a race in macOS CI when an exit message
arrived before a child group stopped. Retain the reservation and recheck
for up to three seconds, then return an explicit error and keep uncertain
ownership. [Both CI platforms](https://github.com/scastanoh21/puffkip/actions/runs/50573815392)
passed, including a parent-first exit fixture. Verified the three native
archives and the [0.12.0 release](https://github.com/scastanoh21/puffkip/releases/tag/v0.12.0).
Local upgrades on Apple Silicon and Linux x86_64 retained policy, integration
settings, existing tickets and events. SQLite integrity checks passed.

## R30–R34 verification

Use `cargo test --locked --workspace` for reservation floors, early history,
wrapper classification, managed exclusions, cancellation, legacy migration
and clipped concurrency. The local protocol suite checks a disconnected
waiter and a requested cancellation independently. Run
`python3 -B scripts/test_performance.py target/debug/puffkip` for the
isolated adaptive plan, explicit override, learning off, terminal toggle
and SQLite fixtures with two overlapping jobs. The history starts on
upgrade. Earlier tickets do not contribute invented timing data.

## R35 verification

Three independent workers covered observation, native pressure and
launcher tests. The coordinator integrated the terminal, local checkout
names and verified shim directory command. The first run exposed an
unrecognized context in a legacy diagnostic and a fixture that started
its sample clock before database setup. The corrected group fixture keeps
the sensitive parent separate from the deliberately visible checkout.

Apple Silicon passed 692 Rust tests and the detached Vite fixture. Both
Apple Silicon and Linux x86_64 passed `test_coverage.py`, `test_vitals.py`,
`test_job_labels.py`, `test_groups.py` and `test_performance.py` against
isolated candidate binaries. Coverage includes mock Herdr argument forwarding,
stale PATH priority, an Orca marker with a synthetic process, 80×24 and
140×40 terminal cells, private output, alias removal and grouped MCP.
No active launchers, shell profiles or installations changed.

## R36–R43 verification

Wave 1 integrated R36, R38, R40, R42 and R43a on Apple Silicon. Its evidence
is the workspace suite plus `cargo test --locked --test usage_churn`, which
holds concurrent stable jobs measured through ephemeral child churn, and the
isolated `test_performance.py`, `test_duplicates.py` and `test_fairness.py`
fixtures. CI now also runs `test_vitals.py` and the churn test by name.

R43b on Apple Silicon. `cargo test --lib -- distribution` passes ten
signature tests. They build a synthetic archive whose binary records its own
execution, then drive the embedded bootstrap with fake `minisign` and `gh`
tools on an isolated PATH. A required proof that is missing fails before the
binary runs. A signature that does not verify fails even for an operator and
even when an attestation would pass. A verified minisign signature or build
provenance satisfies the requirement. A checksum-only archive still installs
for an operator. `scripts/package.py` built and smoke-tested a native archive
that contains `CHANGELOG.md`. Action commits were resolved with
`git ls-remote` against the upstream tags named in the workflow comments.

The initial checks used synthetic signing fixtures. See the acceptance
follow-up for real GitHub provenance and Linux scope evidence.

## R44–R51 · Host-local coverage and scheduling

Each batch uses synthetic, isolated state on Apple Silicon and Linux amd64.
Release acceptance is separate from changing a running installation. Compare
the weekly outcomes above after rollout. Short fixtures prove behavior only.

| Round | Operator outcome | Acceptance evidence |
| --- | --- | --- |
| R44 | Detect agents and launchers, preview setup or repair, check effective coverage | Synthetic executables, explicit scopes, no unmanaged edits |
| R45 | See which agent sessions have shims and which jobs actually ran | Mixed, missing and unknown coverage plus job attribution |
| R46 | Understand the impact of external builds | Managed exclusions, bounded incident and resource evidence, guard behavior without signals |
| R47 | Size work from relevant project history | Stable learning, failure rebound and dependency changes |
| R48 | Adapt concurrent admission below an explicit ceiling | CPU, pressure, memory, history and serial invariants |
| R49 | Understand queue delay and the missing resource | Bounded estimate, evidence quality and honest unknown values |
| R50 | Navigate Overview, Jobs, Agents, Learning, History and Settings | Keyboard flows, narrow and wide layouts, preserved shortcuts |
| R51 | Compare utility, delays and resource use | Windowed statistics, legacy data, privacy and incident counts |

### R36–R43 acceptance follow-up

The initial Apple Silicon workspace run passed 767 tests. A patch-upgrade
fixture was pinned to an earlier minor version. Deriving it from CURRENT
restored both CI lanes (50702320068). Candidate artifacts from 50701957421
passed archive checksums, coverage, duplicate, fairness, performance, job
label, vitals, group and detached fixtures on Apple Silicon and Linux amd64.
On Linux, the isolated live scope harness read back all three 128 MiB
limits and child membership, then observed one kernel OOM kill and one
matching scope_oom incident. The clean control produced no incident.
The harness now avoids blocking on a live daemon's stderr, calls the
actual incidents CLI and keeps the observer alive through systemd cleanup.

Review changes cover nonoverlapping reclaimable pages, retained p90 floors,
removed cgroups, incremental bounded IPC frames, tool coverage compatibility,
MCP agent filtering and fresh dashboard vitals between process scans.

The reviewed 0.15.0 commit passed 783 Rust tests plus the bounded queue
test, CI 50703468291 and packages 50703469868. Both hosts repeated all
eight isolated fixtures. The 128 MiB control and OOM checks also passed on
Linux after review. One macOS release runner encountered a transient
WouldBlock during synthetic restart. Five concurrent restart cases passed
five iterations locally with the bounded lock retry in the next candidate.

### R44–R46 acceptance

The 0.16.0 candidate passed 802 Rust tests, workflow 50706522696 and
packages 50706524249. Nine isolated fixture groups passed on Apple Silicon
and Linux amd64. The agents fixture now creates private directories even
under umask 0002. Setup previews default to manual. Project activation uses
shared user shims but changes neither shell startup nor MCP configuration.
Coverage separates PATH evidence from observed starts. The external ledger
retains 512 episodes. Observation alone does not block admission.

Published 0.15.0 and 0.16.0 archives and installers passed all four checksum
and GitHub workflow attestation checks per version. The 0.16.0 tag CI passed.
A separate macOS run exposed a race between socket availability and salt
creation. R47 now opens the listener after database initialization and recovery.

### R47–R49 acceptance

Commit 2b0843b passed 819 workspace tests on Apple Silicon. Packages
50708957738 passed eleven isolated groups each on Apple Silicon and Linux
amd64, including policy, dependency generation changes, stable project
totals and decision evidence. The policy test originally assumed an
adaptive host always had three effective slots. Commit 369216c changes
only that test, requiring the configured maximum, a bounded effective
limit and a controller explanation for reductions. Serial still requires
exactly one slot. The launch fixtures now wait for a connectable daemon
instead of observing an intermediate migration file.

### R50–R51 implementation

The six-page dashboard preserves direct shortcuts and the editor's
confirmation path. A synthetic PTY checks forward and backward navigation
and a job detail round trip. The utility report uses the same read
transaction as the timeline and external counts. Synthetic tests exercise
missing schemas, incomplete timings, malformed fields, overlapping short
project codes and window boundaries.

### Release acceptance through R51 · 2026-12-20

| Version | Commit | macOS and Linux CI | Candidate packages | Isolated fixture groups per host |
| --- | --- | --- | --- | --- |
| 0.15.0 | 2c92f53 | 50703468291 | 50703469868 | 8 |
| 0.16.0 | 6a51e4a | 50706522696 | 50706524249 | 9 |
| 0.17.0 | 369216c | 50709531881 | 50708957738 | 11 |
| 0.18.0 | 318ff45 | 50709913265 | 50709915505 | 11 |

All four releases passed SHA-256 checks and GitHub workflow provenance
verification for the installer and all three archives. Each published
Apple Silicon and Linux amd64 executable matched the SHA-256 digest of
the corresponding executable exercised on the two validation hosts.
Linux arm64 was packaged and verified without a native host exercise.

The last workspace run passed 832 tests. The bounded queue test runs
separately in CI. The final host fixtures covered agent coverage,
duplicates, fairness, performance, job labels, vitals, groups, detached
children, scoped agent setup, admission and tab navigation. The tab
fixture checks a real local job, the selected detail, forward and reverse
navigation, attributed utility counts and absence of private canaries.

All host tests used isolated state. Running installations and policy
remained unchanged. A week of post-rollout measurements is still needed
to assess the outcome metrics.

## R52 · Peak RSS outside classified profiles

The local usage tracker retains each active ticket's largest positive
process-tree RSS sample until completion. This uses the existing scan
and timeline column. It never creates training samples, alters admission
or substitutes a Docker client for external work. Missing readings leave
the peak and ratio unknown. Timeline peaks are sampled observations and
can miss shorter spikes. The regression exercises unclassified Python
with native scanning enabled and disabled, including restart persistence.

### R52 verification · 2026-12-20

The first stress run exposed a macOS client error after a successful
esbuild exit. An uncertain ticket later reconciled with exit code 0 but
lost its peak. Post-exit permission errors now get at most three retries
of the process-group check. The child never runs again. Persistent failure
leaves reconciliation in charge. On disconnect the daemon records the
sample independently of the ticket's completion status.

Candidate e2028c8 passed 834 workspace tests on Apple Silicon. Packages
50720607554 were checked on Apple Silicon and Linux amd64. Both passed
the native sampling, disabled scanning, restart and wrapper disconnect
fixtures. The disconnect test checks that a measured peak never releases
a live reservation. The client tests cover transient and persistent probe
errors.

Two independent OpenCode sessions per host ran a five-ticket mix of
Cargo, TypeScript, Vite with a Playwright Chromium check and esbuild.
A second four-ticket esbuild burst exercised the CPU gate. Across both
isolated hosts all 18 jobs finished successfully with attributed starts
and measured peaks. The peak simultaneous counts matched the configured
ceilings. No uncertain tickets, rejections or OOM incidents occurred in
the corrected runs. CPU thresholds govern new grants. Already running
compilers may still push host utilization above the threshold.

CI 50720605982 passed on macOS and Ubuntu, including the bounded queue check.

## R53–R56 · Agent coverage, incident identity and reservation feedback

* R53 validates installed links before recommending a PATH refresh. The
  executable-only launcher resolves programs at generation and checks shims
  again at startup. Existing processes keep their inherited environment.
* R54 retains up to 512 confirmed identities in memory for 60 seconds after
  last sighting. Distinct roots and reused PIDs remain separate. A known
  launcher label can supply missing external attribution. The cache is local
  to one daemon lifetime and never merges historical rows.
* R55 advances Reduce twice as fast when all retained measurements are
  trusted, at least five peaks exist and max is at most 115% of min.
  Stable samples reach the same target at seven instead of ten. Apply,
  explicit requests, high-water marks and class floors are unchanged.
* R56 groups missing and broken PATH reports by agent. The e panel keeps
  individual processes and short host-salted session labels where supported.
  Selected jobs show current tree RSS relative to the reservation and
  actionable wait reasons. Missing evidence stays unknown.

### Verification · 2026-12-21

Candidate 194e978 passed formatting, strict Clippy and 851 local Rust tests.
[CI on macOS and Ubuntu](https://github.com/scastanoh21/puffkip/actions/runs/50827051986)
also ran the explicit bounded queue and native acceptance suites.
[Candidate archives](https://github.com/scastanoh21/puffkip/actions/runs/50827056503)
passed checksum checks on separate ARM macOS and x86 Linux hosts. Both
verified synthetic stale and repaired processes sharing one salted session,
agent setup, admission, tabs, labels, duplicate jobs, vitals and grouping.
Both hosts also passed fairness, performance, detached builds and peak
tracking for 13 checks each. Local macOS pressure delayed the additional
cases. They passed when native admission reopened without policy changes. The new live-label
fixture uses an unprivileged sleeper on macOS and Python on Linux to avoid
platform environment redaction and executable-name restrictions.

## R58–R61 verification · 2026-12-21

Candidate 9671574 passed formatting, strict Clippy and the workspace tests on
Apple Silicon.
[CI on macOS and Ubuntu](https://github.com/scastanoh21/puffkip/actions/runs/50974522423)
ran the same checks and the isolated acceptance scripts, including the new
pseudo-terminal test for Ctrl-Z, Ctrl-C, pipelines and SIGTERM.
[Candidate archives](https://github.com/scastanoh21/puffkip/actions/runs/50974522890)
passed checksum checks. The packaged binary passed the terminal test on
Apple Silicon and Linux amd64. On Linux it also ran a command from a
Bubblewrap sandbox with its own PID namespace, which 0.21.0 rejects.

An earlier candidate with the same storage format opened copies of two real
databases, ran a job, returned to 0.21.0 and came forward again. Both copies
passed the integrity check. The live daemons were not changed.

An independent read-only review of the core found no path that replays a
command or releases a live reservation. Six of its eight findings were fixed.
Two limits remain on macOS. A Docker reservation is not refreshed while it
waits, and it assumes that the engine's own machine is recognized.

The effect on waits is not measured yet. Read it with
`puffkip trend --by policy` once 0.22.0 runs on each host.
