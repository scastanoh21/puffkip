# Puffkip

![Puffkip, a turquoise pufferfish with a cream belly and coral cheeks](assets/puffkip.svg)

A Rust scheduler for memory-intensive commands launched by coding agents.

[Compare Puffkip with eight related projects](docs/COMPARISON.md) · [Roadmap and acceptance criteria](docs/ROADMAP.md)

See [agent integrations](docs/INTEGRATIONS.md) for Herdr, Orca, MCP and SSH, and the [shared skill](skills/puffkip/SKILL.md) for command scheduling.

Each execution host owns its queue. A Mac running Herdr schedules its own builds. A Linux VPS schedules its own builds. An SSH client can inspect the remote queue without reserving local RAM. Editing and ordinary shell work stay independent.

## Start a Herdr agent with build coverage

With Standard shims enabled, use `puffkip herdr run -- claude` or `puffkip herdr run -- opencode` on the execution host. See the [Herdr app template](docs/INTEGRATIONS.md#herdr-app-agent-template) for automatic coverage on new launches, even when Core inherited an older PATH. The Settings editor requires 0.10.0 on both ends.

For [Antigravity CLI](docs/INTEGRATIONS.md#antigravity-cli), start `puffkip agent -- agy` after enabling Standard shims. The shared skill and optional host-pinned MCP connection are independent of process interception.

## Identify a submission

`puffkip top` shows the submitting agent, launcher and worktree in the queue. Select a ticket for branch, project and session details. Press **g** to browse groups.

`puffkip origin` previews this shell's evidence. `puffkip origin 42 --json` reads ticket 42 as submitted, even after a branch change. Use `puffkip alias 42 worktree checkout-ui` to preview a private name, then repeat with `--yes` to save it on this host. See [private origin labels](docs/INTEGRATIONS.md#submission-origin).

In the 0.11 candidate, run `puffkip status --mine` or `puffkip history --mine --since 7d` from an identified agent session. With no reliable session both return an empty result and an explanation. Press **g** in `puffkip top` to [group tickets](docs/INTEGRATIONS.md#grouped-queue-views) by session, agent, project or worktree. Press Enter for the ticket details and **r** to reset.

See [live session I/O](docs/INTEGRATIONS.md#live-session-io) in `puffkip status --group-by session` or the **g** panel. Each interval reports its source and coverage. Linux measures logical I/O and macOS reports disk bytes attributed to processes.

If a new recognized command matches an earlier live ticket, Puffkip can print a [possible duplicate warning](docs/INTEGRATIONS.md#duplicate-advisories). Both commands keep their own reservations, output and exit status. Use `PUFFKIP_DUPLICATE_WARNINGS=0` on a submitting client to exclude its tickets.

## Watch the queue

Press **e** for [launcher coverage](docs/INTEGRATIONS.md#r35--launcher-coverage)
or **p** for performance. Linux shows PSI stall percentages. macOS shows
native memory pressure and available swap. The terminal uses
[local checkout names](docs/INTEGRATIONS.md#worktree-display) for new Git jobs.
Set `PUFFKIP_PRIVATE=1` to suppress automatic checkout names.


Run `puffkip top --demo` for six synthetic scenes or `puffkip top` for live readings. The pufferfish sleeps when idle, swims while work runs, inflates under pressure, alerts on blocked work, deflates on recovery and signals drain. The adjacent label and diagnostics remain available without color. Small terminals prioritize queue details. Use `e` for observed external builds and agent PATH coverage, `d` for diagnostics and `?` for help.

**Coming from Esclusa?** Follow the [transition guide](docs/OPERATIONS.md#transition-from-esclusa) before installing. Puffkip refuses to start a second queue when it detects legacy state or service definitions.

## Install the latest stable release without Rust

The public installer selects the latest published release for Apple Silicon, Linux amd64 or Linux arm64. This branch targets 0.13.0 in development. Check the installed version before using features described here.

```sh
curl -fsSL https://github.com/scastanoh21/puffkip/releases/latest/download/install.sh | sh
```

Add the install directory to PATH for this shell. The remaining checks and setup preview are optional.

```sh
export PATH="$HOME/.local/bin:$PATH"
puffkip --version
puffkip doctor
puffkip top --demo
puffkip init --auto --dry-run
```

With the 0.11 candidate, run `puffkip onboard` before changing installers. It previews the active binary, competing copies, shims, service target and updater. See [installation ownership and handoff](docs/OPERATIONS.md#installation-ownership-and-handoff) for local Homebrew evaluation and migration in either direction.

Run `puffkip init` for the interactive checklist. Start the user service with a separate confirmation, connect local clients and choose optional build shims. Agent instructions start unchecked and stay off in automatic setup. See [client setup and removal](docs/INTEGRATIONS.md#optional-installation). Press `i` in `puffkip top` for coverage.

The downloaded script installs the version embedded in that release. Pass `--version X.Y.Z` to choose another release version. Use `--from` for an offline verified archive. See [downloads and setup](docs/OPERATIONS.md) for pinned checksums, `gh` downloads with `--repo`, `--run` or `PUFFKIP_REPO`, [manual Puffkip packages artifacts](https://github.com/scastanoh21/puffkip/actions/workflows/packages.yml), opt-in user services, MCP, updates and rollback.

To inspect and pin a version, download `install.sh`, `install.sh.sha256` and the matching archive and archive checksum from the selected release, verify both checksums from an independently trusted source, inspect the script and run it. On macOS use `shasum -a 256 -c` and on Linux use `sha256sum -c`. Release files are unsigned. Checksums detect corruption but do not authenticate the publisher.

Installing the executable alone leaves shell startup files and services untouched.

## Local history in 0.9.0

Back up the stopped private state directory before upgrading. The first daemon start imports JSON into bundled SQLite. Older binaries need a [stopped export](docs/OPERATIONS.md#sqlite-storage-and-downgrade) before rollback.

```sh
puffkip history --since 7d
puffkip stats --json
puffkip incidents --since 24h
```

## Project reservations in 0.9.0

```sh
puffkip stats --project .
puffkip learning explain typecheck
puffkip plan -- pnpm typecheck
```

Press **p** in `puffkip top` for a 24-hour snapshot of waits, cancellations and simultaneous jobs. Press **p** again to return. For a different window use `puffkip performance --hours 6`. Inspect an individual ticket with `puffkip timeline 42` and `puffkip origin 42`. Each command reads only the current machine. Earlier jobs have no recorded timing. See [history and coverage](docs/OPERATIONS.md#history-and-coverage).

These commands inspect local evidence. To enable hardware-aware initial sizing and later project reductions, review [the sample requirements and limits](docs/CALIBRATION.md#project-reductions) and explicitly select `puffkip learning set reduce --yes`. Switch back with `puffkip learning set observe --yes`. The default only observes.

## Prevention in 0.8.0

Check `puffkip doctor` or press `e` in the dashboard for untracked builds. The read-only MCP status tool gives agents the same next steps. Optional [prevention controls](docs/OPERATIONS.md#local-prevention) pause new grants after confirmed external work or sustained pressure and cool repeated identical failures. They never replay commands.

## Local reservation learning in 0.8.0

Use `puffkip learning show typecheck` to compare observed tree peaks with the automatic reservation. The default observes only. `puffkip learning set apply --yes` permits conservative increases. Explicit MiB settings always win. See [sampling limits and controls](docs/CALIBRATION.md#local-tree-history) before enabling it.

## Adaptive admission since 0.7.0

A new queue runs one heavy job at a time. To try two slots in a foreground daemon on an isolated host, use `puffkip daemon --adaptive --max-active 2`. For a managed service, preview `puffkip policy set --adaptive --dry-run` and review the [limits and live policy controls](docs/OPERATIONS.md#adaptive-admission). Use `puffkip policy show --live` for the running policy and `puffkip policy show` for the saved one.

To [rotate between sessions](docs/OPERATIONS.md#session-fairness) without adding slots, run `puffkip policy set --fair --max-passes 2 --aging-seconds 30 --yes`. Inspect a waiting ticket with `puffkip why ID`. Use `puffkip policy set --no-fair --yes` to restore the previous ordering rules.

Press **s** in `puffkip top` for Settings. Move with ↑/↓, adjust with ←/→ or Enter, then press **S** to review changes and Enter to confirm. Esc backs out. Try it without writes in `puffkip top --demo`. For scripts, `puffkip policy set --adaptive --max-active 2 --yes` and `puffkip policy set --serial --yes` apply live and persist. Running jobs keep their slots.

## Updates since 0.6.0

Use `puffkip update --check` to query GitHub and `puffkip update` to upgrade. Periodic checks and unattended upgrades require separate opt-in. See [upgrade, scheduling and rollback](docs/OPERATIONS.md#upgrade-and-rollback), including the manual transition from 0.5.0.

## Native packages

See the [operations guide](docs/OPERATIONS.md) for compatibility, installation and rollback. Review the [threat model](docs/THREAT_MODEL.md) before enabling adapters or remote access.

From a clean source checkout with the pinned Rust toolchain and Python 3.9 or later, run the same checks as CI.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo test --locked --test local bounded_cli_flow -- --ignored --nocapture
cargo build --locked --bin puffkip
python3 scripts/test_dashboard.py
python3 scripts/test_settings.py
python3 scripts/test_origin.py
python3 -B scripts/test_groups.py
python3 scripts/package.py
python3 scripts/test_install.py
python3 scripts/test_release.py
(cd target/dist && shasum -a 256 -c *.sha256)
```

The script builds one native release with the lockfile, packs the same inputs twice with fixed metadata and compares the bytes. It checks every archive entry and runs the extracted CLI in temporary storage. The checks cover version, help, argv, exit status and refusal to start scheduled work without a daemon. The digest covers the unsigned archive. Reproducibility here applies to packaging identical inputs with the same tools. Independent builds can differ by compiler, SDK, linker and compression library. Push CI discards its test packages. The separate manual Puffkip packages workflow retains artifacts for seven days.

## Local workflow

Build with `cargo build --locked`. Run `target/debug/puffkip daemon` in the foreground on each execution host. Use a private, machine-local home directory. If home is shared, set `PUFFKIP_HOME` to an absolute, private local directory on that machine for both daemon and clients. The default is `~/.puffkip`. Keep this directory between restarts.

With the binary on PATH, use a separate shell on the same host.

```sh
puffkip plan -- cargo build
puffkip run --id E43 -- cargo build
puffkip status --json
puffkip why E43
```

Use `run --mib N -- command ...` for explicit reservations. Ordinary commands bypass the daemon. `doctor` shows degraded measurements. `drain` pauses admissions, `resume` reopens them, `cancel E43` removes a queued request and `wait E43` returns the terminal status. IDs are retained, so use a new ID for new work. Status includes active work and up to 32 recent terminal jobs.

## Terminal dashboard and shell adapters

Open `puffkip top` or `puffkip dashboard` in an interactive terminal. Use `?` for help, `d` for diagnostics or `NO_COLOR=1 puffkip top` for monochrome. Try `puffkip top --demo --snapshot 80x24` without a daemon. Use ↑ and ↓ to select a job, Page Up and Page Down to scroll diagnostics, and q or Esc to leave. Monitoring pins the host on first refresh and remains read-only. Settings opens a separate local control screen. For scripts use `puffkip status --json`.

To opt in for the current session, activate mise first, ensure Puffkip is on PATH and review the generated functions with `puffkip adapters bash` or `puffkip adapters zsh`. In Bash, including macOS Bash 3.2, use a private regular file. Process substitution can return success without installing the functions.

```bash
if puffkip_tmp=$(mktemp "${TMPDIR:-/tmp}/puffkip.XXXXXXXX"); then
  if puffkip adapters bash > "$puffkip_tmp" && source "$puffkip_tmp"; then
    declare -F pnpm
  fi
  rm -f -- "$puffkip_tmp"
  unset puffkip_tmp
fi
```

In Zsh use `source <(puffkip adapters zsh)`. Run `puffkip_adapters_cleanup` to remove installed functions. No startup files are modified.

For a **small measured test project only**, use `export PUFFKIP_ADAPTER_MIB=512` in the test shell. This sets the reservation for every recognized heavy adapter call in that environment, including Docker. Use `unset PUFFKIP_ADAPTER_MIB` afterwards. Invalid or zero values reject heavy calls. The setting leaves the host margin, pressure policy and explicit CLI defaults intact. To limit an override to one job, use `puffkip run --mib 512 -- pnpm exec tsc -b`.

The functions schedule common Cargo builds, tests, checks, Clippy, run, bench, doc and rustc subcommands, compiler inputs, pnpm typecheck, lint, test and build scripts, tsc, known Node build entries, Vite builds, Vitest runs and Docker builds including Compose. Watchers, development servers and ordinary Compose startup bypass automatic admission. See the [classification matrix](docs/INTEGRATIONS.md#r7-command-coverage). Informational commands go directly to the PATH executable. Existing functions and aliases take precedence. Calls from subprocesses, absolute paths, custom aliases, `command cargo` and other unrecognized forms can bypass the functions. Use explicit `puffkip run` where coverage matters. The [adapter checks](docs/INTEGRATIONS.md#adapter-coverage) describe the measured scope.

## Dry-run calibration

Label a scheduled build with `puffkip run --mode cold -- cargo build` or `puffkip run --mode incremental -- cargo build`. Choose the mode from the actual cache state. Unlabelled runs leave calibration unchanged. Use `puffkip estimate cargo --mode cold --json` to see the fixed and predicted decisions on the same host. MCP plan returns both sets of estimates alongside the fixed decision.

The daemon retains the latest 32 successful measurements per tool and mode. The local profiles cargo, rustc, tsc, vite, vitest and build use the kernel's peak RSS from waiting on the main child. This can miss concurrent memory across descendants. Docker stays on its fixed estimate because the CLI footprint excludes the external builder. With fewer than three observations the estimate uses the fixed baseline. Afterwards it uses the 90th percentile plus 20% and the median duration. Predictions never authorize execution.

## Containment and recovery

Update the daemon and CLI together for protocol v2. A scheduled client prepares a separate process group and waits for the daemon to persist the launch identity before releasing the command. Admission expires if the client fails to register the child within ten seconds. A nested request must fit the verified parent reservation. Shell commands that deliberately leave the group may escape tracking.

On Linux, `puffkip run --scope --mib 5120 -- cargo build` requires a systemd user manager, busctl and a cgroup v2 memory controller. It sets MemoryHigh, MemoryMax and MemorySwapMax individually to the requested bytes and checks the resulting files and membership before launch. The swap allowance is separate from RAM. An increased oom_kill counter supplies OOM evidence. A missing counter leaves the cause unknown. macOS limits are advisory.

Treat Docker builds as external. A scope around the CLI cannot constrain the separate builder. Failed builds or a lost client can leave an uncertain reservation. Check `puffkip status` and independently confirm that the command, descendants and any external builder work have stopped. Then use `puffkip recover E43 --ticket 7 --verified-stopped` with the actual ID and ticket. This records the recovery and cancels the reservation. It cannot stop processes. Never reuse that request ID for new work.

See the [implementation ledger](docs/ROADMAP.md#implementation-ledger) for verified functionality and the [design](docs/DESIGN.md) for planned guarantees.
