# Threat model

Puffkip is a local coordination control for memory-intensive commands. It reduces overlapping heavy launches on one host and preserves evidence when outcomes are uncertain. It is not a sandbox, a security boundary between processes of one user or a way to enforce arbitrary command policy.

This model describes 0.14.0 and later.

## Assets and trust boundary

Protected assets are host memory and responsiveness, scheduler state and integrity, host identity and event cursors, request attribution and the operator's ability to distinguish finished, failed and uncertain work.

The daemon trusts the operating system, the installing user, the Puffkip binary and the private state directory. Linux and macOS are supported. Socket peer credential inspection returns an error on other platforms.

One user is the security boundary. The daemon authenticates peer UID and rejects other UIDs. On Linux it uses `SO_PEERCRED`. On macOS it uses `getpeereid` and `LOCAL_PEERPID`. The private runtime directory must be user-owned and mode `0700`. The lock and the SQLite database `puffkip.db` are created with mode `0600` and opened without following symlinks. The `state.json` marker is written to a private temporary file and renamed into place. A single lock holder binds the daemon socket and is the only database writer.

All processes of the same UID are trusted peers. They can read or modify scheduler state, policy and learning data, connect to the socket, submit or alter work in their own interest, declare any session, signal jobs, replace the binary and run commands directly. File and socket permissions exclude other users, not a compromised or malicious process running as the same user. Root and platform security controls are outside this model.

## State and metadata

Only job metadata crosses the local socket. Command arguments, environment, working directory, terminal streams and output remain with the client. Since 0.9 the daemon keeps its state in a bundled SQLite database, `puffkip.db`, and commits each change in a transaction with full synchronous writes and secure delete. The database holds the host ID, drain flag, ticket and event sequences, jobs, retained events, launch identities, recovered tickets, incidents, attribution and origin evidence, per-ticket timelines, learning samples and a random per-installation salt. Policy and the prevention preference live in separate `policy.json` and `prevention.json` files in the same private directory. No state file stores argv, environment or command output.

`state.json` is now a fixed compatibility marker, not a snapshot. It records that the JSON queue was migrated and makes JSON-era daemons refuse to start on this directory. Migration commits a staged database and syncs the directory, then writes the marker before publishing `puffkip.db`. Startup refuses a marker that is not a regular file and refuses a database that disagrees with legacy state. Never remove or edit the marker to force startup. Returning to a JSON release requires the stopped `db export-legacy` procedure in the [operations guide](OPERATIONS.md#sqlite-storage-and-downgrade), which refuses unresolved work and gaps that would weaken duplicate protection.

Request IDs are caller-chosen and retained. Treat them as operational metadata. Attribution and enqueue origin store lower-case hexadecimal, domain-separated digests for terminal, parent, workspace, session, project and worktree context, plus allowlisted agent and launcher labels with per-field confidence. Project keys hash the canonical root with the installation salt. These are redacted handles but remain linkable metadata, and anyone holding both salt and digest can test likely paths. Origins never grant launch rights. Private local names and automatic checkout names are shown in the local terminal only and stay out of machine-readable output, MCP and admission. `PUFFKIP_PRIVATE=1` suppresses automatic checkout names.

Per-ticket timelines record queue, start and end times, an allowlisted cancellation code and the last 16 blocker changes. Performance reports reduce them to counts, percentiles and durations per allowlisted code. Tickets, paths and unrecognized codes never appear in report output.

State is expected on machine-local private storage. The host ID is random and identifies persisted state. Never clone a state directory onto another host. Both copies would advertise the same ID and could diverge without a host mismatch.

State confidentiality depends on the user account and filesystem. Same-UID processes and administrators can read it. Physical corruption, an unknown schema version and inconsistent queue counters stop startup. Loss or corruption of state loses reservations and history, and a rebuilt database has a new host ID. Clients must reselect the host and cursors.

## Pressure and admission

Admission is host-local. Linux samples `/proc/meminfo`, PSI, swap-out deltas and cgroup v2 limits. macOS uses native memory accounting, pressure notifications and swap counters. Required readings that are missing, malformed, stale or inconsistent fail closed. The decision function reserves requested memory, protects a margin fixed at daemon startup and respects stricter Linux ancestor limits.

The default is one active heavy operation in FIFO order. Opt-in adaptive admission allows 2–8 slots behind a CPU gate. It can credit recent Linux private dirty memory of an identified local tree against that job's remaining reservation, and it can let a small request pass a memory-blocked head a bounded number of times. Optional session fairness reorders eligible work within a published pass and aging bound. A session is a scheduling hint that any same-user caller can declare, so it can gain rotation priority but cannot bypass drain, pressure, CPU, freshness, uncertainty, cooldown, slot or memory checks. Policy changes are revision-guarded, require confirmation and never cancel or relaunch existing work.

Learning modes change the automatic reservation of future requests:

* `observe` (default) records bounded process-tree peaks without changing reservations.
* `apply` allows guarded host-wide increases.
* `reduce` additionally allows per-project reductions and, in adaptive mode, hardware-aware initial sizing of cold projects from total memory, the margin and the slot count. Floors from retained peaks, resets after failures or partial samples and staged discounts limit the reduction.
* `off` stops recording and applying.

A reduced reservation can still be smaller than an atypical run, so the protected margin can be consumed until pressure readings close admission. Sampled tree peaks can miss short spikes and count shared pages more than once. A same-user process can edit learning data or policy, which falls under the same-UID trust above. Explicit `--mib` values and adapter overrides always take precedence, and no learned value overrides pressure, drain or uncertainty checks. Exporting to a JSON release converts `reduce` to `observe`.

The optional prevention guard samples same-user processes and pauses new grants after confirmed external builds or sustained pressure, and applies a short cooldown to repeatedly failing command identities. It never signals processes, changes swap or services, or retries commands.

These controls coordinate only commands that go through Puffkip. Untracked commands, other users, escaped processes and external builders are not constrained. On macOS all memory limits are advisory. On Linux, memory limits are enforced only with the opt-in `--scope` path, which requires a systemd user manager and cgroup v2 memory controller and verifies the limits and PID membership before launch. Even then, processes that deliberately leave their cgroup or use external services are not governed by the scope. `doctor` reports degraded readings and uncertainty.

## Observation

`doctor`, the dashboard's agents and diagnostics panels, Groups and the prevention guard inspect same-user processes locally through procfs on Linux and libproc and kernel argument records on macOS. Only fixed labels, counts, measurements and redacted digests leave the observer. Raw arguments, environment values and paths stay out of reports. Scans are sampled and best effort. Short-lived, renamed, hidden or detached processes can escape classification, and a partial or unknown scan cannot establish that the host is clear. The scan never reserves memory or signals processes. The dashboard runs its client-side scan every ten seconds, or every second while the agents or diagnostics panel is open. Set `PUFFKIP_NO_PROCESS_SCAN=1` on a client to skip inspection.

Duplicate advisories compare a short-lived, host-keyed fingerprint of recognized live tickets held in daemon memory. A warning never changes reservations, launch order, output or exit codes. Session I/O reports are read-only accounting with explicit coverage.

## Docker

Docker build, buildx build and recognized Compose builds are treated as external operations even when the CLI runs inside a scope. Puffkip reserves the outer operation but cannot constrain or inspect the separate builder. It does not mutate existing Docker state. A failed external build, lost client or incomplete lifecycle record remains uncertain. Recovery records an operator assertion and requires the tracked process group to be absent. It cannot prove that an external builder or escaped process stopped and it cannot stop processes. Docker never receives learned adjustments.

## Identity and host pinning

Daemon replies carry the host ID. Pair each event sequence with that ID. Clients reject a host change during an operation. MCP and read-only queries require the configured host argument and reject mismatches before querying state. A stale host handle is rejected rather than redirected.

Process identity combines boot identity, process start token, PID and process group. Parentage is checked for nested reservations. A binding is accepted only from the authenticated parent of the observed group leader within the grant window. Signal forwarding and recovery recheck process identity to avoid acting on a recycled PID. A boot change clears prior groups. A detached build may reuse a parent grant only after its live ancestry is verified and the extra group is persisted. Same-UID processes can still act outside these protocol checks.

## MCP, SSH and agents

MCP exposes four read-only tools over stdio: status, plan, why and events. Status accepts grouping filters. It has no shell execution, cancellation, drain, settings or recovery tool. Results omit command lines, environment, paths, request names, terminal handles and local names. Grouped results carry only allowlisted categories, opaque host-scoped references, confidence and aggregate measurements. Event pages are reduced to sequence, ticket and phase. Responses are bounded and validated against the pinned host. A replaced or restarted scheduler with a new host ID requires reconfiguration.

SSH examples run Puffkip or MCP on the destination host. A remote MCP server makes no local reservation. SSH authentication and transport are external controls. A failed SSH command has an unknown outcome until the destination scheduler and request are inspected. The repository documents SSH usage but does not implement an SSH transport.

Herdr, Orca and Git integrations provide attribution hints only. Stale handles can degrade attribution. They never grant launch rights. Text is not injected into terminals. The shared skill documents wrapping one heavy command and the hook messages. Agent hooks are opt-in per client. Neither the skill, the hooks nor MCP guarantee that an agent uses the queue.

## Shell adapters and shims

Bash and Zsh adapters and build shims are opt-in. Adapters generate functions for named Rust, JavaScript, TypeScript and Docker forms, leave existing aliases and functions in place and modify no startup files. Shims change PATH only through an explicit managed block or `shims exec`. Both resolve the real executable and refuse recursive execution through Puffkip. Nested reuse requires a verified member of an active parent group that fits the parent reservation. It rejects external Docker reuse, scope upgrades and incompatible requests.

Coverage is incomplete by design. Absolute paths, `command cargo`, custom aliases, unsupported subcommand forms, clients that reset PATH, scripts and subprocesses can bypass the functions and shims. Shell startup files and PATH are user-controlled. Adapters and shims are convenience wrappers, not a security enforcement layer.

## Agent hooks and direct-run fallback

Agent hooks are opt-in for Claude Code, Codex and OpenCode. The hook process reads one shell command as JSON on standard input, parses it locally, looks up bare tool names on PATH and returns a rewritten command on standard output. It reads no files other than PATH metadata and its own executable path. It never stores, logs or sends the command, never contacts the daemon, never executes anything and never writes scheduler state.

The hook does not approve or deny a command. Claude Code receives only `updatedInput`. Codex receives `updatedInput` together with `permissionDecision: "allow"` because Codex 0.179 ignores the rewrite without that value; for Codex it does not skip the client's own approval checks, which run later on the rewritten command. OpenCode's managed plugin sets `invocation.command` from the same hook answer. Client permission rules see the rewritten command, so an existing allow rule written for the original command may prompt again.

Hooks fail open by design. Invalid, malformed or oversized events, unsupported shell syntax, a missing or stale executable, `PUFFKIP_HOOK=off`, and plugin errors or timeouts all leave the command unchanged. The installed Claude Code and Codex hook command discards stderr and ends with `|| true`, because Claude Code treats exit code 2 as a block. The hook is convenience coverage, not an enforcement boundary, and same-user processes remain trusted as described above.

`puffkip run --agent` and build shims run the command directly with a notice when the local scheduler is unreachable, including state ownership and permission errors and a connection that closes before queueing. In that case the command runs outside the queue, without a reservation or memory protection, until the scheduler returns. Set `PUFFKIP_ON_DAEMON_DOWN=fail` to turn the direct-run fallback off for `run --agent` and shims, or disable the hooks with `PUFFKIP_HOOK=off` or `puffkip integrations disable all --hooks --yes`. A run with `--scope` never falls back. Plain `puffkip run` runs directly only with an explicit `PUFFKIP_ON_DAEMON_DOWN=bypass` and only for a missing or refused socket. Once a ticket is queued, an agent run that loses the scheduler exits 75 rather than running the command again.

## Failure recovery

A waiter disconnected before a grant is cancelled. A granted command is never blindly replayed. After restart, queued jobs are cancelled. Running jobs become uncertain unless a non-external, non-scoped job recorded a main exit and its verified group is gone. Uncertain jobs retain reservations, block admission, make `doctor` report degraded state and appear with diagnostics.

`cancel` applies only to queued work. `drain` pauses new admissions while active work continues. `recover` requires the matching uncertain ID, ticket, an explicit verified-stopped flag and an absent tracked group. It records the recovery and cancels the reservation. Operators still need independent evidence that all descendants and external builder work stopped. Recovered request IDs must not be reused. Failed commits are intended to stop the daemon loop so unacknowledged grants are not reused.

## Distribution, updates and setup

Release archives `0.14.0` and earlier are **unsigned**; starting with the R43b release workflow, archives support `.minisig` signatures and GitHub build provenance attestations (`actions/attest-build-provenance`). Unattended `updates apply` refuses any release whose cryptographic signature cannot be verified against the pinned key or `scastanoh21/puffkip` workflow attestation. Manual `puffkip update` still accepts checksum-only legacy archives while failing closed if a signature is present and invalid.

The one-line installer executes the script supplied by GitHub over HTTPS. Its final grouped invocation prevents a partial function body from installing anything. It cannot authenticate the script itself or detect a compromised publisher. Anonymous archive downloads restrict redirects to HTTPS. To pin a version, download the script, archive and checksums, verify them against an independently trusted source and inspect the script before running it. Actions packages expire. An authenticated download through `--repo`, `--run` or `PUFFKIP_REPO` uses the installed GitHub CLI and its credential store and moves trust to that repository or workflow run. Avoid shell tracing, verbose HTTP logging or copying credentials into arguments.

`puffkip update` checks the latest stable public release anonymously, downloads the archive and checksum, and verifies the platform, the SHA-256 sidecar, the archive member and the executable version before any service operation. Compatible busy daemons transfer live sockets and the exclusive lock through exec. The image is an unlinked private file. It includes partially received client frames and must never be logged. Only the installed link and verified previous target are eligible. The probe checks compatibility before the old loop lets go. This does not protect against a malicious release or an abrupt process death. Cold changes require an idle queue and a verified user service. `puffkip rollback` restores the previous verified local binary without rewinding history. These checks protect against corruption and partial installs, not against a malicious release.

Scheduled updates are opt-in. `updates enable --mode notify` only records a version notice. `updates enable --mode apply` installs newer public releases unattended from a daily user LaunchAgent or systemd timer, so anyone able to publish a release under the trusted account can change the binary on that host without further review. Prefer notify mode, or pin explicit versions with `--version` or a verified `--from` archive, where releases need review before installation. Both modes run locally and can check while busy. Incompatible automatic updates skip a busy queue.

The installer streams the exact binary member into private staging, checks version and checksum and switches a stable symlink. A modified binary or foreign link blocks activation. Service definitions, update schedules and shell startup files are powerful user-level configuration. Inspect dry runs before opting in. The setup manifest tracks managed content by digest. Keep that manifest private. A malicious same-user process can still change local tools, configuration or PATH.

## Verification boundaries and residual risks

Automated tests use temporary isolated state and synthetic readings. Protocol checks cover malformed or oversized frames, peer UID logic, version rejection, host mismatch, redaction and event deduplication. Identity and containment tests cover synthetic PID reuse, boot changes, process groups and Linux scope control-file readback. Storage tests cover interrupted migration, the fence, corruption, schema refusal and export refusal. Unit tests substitute service managers and GitHub CLI commands. They do not prove availability of a live user bus, LaunchAgent domain or release.

Operator QA separately exercised Compose, Herdr Core, Orca and the dashboard in a PTY. Live systemd limits, OOM (harness added in `scripts/verify_live_scope_oom.py`) and remote SSH remain to be verified on target hosts. macOS limits remain advisory. Processes that leave the tracked group can escape containment. Same-UID processes and external services are outside enforcement. Learned and hardware-aware reservations can underestimate atypical work. A pinned release signing key (`PUFFKIP_PUBKEY`) must be published before unattended `updates apply` will accept releases. Shell adapter tests skip absent interpreters and measure named forms only. These gaps are residual risks to carry into release validation.
