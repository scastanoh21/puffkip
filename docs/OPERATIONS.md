# Operations guide

This guide covers a user-local native install on macOS or Linux from a public GitHub Release, a manual Puffkip packages artifact, a source checkout or an offline archive. It does not publish, deploy or change system-wide configuration. The installation step modifies only files under your home directory and requires no root access.

## Transition from Esclusa

Do this once on each execution host. Keep a backup of stopped state outside both runtime directories. Never start the two schedulers together.

1. Pause submitters, save the host ID from `esclusa status --json`, then use `esclusa drain`. Wait for running work, cancel queued work explicitly and resolve uncertain reservations only after independent verification. Check status again.
2. For a managed installation use `esclusa service stop` and `esclusa service remove`. For a foreground daemon stop it in its own terminal. Verify it has exited and cannot restart. Inspect custom service locations yourself. Review `esclusa uninstall` and use `esclusa uninstall --yes` for a managed binary while the old state path is still configured. This preserves scheduler state. Remove any remaining old shell integrations, MCP entries and agent skill references. Restart existing shells.
3. With both daemons stopped, move the entire private `~/.esclusa` directory to `~/.puffkip` on the same host only if the destination does not exist. Never merge histories or follow symlinks. For a custom directory keep that directory and set `PUFFKIP_HOME` to its absolute path. Unset `ESCLUSA_HOME` and replace `ESCLUSA_ADAPTER_MIB` with `PUFFKIP_ADAPTER_MIB` where appropriate. Remove old exports from startup files.
4. Install Puffkip, run `puffkip init` for selected integrations and start one daemon. Check the original host ID, history and drain state with `puffkip status --json`, inspect `puffkip doctor` and then `puffkip resume`. Re-pin MCP to the verified host. The state format is preserved. IPC magic and context hash domains changed, so restart all clients. Use a retained old binary for a reverse transition only after draining and stopping Puffkip and removing its service.

Daemon startup requires an absolute HOME even with a custom runtime. Preflight checks the old environment variable, default runtime path, launchd plist, systemd user unit and default target link. Even empty directories and broken links require attention. These checks cannot find arbitrary unadvertised custom state paths, other home directories or old binaries started later. Keep the same HOME and runtime settings for every client and daemon. No state is moved automatically.

## Installation ownership and handoff

In the 0.11 candidate, start with a read-only inventory. Run it in the shell that will launch Puffkip. Output includes local paths, so keep it private.

```sh
puffkip onboard
puffkip onboard --to homebrew --dry-run
puffkip onboard --to release --dry-run --json
```

The report identifies the running CLI, other executable entries on PATH, the user release link, shims, configured updater and expected service target. It checks an absolute `HOMEBREW_PREFIX` when supplied. Links to the same executable count once. A release entry must point to a matching digest-named binary under the user install root. A Homebrew layout needs a Cellar executable and receipt, plus a working stable `opt/puffkip/bin/puffkip` link for setup. Other binaries are standalone. These checks identify local layouts and cannot authenticate the publisher or discover hidden installations. Service status here compares definitions on disk. Check the actual process separately with `puffkip service status`.

A conflict returns exit code 2. Inspect competing paths, stale links and service definitions. Use each owner's removal procedure, preserve foreign files and repeat the preview. Neither `--to` choice invokes a package manager. Use `puffkip update` for a release copy and the owning manager's `brew upgrade puffkip` for an existing Homebrew installation. Keep the release updater disabled for Homebrew.

1. Pause submitters, save the host ID and drain state, drain the queue and resolve outstanding work. Keep a verified archive of the original version. Disable a configured release schedule with `puffkip updates disable --yes`. Remove the verified managed service with `puffkip service remove` or stop a foreground daemon. Back up the entire stopped state directory.
2. **Release to local Homebrew evaluation.** Review `puffkip uninstall`, then use `puffkip uninstall --yes`. Evaluate the local formula only in an isolated prefix. Keep one executable on PATH and check the stable opt link before setup.
3. **Homebrew to release.** Review `puffkip onboard --detach` before `puffkip onboard --detach --yes`. Confirmed detach requires a stopped daemon and absent service and updater definitions. It removes unchanged managed integrations and keeps the executable and state. Review edits separately. Use the owning manager's `brew uninstall puffkip` for that installation. Install the verified release with `sh install.sh --from ARCHIVE` and put `$HOME/.local/bin` first on PATH.
4. Open a fresh shell. Check `puffkip onboard` and `puffkip doctor` using the same HOME and PUFFKIP_HOME. Start only one daemon. Verify host identity, history and drain before resuming. Preview optional agent setup with `puffkip init --auto --dry-run`. If handoff fails, stop and retire the new owner before restoring the original installation. Follow the [rollback compatibility checks](#upgrade-and-rollback) before starting older code.

For a local formula review, keep the platform archive beside its matching `.sha256` file. Choose an unused output path. The generator validates the digest and archive layout and writes a formula with a local file URL. Keep the formula private. The test uses synthetic packages and a Ruby stub when available. It never invokes Homebrew.

```sh
python3 -B scripts/test_formula.py
python3 -B scripts/formula.py "$ARCHIVE" "$OUTPUT_DIR/puffkip.rb"
```

## Public GitHub Releases

The public installer tracks published GitHub Releases. This checkout targets 0.24.0. Use the archive and checksum corresponding to the version you select. Each release contains `install.sh`, `install.sh.sha256`, one archive for each supported platform and each archive checksum. Install with the public installer script.

```sh
curl -fsSL https://github.com/scastanoh21/puffkip/releases/latest/download/install.sh | sh
```

Add the install directory to PATH for this shell. The remaining checks and setup preview are optional.

```sh
export PATH="$HOME/.local/bin:$PATH"
puffkip --version
puffkip doctor
puffkip top --demo
puffkip init --non-interactive --shell zsh --skill --dry-run
```

The installer reads its default version from the downloaded script. A versioned script keeps its embedded pin even when a newer release exists. Use `sh install.sh --version X.Y.Z` to override that version. Without `--from`, `--repo`, `--run` or `PUFFKIP_REPO`, the script downloads the matching archive and checksum anonymously with `curl` from the public GitHub Release. No GitHub account or `gh` installation is required for this path.

For a reviewed and pinned v0.8.0 install, download the installer and matching archive from the v0.8.0 release, verify both checksums against a trusted source and inspect the script before executing it. Substitute your platform suffix from the table below. Use `sha256sum -c` on Linux and `shasum -a 256 -c` on macOS.

```sh
(
set -eu
target=aarch64-apple-darwin
archive=puffkip-0.8.0-$target.tar.gz
base=https://github.com/scastanoh21/puffkip/releases/download/v0.8.0
curl -fsSL "$base/install.sh" -o install.sh
curl -fsSL "$base/install.sh.sha256" -o install.sh.sha256
curl -fsSL "$base/$archive" -o "$archive"
curl -fsSL "$base/$archive.sha256" -o "$archive.sha256"
shasum -a 256 -c install.sh.sha256
shasum -a 256 -c "$archive.sha256"
less install.sh
)
```

After successful verification and review, install from that same directory.

```sh
sh install.sh --from ./puffkip-0.8.0-aarch64-apple-darwin.tar.gz
```

Fetch checksum files from an independently trusted source or compare them with values you already trust. Checksums detect corruption but do not authenticate the publisher. Releases through 0.14.0 are unsigned and carry no provenance. Later releases are covered by [release signatures](#release-signatures). There is no notarization.

With a trusted copy of `install.sh`, `--repo OWNER/REPO`, `--run ID` and the `PUFFKIP_REPO` environment variable select downloads through the `gh` CLI and its stored credentials. The flag wins over the variable. The installer validates `PUFFKIP_REPO` as one `OWNER/REPO`, prints the repository it will read to stderr and ignores the variable with `--from`. Leave it unset for the public release, and do not export it from a shell profile, because it silently redirects every later install in that environment. It never changes the pinned signing key. Scheduled updates ignore it. Use these forms for manual Actions artifacts, other repositories or authenticated downloads. `--from ARCHIVE.tar.gz` stays entirely offline and needs the adjacent `.sha256` file. Choose one. Never pass a token on the command line or enable shell tracing. The `--run` example downloads a manual Actions artifact and does not require a release. The `--repo` and `PUFFKIP_REPO` forms without `--version` resolve the latest release.

```sh
repo=scastanoh21/puffkip
run=123456
sh install.sh --repo "$repo" --run "$run"
sh install.sh --repo "$repo" --version 0.8.0
sh install.sh --repo "$repo"
PUFFKIP_REPO="$repo" sh install.sh
```

For an anonymous release override without `gh`, use a trusted installer with `--version`.

```sh
sh install.sh --version 0.8.0
```

The installer checks the platform, checksum and executable version. It places content-addressed binaries under `~/.local/opt/puffkip` and switches `~/.local/bin/puffkip` atomically. Foreign links and edited binaries are refused. For an older manual installation, first stop the old daemon, inspect the existing link and move it aside yourself. Keep the old binary and state.

## Puffkip packages

Version 0.8.0 installs a native executable without Rust, Python or root access. Artifacts from this public repository are accessible to signed-in users. Homebrew and crates.io are deferred. Each archive contains one versioned directory with the binary, README, documentation and shared skill. The installer extracts the binary only. The skill and adapter generators are embedded.

| Machine | Artifact | Archive suffix |
| --- | --- | --- |
| Apple Silicon | puffkip-aarch64-apple-darwin | aarch64-apple-darwin.tar.gz |
| Linux amd64 | puffkip-x86_64-unknown-linux-musl | x86_64-unknown-linux-musl.tar.gz |
| Linux arm64 | puffkip-aarch64-unknown-linux-musl | aarch64-unknown-linux-musl.tar.gz |

## Compatibility matrix

| Area | macOS | Linux | Limits |
| --- | --- | --- | --- |
| Native binary and CLI | Verified locally on arm64 | Hosted CI and fixture coverage | Archive must match host OS and architecture |
| Native sampler | vm_statistics, pressure and swap activity | procfs MemAvailable, PSI, swap and cgroup v2 | `doctor` reports degraded measurements |
| Process identity and groups | Supported | Supported | Deliberately escaped process groups are not tracked |
| Enforced memory limits | None, limits are advisory | Opt-in `run --scope` with systemd user manager, busctl and cgroup v2 | Scope verification fails closed when unavailable |
| Dashboard | Interactive terminal | Interactive terminal | Noninteractive use is rejected |
| Shell adapters | Bash and Zsh, synthetic fixture passed | Bash and Zsh from shared source | Opt-in per session and existing functions take precedence |
| Read-only MCP stdio | Supported | Supported | Requires the local daemon socket |
| Docker external reservation | Supported | Supported | Builder runs outside the scope and failed builds can remain uncertain |
| Install, uninstall and rollback | User-local files and symlink | User-local files and symlink | Optional user services only |

The ledger records local macOS arm64 verification and hosted Ubuntu and macOS CI. R7 operator QA includes an interactive dashboard and an external Docker Compose build. Automated fixtures simulate external tools and memory readings. Independent Linux QA verified a real scope and all three limit values. OOM handling uses synthetic counters only.

## Manual Puffkip packages artifacts

In GitHub Actions, choose **Puffkip packages**, select main and leave **publish** unchecked. Three independent runners build the matrix. Linux ARM64 uses a QEMU smoke check. Download the matching artifact from the completed run and unzip it, or use an authenticated GitHub CLI with read access to the repository. Use a fresh directory, a trusted run ID and the artifact name above.

```sh
repo=scastanoh21/puffkip
run=123456
artifact=puffkip-aarch64-apple-darwin
gh run download "$run" -R "$repo" -n "$artifact" -D package
cd package
```

Artifacts expire after seven days. The **Puffkip packages** workflow runs only on `workflow_dispatch`. Ordinary dispatches upload manual build artifacts only. Publication happens only when a repository operator dispatches with `publish=true` on the version tag matching `Cargo.toml`, such as `v0.8.0`. The release job checks the version tag and all checksums, then creates the GitHub Release with the three archives, their `.sha256` sidecars, `install.sh` and `install.sh.sha256`. It attests build provenance for the archives and the installer, and adds `.minisig` files when a signing key is configured. Pushing main or creating a tag alone never publishes anything.

Every action in both workflows is pinned to a full commit SHA with the tag in a trailing comment. To bump one, resolve the new tag with `git ls-remote https://github.com/OWNER/REPO 'refs/tags/TAG*'`, use the peeled `^{}` commit for an annotated tag, and change the SHA and the comment together.

### Release signatures

Two independent proofs can authenticate an archive. Either one satisfies a required check.

* **Build provenance.** The release job records a GitHub attestation that the file was built by `.github/workflows/packages.yml` in this repository. Verify by hand with `gh attestation verify ARCHIVE --repo scastanoh21/puffkip --signer-workflow scastanoh21/puffkip/.github/workflows/packages.yml`. This needs an authenticated `gh` and network access.
* **Minisign.** When the repository secret `MINISIGN_SECRET_KEY` holds an unencrypted minisign secret key (`minisign -G -W`), the job signs each archive and the installer and verifies every signature against `PUFFKIP_PUBKEY` in `install.sh` before publishing. A configured secret without a pinned key, or a pinned key without the secret, fails the job. Verify by hand with `minisign -Vm ARCHIVE -P KEY`. This works offline.

No signing key is provisioned yet, so `PUFFKIP_PUBKEY` is empty and current releases can carry provenance only. To provision one, generate the key pair offline, store the secret key file as the repository secret, commit the public key as `PUFFKIP_PUBKEY` and release. Rotating the key means a new release whose installer pins the new key. Hosts that update unattended must first be updated by hand to a version that pins it.

The installer checks the signature after the checksum and before it runs anything from the archive.

| Situation | Result |
| --- | --- |
| Key pinned, `.minisig` present, `minisign` installed, signature valid | Install, verified by minisign |
| Same, signature does not verify | Stop. Always, with or without the variable below |
| No key, no `.minisig` or no `minisign` | Install on the checksum alone, with a note on stderr when a key is pinned |
| `PUFFKIP_REQUIRE_SIGNATURE=1` and no valid minisign signature | Try build provenance through `gh`. Stop if that fails too |

`PUFFKIP_MINISIGN_PUBKEY=KEY` replaces the pinned key for a fork that signs its own releases. With `--repo` or `PUFFKIP_REPO`, provenance is checked against that repository's own release workflow, so it proves who built the file, not that the repository is one you should trust. A local `--from ARCHIVE` uses an adjacent `ARCHIVE.minisig` when present.

## Verify and install offline

On macOS use `shasum -a 256 -c ./*.sha256`. On Linux use `sha256sum -c ./*.sha256`. Check the installer as well as the archive. Stop on any failure. A checksum detects corruption, not a substituted release. Set `PUFFKIP_REQUIRE_SIGNATURE=1` to make the installer refuse anything without a verified [release signature](#release-signatures). Without it, authenticate the source independently.

```sh
sh install.sh --from ./*.tar.gz
export PATH="$HOME/.local/bin:$PATH"
puffkip --version
puffkip doctor
puffkip top --demo
```

Exactly one native archive and its adjacent `.tar.gz.sha256` file are needed. Paths may contain spaces. A source checkout can build the local pair with `python3 scripts/package.py` and use the files in `target/dist`. A regular Linux GNU native package also works offline on a compatible system. The Mac installer expects a native arm64 shell.

## Choose integrations

See the [interactive checklist, automatic setup, R11 adoption and build shims](INTEGRATIONS.md#optional-installation). Use `puffkip doctor` or press `i` in the dashboard to inspect coverage. `puffkip doctor --fix` previews repairs to managed resources. Add `--yes` to restore missing resources. Edited entries block the transaction. Preserve your changes and reconcile them before retrying. On a shared or group-writable directory, review the exact path in the CLI and its intended sharing before removing write permissions. Puffkip never changes directory permissions for you.

Updates and rollback between compatible installations refresh tracked resources from the selected version. If refresh fails, the installer attempts to restore the previous links. Before returning to 0.4, disable integrations and instructions separately and run `puffkip shims disable --yes`. Use the same profile environment for uninstall. Uninstall previews tracked changes and retains scheduler history.

### Standalone options

`puffkip init` detects tools, asks for integrations on a terminal and previews changes. In automation select features explicitly. Without `--yes` the noninteractive command previews only. Substitute bash for zsh when appropriate.

```sh
puffkip init --non-interactive --shell zsh --skill --dry-run
puffkip init --non-interactive --shell zsh --skill --yes
puffkip service start --dry-run
puffkip service start
puffkip service status --json
puffkip status --json
puffkip init --non-interactive --mcp --yes
```

Shell setup adds a marked block in `~/.bashrc` or `~/.zshrc` sourcing a private regular file in `~/.config/puffkip`. Ensure the executable is on PATH in that shell. Bash login shells must read the chosen startup file. The skill goes to `~/.agents/skills/puffkip/SKILL.md`. The standalone `~/.config/puffkip/mcp.json` fragment can be imported into a compatible client. It pins the daemon host ID. For offline setup supply `--mcp --host HEX` with the saved 32-digit host ID. Ensure the MCP process inherits the matching state location and PATH. These standalone flags leave client registrations untouched.

## User services

Service controls use the current user's launchd GUI domain on macOS and `systemctl --user` on Linux. Start installs and enables the definition. Stop leaves the definition installed. Remove unregisters it. Linux requires a functioning systemd user bus. Use `puffkip daemon` in the foreground when no manager is available. The managed files are `~/Library/LaunchAgents/io.puffkip.daemon.plist` and `~/.config/systemd/user/io.puffkip.daemon.service`. Use the same HOME and PUFFKIP_HOME for management and for clients. Check `doctor` after startup because service registration can precede socket availability.

For maintenance, drain and resolve work as described below, then use `puffkip service stop`, `puffkip service restart` or `puffkip service remove`. Only resume after checking host identity. Use `--dry-run` on any action to avoid contacting the manager.

## Private state directory

Start one foreground daemon per user and execution host. The default state directory is `$HOME/.puffkip`. Set `PUFFKIP_HOME` to an absolute private local directory when needed, and use the same value for the daemon and every client on that host. The directory must be owned by your user ID with mode `0700`. A shared or network home must not share one state directory across machines.

```sh
export PUFFKIP_HOME="$HOME/.puffkip"
mkdir -p "$PUFFKIP_HOME"
chmod 700 "$PUFFKIP_HOME"
puffkip daemon
```

`daemon` accepts `--margin-mib N` and `--swap-floor-mib N`. Defaults are 2048 MiB and 1024 MiB. The swap floor applies only where configured swap exists. Keep the daemon outside scheduled task limits.

State continuity rules.

- Keep `PUFFKIP_HOME` across daemon restarts, upgrades, rollbacks and normal uninstalls. It holds the host ID, jobs, events, drain flag, calibration history and launch attribution.
- Never copy `state.json` or the state directory to another host. The host ID anchors status, MCP queries and event cursors.
- The daemon owns `puffkip.db` with mode `0600`. Leave the `state.json` compatibility marker in place. `socket` and `lock` are runtime files.
- The IPC protocol version is 2. SQLite schema 1 replaces JSON state version 1. Update daemon and CLI together and do not mix binary versions.
- The daemon owns the queue. The CLI holds command output, environment and streams and sends only metadata.

## CLI examples

Check diagnostics and preview reservations without launching.

```sh
puffkip doctor
puffkip doctor --json
puffkip status
puffkip status --json
puffkip plan -- cargo build
puffkip plan --mib 3584 -- ./heavy-build
puffkip estimate cargo --mode cold --json
```

Schedule work with a fresh request ID. IDs allow 1 to 64 ASCII letters, digits, underscores or dashes. Retained IDs cannot be reused for new work.

```sh
puffkip run --id E43 -- cargo build
puffkip run --id E44 --mode cold -- cargo build
puffkip run --id E45 --mib 5120 -- ./heavy-build
```

Use `--mib N` for a heavy command that is not recognized from argv. Ordinary commands with a zero estimate bypass the scheduler, so wrap only the expensive operation. Label local build calibration only with the actual cache state.

Linux only. Request verified systemd user scope limits and fail closed if unavailable.

```sh
puffkip run --id E46 --scope --mib 5120 -- cargo build
```

Inspect, follow and control jobs.

```sh
puffkip why E43
puffkip wait E43
puffkip cancel E42
puffkip drain
puffkip resume
puffkip recover E47 --ticket 9 --verified-stopped
```

`cancel` succeeds only for a queued job. `wait` polls until a terminal phase and returns the child exit code for a finished job. `recover` only cancels a matching uncertain ticket after independent confirmation that the whole process group and any external builder have stopped. It cannot stop processes. Never reuse a recovered or cancelled request ID.

Operator interfaces.

```sh
puffkip dashboard
puffkip adapters bash
puffkip adapters zsh
source <(puffkip adapters zsh)   # Zsh only
puffkip mcp --host 0123456789abcdef0123456789abcdef
```

In Bash 3.2 use a private regular file. Process substitution can silently fail to load the functions.

```bash
if puffkip_tmp=$(mktemp "${TMPDIR:-/tmp}/puffkip.XXXXXXXX"); then
  if puffkip adapters bash > "$puffkip_tmp" && source "$puffkip_tmp"; then
    declare -F pnpm
  fi
  rm -f -- "$puffkip_tmp"
  unset puffkip_tmp
fi
```

Use `export PUFFKIP_ADAPTER_MIB=512` only for a small test session with known requirements. Unset the variable before returning to larger builds. See [R7 coverage](INTEGRATIONS.md#r7-command-coverage).

`dashboard` requires an interactive terminal. Shell adapters change only the current shell and provide `puffkip_adapters_cleanup`. For a local MCP server use executable `puffkip` with `mcp --host HOST`, where `HOST` is the 32-character hex value from `status --json`. Keep stdout reserved for JSON-RPC.

## Agent runs and unreachable schedulers

`puffkip run --agent -- COMMAND` is the form used by agent hooks and shims. It schedules the command like `run` and conflicts with `--scope`. When the local scheduler cannot be reached, it prints `puffkip: scheduler unreachable (...), running without the queue` and runs the command directly with its own exit code. This covers a missing, unusable or refused socket, state ownership or permission errors, and a connection that closes before the ticket is queued. A live scheduler has 30 seconds to answer a submission before that counts as unreachable. A fallback from an unusable socket creates no ticket or state. Shims behave the same way.

`PUFFKIP_ON_DAEMON_DOWN` selects the policy:

| Value | Effect |
| --- | --- |
| unset | Plain `puffkip run` fails when the daemon is down. `run --agent` and shims run directly with a notice. |
| `bypass` | Plain `puffkip run` also runs directly when the socket is missing or refuses connections. A scoped run never falls back. |
| `fail` | `run --agent` and shims do not run directly; they return the scheduler error. Plain `run` also does not bypass. |

`--scope` never runs directly without a verified scope. Once a ticket is queued, a lost connection in `run --agent` does not rerun the command directly.

`PUFFKIP_MAX_WAIT_SECS=N` limits how long any `run` waits for a grant. On expiry the client requests cancellation of the queued ticket and exits 75. An agent run whose scheduler disappears after queueing also exits 75. Exit code 75 means the command did not start and may be run again. Other non-zero codes come from the command, except a ticket cancelled or rejected before start, which exits 1 with a message that the command did not run.

Shims and `run --agent` without `--mib` launch a small test run directly, with no ticket and no notice. A small test run is one Vitest invocation over one or two named test files, for example `vitest run src/a.test.ts`. Coverage, browser, watch, workspace, project, filter, recursive, parallel and related variants stay queued.

## Reading live usage

Run `puffkip top` on the execution host. Use the arrow keys to select a job and Page Up or Page Down for details. Press `d` for doctor readings and `e` to investigate external builds and agent coverage. The sparklines retain up to 32 observations in memory. Load averages are runnable demand over 1, 5 and 15 minutes. Linux PSI is the percentage of the last ten seconds with some tasks stalled on CPU, memory or I/O, reported as the kernel's avg10. Memory admission separately uses full PSI. macOS has no Linux PSI.

`puffkip doctor --json` reports CPU and PSI in basis points, load in hundredths and resident memory in bytes. Host CPU is a fraction of total capacity. Job CPU is measured in cores, so 150% means about one and a half cores. Tree readings include the root. Do not add them together. RSS may include shared pages. A process must match boot and start identity and have verified ancestry. Very short or reparented work can be missed. First samples, stale readings, missing permissions and unavailable counters can yield unknown. No sample history or process arguments are written to scheduler state.

Use `puffkip plan --mib 512 --json` or `puffkip why ID --json` to inspect the requested bytes, available and protected memory, constrained ancestor headroom, sample age, active slots, pending growth, pressure and budget. Older daemons may omit evidence. A plan is advisory and does not reserve anything.

## Linux pressure and swap recovery

Use `puffkip why ID` to distinguish a pressure hold from insufficient budget, a drain or a job ahead. Check `puffkip doctor` on that same host. The first swap counter sample establishes a baseline. Missing required inputs block admission. Full memory PSI avg10 at or above 1% closes immediately. Swap-out at or above 8 MiB/s for 5 seconds also closes admission. On machines with configured swap, free swap below the configured floor (default 1 GiB) closes immediately. With no configured swap this floor does not apply.

After a closure, free swap must meet the floor and both full PSI and swap-out must stay below 0.5% and 1 MiB/s respectively for 30 seconds. The daemon samples even with an empty queue. A failed reading interrupts the calm window. Check `pressure_reason`, `pressure_thresholds` and `recovery_state` for the current gate and elapsed time. The rate is a counter delta averaged over the sampling interval. Quiet swap traffic alone cannot clear a floor breach. Wait for usage to subside and inspect external work with `top` then `e`. Puffkip leaves existing work alone. Neither a smaller request nor a queue cancellation clears a pressure hold.

## macOS diagnostics

Inspect `puffkip doctor --json` on the execution host. Compare `notification_level`, `sysctl_pressure_level`, `swapout_bytes_per_sec` and `recovery_state` over time. A retained dispatch warning may outlast current kernel pressure. Fresh warnings and critical alerts reset recovery. Reopening requires 30 seconds of normal kernel samples and measured swap-out below 1 MiB/s. Missing inputs and sampling gaps over 1.5 seconds interrupt recovery. Lowering a reservation cannot override pressure. Avoid starting another daemon to bypass a closure.

A lasting kernel warning does not block every job. On macOS the sample is mild only when a fresh warning is the sole closed cause: pressure is closed with a known swap baseline, no stale gap, swap-out below 1 MiB/s, and no critical level, new alert of unclear level or missing evidence. Puffkip samples the kernel level twice a second. macOS may never deliver a notification to the daemon, so `notification_level=unknown` alone does not count. When the queue is idle (no active, uncertain, offered or unanswered work) and mild samples stay fresh and continuous for 10 seconds, one job that fits the budget may start. A second job waits, and any active job, missing or stale sample or gap restarts the window. Severe pressure (critical alert, unavailable evidence or swap-out at or above 8 MiB/s) expires after 30 seconds of quiet samples even if a kernel warning remains. `why` labels the case `mild_pressure_single` or `mild_pressure_wait`.

## Idle start

A job that does not fit normally waits for others to release memory. When nothing is running that never happens. Once the queue has had no active, uncertain, offered or unanswered work for 30 seconds and pressure is open, the first job may start anyway if memory is its only blocker. Smaller jobs that fit still go first. Pressure itself reopens only after 30 calm seconds.

- **macOS**: an automatic size may exceed the available memory, because it is an estimate and the system compresses and swaps first. A size set with `--mib` keeps its full requirement.
- **Linux**: any size may reach into the margin, but the reservation plus a quarter of the margin must be available.

A request larger than the machine minus its margin is still rejected. The CPU gate, prevention and drain still apply. The next job waits until this one ends. `puffkip why ID` shows `pressure_reason=idle_start`.

The launch helper authenticates the parent before acknowledging readiness. It receives permission only after the parent registers the group. Investigate a gate error using the original request ID. Never automatically repeat a command whose launch outcome is unclear. R7 reads the boot session UUID. An old macOS timestamp alone cannot establish that a previous group exited.

## Safe drain and queue handling

`drain` persists the drain flag and pauses positive-size admissions. Active jobs can finish. Queued jobs stay queued and are not granted while draining. New reserved submissions are rejected with an admission error. Zero-size ordinary commands bypass scheduling and the daemon, so drain does not block them.

Handle every job before stopping the daemon for an upgrade, rollback or uninstall.

1. Run `puffkip drain` and inspect `puffkip status --json`.
2. For each queued ID, choose one action. Run `puffkip cancel ID` to remove it before stopping, or run `puffkip resume` and let it complete with other submitters paused. Drain again and verify the queue before proceeding.
3. For each running ID, inspect `puffkip why ID` and run `puffkip wait ID` until terminal. Do not stop the daemon while a running job may still need final acknowledgement.
4. For each uncertain ID, independently confirm that the process group, descendants, scope and any external builder work have stopped. Then run `puffkip recover ID --ticket N --verified-stopped` with the actual ticket from `status`.
5. Stop the foreground daemon with Ctrl-C or its normal termination signal, start the replacement binary with the same `PUFFKIP_HOME`, then run `puffkip resume` when admissions should reopen.

Queued jobs do not survive a daemon restart. On open, queued jobs become `cancelled`. Running jobs become `uncertain` unless a recorded main exit and verified dead unscoped non-external group allow `finished`. Uncertain launches are then [reconciled automatically](#automatic-reconciliation) where the evidence allows. The drain flag persists across restart. After restart, verify that `doctor` is healthy and that `status --json` reports the same host ID.

### Automatic reconciliation

Since R36 the daemon re-examines every uncertain launch at startup and on each scheduling pass. Manual `recover` is the fallback, not the routine.

* **Local launch.** When every recorded process group is verified dead, the ticket closes by itself with reason `reconciled_dead`. It becomes `finished` with the recorded main exit code, or `cancelled` when no exit was recorded. A scoped launch additionally needs its verified cgroup to read as empty. An unreadable scope keeps the ticket uncertain.
* **External builder.** A Docker or Compose build runs outside the process group, so a dead client proves nothing about the builder. The ticket is held for 90 seconds from the moment it became uncertain, with reason `external_quarantine`. After that it closes as `quarantine_expired` only if the process group is dead and the daemon holds a memory sample at most 1.5 seconds old with admission not closed by pressure. Under pressure or with a stale sample it stays held.
* **Admission meanwhile.** An uncertain ticket keeps its full reservation. If its process identity can still be verified, other work is admitted around it within the remaining budget. If identity cannot be verified, new grants freeze until it resolves. Start the daemon with `PUFFKIP_STRICT_UNCERTAIN=1` to freeze on any uncertain ticket, as before R36.

The quarantine is a bounded wait, not proof that an external builder stopped. A builder that outlives it keeps consuming memory that the fresh sample then reflects. `puffkip incidents` lists each `uncertain` event, and `puffkip timeline N` shows how a ticket closed.

Never resubmit work under a fresh ID to bypass a queue or an uncertain reservation. A lost client connection leaves the outcome unknown. Preserve the original ID with the host ID until the job reaches a terminal phase.

## Upgrade and rollback

### Live updates from 0.24.0

Use `puffkip update --background` to detach the download and installation. The command returns a PID and a private log path in the state directory. Follow that log to see completion or refusal. With `--json` the receipt contains `pid` and `log`. The ordinary foreground command waits for the result. Neither starts a second scheduler.

With jobs running or queued, compatible versions replace the daemon executable inside the existing process. Clients keep their connections and the listener queues new arrivals during a brief pause. The scheduler lock, ticket order, reservations, settings and drain state survive. A trial process checks the transfer before the switch. It cannot grant work. A failed trial keeps the old loop. If initialization fails after exec, the previous executable gets one attempt to restore the same connections. A lost process, reboot or incompatible database still requires normal crash recovery. The first upgrade **from** 0.23.x uses the idle procedure.

The updater also recognizes the system-level Linux unit `puffkip.service` when its main PID matches the authenticated daemon and it starts the stable user link directly. Only a compatible live swap is permitted for that unit. The updater never stops or starts it. Other external supervisors require separate maintenance.

**Before returning to 0.23.2 or earlier**, remove any managed Pi and OMP extensions with `puffkip integrations disable pi --hooks --yes` and `puffkip integrations disable omp --hooks --yes`. Earlier binaries reject these manifest entries.

**Before returning to a version earlier than 0.23**, disable managed agent hooks: `puffkip integrations disable all --hooks --yes`. `puffkip rollback` refuses while the integration manifest lists a `.hook` entry, because older binaries cannot read agent hooks. The rollback keeps the links and hook files unchanged until this is done.

**Before returning to a version earlier than 0.22**, remove the `npx` shim, which older binaries do not recognize: `rm ~/.local/share/puffkip/shims/npx`. `puffkip rollback` refuses until it is gone. The other links keep working.

**Before returning to a version earlier than 0.11**, inspect `puffkip policy show`. Older daemons reject a saved `fairness` field. The 0.11 rollback command checks the saved policy even with the daemon stopped and refuses to switch links or stop a managed service when this field is present. If you choose to remove session rotation, run `puffkip policy set --no-fair --yes`, verify the remaining settings and retry `puffkip rollback`. This preserves concurrency, CPU and backfill settings. Keep the same runtime directory throughout. Installing an older archive directly bypasses the newer CLI's guard.

### Moving from 0.5.0

Check `puffkip --version` first. The 0.5.0 updater uses an embedded pin and requires a stopped daemon. Follow the drain procedure above, record the host ID and original admission state, then stop the managed service with `puffkip service stop`. Use a verified local archive with `puffkip update --from PATH`, or specify `puffkip update --version 0.8.0` once the release exists. Start the same service with `puffkip service start`, verify the host and job history with `puffkip status --json` and resume only if the queue was previously open.

### Updating with 0.6.0 or later

```sh
puffkip update --check
puffkip update --check --json
puffkip update --wait-seconds 45
```

The check queries the latest stable public release anonymously using curl. It does not stage files or contact a service manager. An explicit `--check --version X.Y.Z` compares a pin locally. The JSON fields are `current`, `latest` and `available`. Bare `puffkip update` skips equal or older versions before downloading assets. A failed lookup exits without changing the installation. Unset `PUFFKIP_REPO` to use the anonymous default.

Choose one alternative for a pin, an offline archive with adjacent checksum or an authenticated GitHub CLI source.

```sh
puffkip update --version 0.8.0
puffkip update --from "/path/to/verified/puffkip-0.8.0-aarch64-apple-darwin.tar.gz"
puffkip update --repo "$repo" --run "$run"
puffkip update --repo "$repo" --version 0.8.0
PUFFKIP_REPO="$repo" puffkip update
```

The embedded verifier checks the platform, exact SHA-256 sidecar, [release signature](#release-signatures), archive member and executable version before service operations. Explicit archives and workflow runs may replace a same-version development build if its bytes differ. Identical binaries are skipped. A manual `puffkip update` accepts a checksum-only archive because you chose the source. A signature that is present and fails stops it. Set `PUFFKIP_REQUIRE_SIGNATURE=1` to hold a manual update to the same standard as a scheduled one. Only install artifacts you trust.

Run the active user installation at `~/.local/bin/puffkip`. For a managed daemon the updater compares the exact service definition, manager PID, authenticated socket peer, process identity and executable. For an incompatible release it waits up to 45 seconds for running and queued jobs by default. Choose 0 to fail immediately when busy or up to 600 seconds. The limit covers job waiting. Downloads, verification and service operations take additional time. No job is cancelled. Uncertain work, a changed host or an unrecognized external daemon blocks automatic maintenance. For a foreground or independently supervised daemon, drain and stop it yourself before updating.

Once idle, the daemon checks the original drain state and queue together and persists a closed gate. The updater stops only that user service, locks the stopped state, switches the stable link, refreshes owned resources and starts the service. It verifies the new process and original host before restoring admission. A drained queue stays drained. An installation that was offline stays offline.

For a target older than 0.9, follow the stopped export procedure below first. Use `puffkip rollback` to restore the previous verified local binary under the same safeguards. It does not rewind job history. Before returning to 0.5.0, disable the update schedule. The older daemon accepts the original resume command after host and process verification. Older versions require manual service management for subsequent upgrades.

If activation or startup fails, the updater attempts to restore the original links and service. On an incomplete recovery or interrupted update, leave admissions closed. Inspect `puffkip service status`, `puffkip --version`, `puffkip status --json` and `puffkip doctor`. Confirm the state directory, host ID, managed binary and outstanding work before restarting or resuming. Never launch another scheduler beside an unidentified process.

### Optional daily updates

There is no background lookup or telemetry by default. Enable one policy per host. Preview without `--yes`. Use the same HOME, PUFFKIP_HOME and CODEX_HOME during setup and removal.

```sh
puffkip updates enable --mode notify --dry-run
puffkip updates enable --mode notify --yes
puffkip updates status --json
puffkip updates enable --mode apply --yes
puffkip updates disable --yes
```

Notify checks the public release metadata and stores a local version notice for `puffkip doctor` in `~/.puffkip/update-notice.json`. Apply also permits automatic installation of newer public releases. Both can check while busy. Apply uses the live path for compatible releases and defers incompatible changes until an idle run. It checks the schedule again before maintenance.

**Apply installs signed releases only.** A timer has no operator to judge a download, so a scheduled apply requires a verified [release signature](#release-signatures): a minisign signature against the pinned key, or build provenance through `gh`. It ignores `PUFFKIP_REPO`, `PUFFKIP_MINISIGN_PUBKEY` and `PUFFKIP_REQUIRE_SIGNATURE` from the environment. When no key is pinned it reads one minisign public key from `~/.puffkip/release.pub`, which must be a regular file you own that others cannot write. If neither verifier can work on the host it stops before downloading. If the release is unsigned or the check fails, nothing from the archive is executed or installed, the run exits non-zero with `unattended apply refused. Cryptographic signature verification is required`, and the version notice stays so `puffkip doctor` still reports the release. Review it and run `puffkip update` yourself.

In practice a host that should update unattended needs either `minisign` once a release key is pinned, or an authenticated `gh` that the user scheduler can reach on its PATH. Releases published before provenance existed are never applied automatically. Disabling removes managed definitions and the recognized notice. Edited or foreign definitions require manual inspection.

On macOS the user LaunchAgent `~/Library/LaunchAgents/io.puffkip.schedule.plist` runs at 09:00 local time. Linux uses `~/.config/systemd/user/io.puffkip.schedule.service` and the persistent daily `io.puffkip.schedule.timer`. A persistent timer may catch up after a missed run. Neither mechanism updates another host.

## Uninstall

Disable any daily schedule with `puffkip updates disable --yes`. Drain and resolve jobs first. Run `puffkip service remove` if managed, or stop the foreground daemon. Run `puffkip uninstall` to preview and `puffkip uninstall --yes` to apply. Managed binaries, the stable link and unchanged setup integrations are removed. Edited and unrelated files remain. The state directory and its host identity, tickets, events and calibration history are preserved. In open shells use `puffkip_adapters_cleanup`. Remove any copies of the MCP fragment imported manually into another client.

## Adaptive admission

The default is one heavy reservation in FIFO order. Each host has its own policy. For a foreground daemon, the following flags select two slots with the default adaptive thresholds for that invocation.

```sh
puffkip daemon --adaptive --max-active 2 --cpu-high 85 --cpu-low 65 --backfill-mib 256 --max-bypasses 2
```

For the managed service use the same local state directory as the service. Preview, confirm and inspect the saved configuration.

```sh
puffkip policy set --adaptive --max-active 2 --dry-run
puffkip policy set --adaptive --max-active 2 --yes
puffkip policy show --json
```

### Live settings in 0.10

Press **s** in `puffkip top` on the execution host. Settings displays the active policy, a shortened host and revision, the protected memory margin and the current active count including uncertain reservations. The margin comes from daemon startup and cannot be reduced here. Use ↑/↓ to select, ←/→ or Enter to adjust. A dot marks a changed field. Press **S** to review old and new values and Enter to commit. Esc cancels review or discards the draft. **r** discards edits and reloads the daemon snapshot. In the demo, confirmation only changes the editor in memory. MCP has no settings method.

Integrations opens a coverage list. Enter again to launch the local setup wizard with its own preview. Automatic updates reads the local schedule definition. Choose off, notify or apply with the arrows and use **S**, then Enter to confirm a separate user scheduler operation. Check actual manager status with `puffkip updates status`. Both operations require a clean live draft. Opening Settings alone never requests an update or starts a service.

```sh
puffkip policy show --live --json
puffkip policy set --adaptive --max-active 3 --cpu-high 85 --cpu-low 65 --backfill-mib 256 --max-bypasses 2 --yes
puffkip policy set --serial --yes
puffkip policy reload --yes
puffkip policy reset --yes
```

In this candidate, `set` updates specified fields. Offline writes and previews use the saved policy. Confirmed online edits start from the live snapshot. Switching to serial sets one slot. Switching from serial to adaptive starts with two unless an explicit maximum is provided. Review both policies if the daemon started with overrides. `reset` removes the file and applies serial defaults. Both preview unless confirmed. With the daemon stopped they take the local lock and save for next startup. With a compatible daemon they persist and apply to the existing queue. `reload` requires a running daemon and validates the saved `policy.json` before activation. It leaves learning and prevention alone. A foreground `daemon --serial` overrides the file on startup. A subsequent live policy edit or reload can supersede that override. Invalid policy files block normal startup. Older clients may only change disk state. Compare `policy show` with `policy show --live` before reloading. A new client refuses live edits against an older daemon. A 0.6 daemon ignores the policy file.

For conditional writes, pass `--if-revision TOKEN` with set, reset or reload using the full revision from `policy show --live --json`. A daemon restart, settings change or modified policy file can invalidate a draft. Reload and review again. If a reply is lost, check live and saved values before retrying. The daemon validates the batch, commits file changes, then saves any learning change in SQLite. An ordinary learning failure triggers file rollback. These stores do not share a crash transaction. After an interrupted save or rollback error compare both policies, `learning status` and `prevention status` before restarting. No setting cancels or relaunches existing work.

Lowering the limit holds new grants until active reservations drop below the new limit. Switching modes or CPU thresholds restarts the calm window on initialized CPU meters. Pressure, uncertain work, margin and drain checks continue to apply. Prevention Observe adds no admission holds. Guard enables the [local prevention rules](#local-prevention).

* Adaptive mode has 2–8 slots. A missing CPU reading blocks admission. The first valid reading below the high watermark can admit work. At 85% busy the gate closes. After closure it needs three seconds of readings at or below 65%. Missing readings and gaps over 1.5 seconds interrupt recovery. Thresholds are whole percentages with low strictly below high. Memory and swap protections apply independently.
* Each active job reserves its remaining growth. Only recent Linux private dirty memory from an identified local tree can offset that job's reservation, capped by its RSS and request. Shared pages give no credit. macOS, constrained ancestor budgets, external builds, unknown counters and stale measurements retain the full request. The RSS display is observational and can include shared pages.
* If only memory blocks the oldest job, the daemon considers the next eight queued requests in order. A fitting request up to 256 MiB may pass. Each skipped job can be passed at most twice, even if a different job later becomes the head. Once nothing has run for three seconds, any waiting job that fits may start, regardless of size and passes, because an idle host cannot free memory for the blocked one. That job is still tried first at every step. Set either backfill limit to zero to disable both rules. Keep session rotation off for strict FIFO among eligible requests. The permitted ranges are 0–4096 MiB and 0–8 passes. A protected job still needs enough free memory to run.
* `plan` previews a new tail request. `why ID` evaluates an existing ticket. JSON evidence includes capacity, credit, CPU closure, unresolved work and passes. The dashboard shows blockers in the selected job details. Older clients see the existing pressure and capacity reasons. Profile calibration remains advisory. Drain, stale measurements, memory pressure and uncertain jobs block new grants in both modes.

## Playwright and a detached Vite build

Playwright can start its web server in a separate process group. If the
server runs `pnpm exec vite build --mode e2e` through a Puffkip shim, the
daemon checks its live ancestry before issuing a ticket. A verified child
that fits reuses the outer reservation. The outer job must cover the peak
of the **whole tree**, including browsers and workers that overlap the build.

Check `puffkip plan -- pnpm exec vite build --mode e2e` first. For example,
a 3 GiB Playwright reservation cannot cover a 5 GiB Vite request. The
child now fails immediately with both sizes and the outer ticket. Either
size the outer run from measured combined usage or build in a separate
step and configure Playwright to serve the prebuilt files without rebuilding.
Increasing the number of slots cannot fix this dependency.

The daemon verifies up to 64 parent links and records up to 64 extra groups
per launch. A live or unverifiable recorded group prevents normal release
and recovery. Inspect uncertain tickets before attempting recovery.
Signals still target the original group. Processes that detach and lose
all verifiable ancestry before submission may not be recognized.

Run `python3 scripts/test_detached.py target/debug/puffkip` with a candidate
binary. The disposable fixture uses a real shim, a fake pnpm and a new
session with scaled reservations. Pass an old binary and `--baseline` to
reproduce the previous timeout.

## Session fairness

The default order remains FIFO with the usual adaptive memory backfill when enabled. Session rotation is optional and works even with one slot. Use the same state directory as the daemon.

```sh
puffkip policy set --fair --max-passes 2 --aging-seconds 30 --dry-run
puffkip policy set --fair --max-passes 2 --aging-seconds 30 --yes
puffkip policy show --live --json
puffkip why JOB_ID --json
puffkip policy set --no-fair --yes
```

A foreground trial can use `puffkip daemon --serial --fair` in a fresh isolated home. Explicit daemon mode flags select invocation defaults. Starting without flags reads the saved policy. Settings edits and `policy set --adaptive --max-active 3 --yes` preserve the chosen rotation and its limits. In adaptive mode `policy set --max-active 3 --yes` also works. Use `--fair` when changing either rotation limit. Before downgrading to a daemon that rejects unknown policy fields, disable rotation and verify the saved file with `policy show --json`. A full `policy reset --yes` restores all defaults.

* Each eligible session contributes its oldest ticket. Missing, conflicting and legacy session evidence share one FIFO lane. The daemon prefers a session absent from the last 160 distinct sessions served, then the least recently served, breaking ties by ticket. The only session key is the private enqueue digest. Attribution is a scheduling hint. A caller can declare a new session, but cannot override the safety checks or pass bounds.
* Every grant counts once against each earlier eligible waiter it passes. Cancelled tickets and cooldown holds are ineligible. Passing stops at **2 passes** or **30 seconds** by default, whichever comes first. The ranges are 0–8 and 1–600 seconds. Zero passes disables all overtaking, including backfill. A protected ticket can still wait behind older work. When first eligible in line, it gets the next safe opportunity. No elapsed time guarantees a start.
* A memory blocker can be crossed only under the adaptive backfill size, scan and pass limits as well, except on a host idle for three seconds. Serial rotation only reorders work that fits. Drain, pressure, CPU, freshness, uncertain ownership, cooldown, slot and memory rules remain in force. The order is fixed at offer time and safety is checked again on confirmation.
* For example, with A1 running, then A2, B1, C1 and A3 queued in that order, two passes allow B1 and C1 to start before A2. A3 cannot pass A2. If A2 has aged before the first slot opens, A2 keeps its place.
* In `why`, inspect `result.Job.decision.evidence.fairness` for `passes`, `max_passes`, `wait_ms`, `aging_ms`, `protected` and the selected ticket if one can run. Check the decision reasons for remaining blockers. The dashboard shows passes and age in the selected job details. A `plan` request has no queued session and previews a tail request.
* Live policy changes keep queue ages, passes and recent turns. Cancelling a waiter never clears another waiter's passes. A restart reloads the saved policy. Stream-bound pending requests become cancelled and unresolved grants remain fenced. The daemon discards the old turn order and monotonic timers, never recreates those requests and never retries a command.

For an isolated native smoke test, run `python3 -B scripts/test_fairness.py PATH_TO_BINARY` from the checkout. It imports the adjacent test helpers and needs one 32 MiB slot. It runs short shell fixtures with temporary homes. The deterministic Rust tests use synthetic capacity and clock inputs.

## Local prevention

Observe mode records confirmed trees locally without gating admission. Set PUFFKIP_NO_PROCESS_SCAN=1 in the daemon environment to disable scanning. Check `puffkip doctor` and the dashboard's `e` view for external builds and agent PATH coverage. Let existing work finish. Check the actual child shell with `command -v pnpm` before starting more work. For new agents use `puffkip agent -- agy` or `puffkip herdr run -- claude` with Standard shims enabled. An unknown scan cannot establish that the host is clear.

The local daemon applies the selected mode immediately. Only the guard preference persists in `prevention.json`. Commands require a running 0.8 daemon.

```sh
puffkip prevention status --json
puffkip prevention set guard --yes
puffkip plan -- pnpm typecheck
puffkip why JOB_ID --json
```

* Both modes sample same-user processes about every two seconds with one background scan at a time. Each pass has a 4096-entry and 350 ms collection budget. Puffkip excludes known launcher binaries and managed descendants. Two observations of the same external build root one to four seconds apart create a local incident. Guard also pauses new grants. Host available memory already reflects external usage, so Puffkip avoids subtracting RSS twice. Short bursts, escaped groups and inaccessible processes can escape classification.
* External recovery requires ten seconds of valid observations without a detected build, at most four seconds apart. A partial scan can count when the daemon itself is visible and the scanner directly confirms each tracked root has disappeared or changed identity using boot, PID and start time. If identity checks fail, the daemon keeps the root and interrupts recovery. `no_match_in_scope` describes the observed scope only. A second external build keeps the gate closed. A scan failure, changing managed roots or a stale result interrupts calm. Check for `tracked_alive` when a previously seen process survives, or `identity_unavailable` when a direct check fails. `scan_failed`, `scan_stale`, `scope_unavailable` and `managed_roots_changed` indicate insufficient scan evidence. Polling status does not advance the clock used for recovery.
* Five seconds of CPU at or above 90% or closed memory pressure activates the additional pressure gate. Ten seconds of CPU at or below 65% with open memory and no gap over 1.5 seconds clear it. Existing memory, swap, optional adaptive CPU and drain checks remain independent. Check `blocked`, `external_evidence` and `calm_ms` in prevention status. The calm counter advances only on observed readings.
* Two completed ordinary failures with codes 1–124 within 60 seconds or one confirmed scope OOM impose a 30-second cooldown on that command identity. The private key hashes the working directory, executable, arguments and workload mode. Only the digest crosses local IPC. Up to 128 failure records live in memory. Executable spellings and arguments matter. Older clients without a key cannot participate in identity matching. A successful completion clears pending failure history. Signals, unconfirmed exits and launch errors never imply OOM.
* `why` reports the reason and remaining milliseconds. A subsequent submission waits under its own ticket. Eligible unrelated work can proceed. No command is automatically submitted or retried. The guard never signals other processes or changes swap or services.

If coverage remains uncertain, inspect the host before using `puffkip prevention set observe --yes`. This explicitly removes the added guard and clears its transient counters. Existing safety checks still apply. Downgrading to 0.6 or 0.7 also stops enforcement because those versions ignore the preference. Check the saved mode again after upgrade.

### Scope capability

Linux doctor reports `scope_capability` and `scope_reason` from read-only cgroup v2 memory, busctl and user bus checks. A candidate still requires a successful transient scope attachment. Before releasing the child, Puffkip checks membership, reads back `memory.high`, `memory.max` and `memory.swap.max`, and captures the initial `memory.events` counter. Only a positive `oom_kill` delta is evidence of an OOM kill. An unavailable final counter stays unknown, including after scope removal. macOS limits remain advisory.

## SQLite storage and downgrade

Before upgrading, drain the queue, resolve outstanding jobs and stop the daemon. Keep a private backup of the **entire stopped state directory** on the same host. Do not copy an open database or combine snapshots. The first 0.9 daemon start takes the same exclusive lock as 0.6 through 0.8, validates JSON and commits a private staged database. It syncs the directory and replaces `state.json` with a marker that older daemons reject **before** renaming the staged file to `puffkip.db`. A restart before the marker retries JSON import. After the marker, startup completes the pending rename. Interrupted clients follow normal cancellation and uncertain-grant reconciliation. Never remove the marker to force startup.

Schema 1 stores jobs, append-only retained events, incidents, profiles, samples, projects and scheduler metadata. The host, drain state, ticket sequence and event sequence survive migration. Legacy rows have unknown timestamps and appear in `unknown_time` outside time-window totals. Local reports omit request IDs and command arguments. Keep job IDs opaque because deduplication requires them in private storage. `puffkip history --since 7d --limit 50`, `puffkip stats` and `puffkip incidents` open the database read-only. Byte totals describe requests, not measured peaks.

At startup and between batches, trim above 4096 jobs, 4096 nested IDs or 16384 events. During a continuous batch, admission pauses at 4352 jobs or nested IDs until clients finish. Keep unresolved jobs and the newest ticket. Never renumber. Retain the last 2048 incidents. A fixed-space membership filter can reject a fresh ID that collides with retired IDs. It errs toward refusing duplicates. For an expired MCP cursor record a gap, retain the pinned host and restart with `after=0` to read from the earliest retained event. A nonzero expired cursor returns an explicit error.

With the daemon stopped, run `puffkip db compact` to validate and vacuum free pages. Allow space for a second copy. Physical corruption, unknown schema versions and inconsistent queue counters stop startup. Preserve the affected files and restore a verified stopped backup only after reconciling any jobs started since that backup.

To return to a JSON version, drain and resolve the queue, stop the daemon and disable unattended updates. Back up the entire stopped directory. With the **new** CLI run `puffkip db export-legacy --yes`, then `puffkip rollback`. This replaces SQLite with the latest consistent JSON queue and global learning state. Start the selected daemon, verify the host and drain state, then resume explicitly. Never start the older daemon if export failed. Export refuses unresolved work, retired IDs or gaps that would lose duplicate protection or invalidate cursors. In that case keep a compatible SQLite version. Legacy JSON cannot represent historical timestamps or project-specific evidence.

### Cross-compilation

Both Linux musl targets use bundled SQLite, Zig 0.13.0 on PATH for C compilation and archiving, and Rust's bundled rust-lld. Install the Rust target first. For example, on a Linux x86_64 builder run `python3 scripts/package.py --target x86_64-unknown-linux-musl`. For ARM64 use `--target aarch64-unknown-linux-musl --emulator /usr/bin/qemu-aarch64`. The packaging workflow installs Zig in runner temporary storage. The C wrapper filters the redundant Rust target triple from cc-rs. A native musl toolchain may override both target-specific CC and AR variables.

## History and coverage

Run `puffkip timeline 42 --json` on the execution host. Replace 42 with the
numeric ticket. Times are Unix milliseconds. The latest 16 blocker transitions
are retained with each job. See `cancel` for requested cancellation, client
disconnect, offer failure, failed admission recheck, restart or recovery.
A missing timestamp stays null. Active waits and runs use the current clock.
Use `why` for a live decision and `origin` for attribution.

`puffkip performance --hours 24 --json` accepts 1–720 hours. Wait percentiles
use started jobs queued in the window. Counts group cancellations and the
last observed blocker by enqueue time. Peak and average concurrency use
overlapping reservation intervals clipped to the window, including idle time
in the average. An unresolved running reservation counts until resolution.
These are retained scheduler records. They exclude untracked processes.
Trimming jobs removes their history. Legacy jobs are counted separately.

R42 adds fields that keep the report honest. Existing fields are unchanged.

| Field | Meaning |
| --- | --- |
| `censored_wait_ms` | Wait of tickets that never started: still queued, cancelled, disconnected or rejected. `count`, `p50`, `p95`, `p99`, `max`, and `waiting` for those still queued. Read it beside `wait_ms`, which covers started jobs only and looks better when slow tickets are abandoned |
| `active_ms` | Time in the window with at least one job running |
| `active_concurrency` | Average simultaneous jobs over `active_ms` only. `actual_concurrency` keeps the whole-window average with idle time |
| `blocker_ms` | Time spent behind each blocker, as `total` and `by_reason`, from each ticket's retained blocker history. Each `top_blockers` entry also carries `ms`. Its `count` still counts the final blocker per ticket |

Blocker time uses at most the 16 retained transitions per ticket, so a ticket
that changed blocker more often undercounts its earliest spans.

### Trend

Normal use is the measurement. `puffkip trend` summarizes the last 14 local
days, or up to 90 with `--days`. `puffkip trend --by policy` has one row per
daemon version and policy, so a change can be judged with the work that
followed it. The daemon records a mark when it starts with a different
version or policy and when settings change. Work before the first mark
appears as `before records`.

| Column | Meaning |
| --- | --- |
| `JOBS`, `LOST` | Tickets queued in the period, and those that never started |
| `RUN`, `WAIT` | Added run and wait time |
| `P50`, `P95` | Wait percentiles over all tickets, including the lost ones |
| `2+` | Time with two or more jobs at once |
| `IDLE` | Time with jobs waiting and none running. JSON adds the part behind memory |
| `R/P` | Median reservation over measured peak |
| `EXT` | Observed builds outside the queue |

Findings follow the table when the latest period with 20 jobs or more shows a
long idle wait for memory, many outside builds, frequent under-reservation,
large over-reservation or many lost tickets. Each one names the next command
to run. The mix of work differs between periods, so compare more than one
figure. JSON adds under-reservations and uncertain tickets. The report is
limited by job retention and contains no ticket, path or project.

## Sizing and usage after R38

Reduce mode no longer oscillates. With fewer than three trusted local samples
it keeps the hardware-based initial reservation and host-level peaks. Since
0.23.2 it uses the runs of the other worktrees of the same repository package
until its own series converges. From a
clean streak of five to ten runs it glides in one direction from that start
to the evidence target, the largest of 1.5 × p90, 1.25 × the highest retained
peak, the persistent high-water mark and the class floor, rounded up to
256 MiB. Since 0.22.0 the high-water mark comes down by a sixteenth of its
distance to the current evidence with each trusted run, once the old peak has
left the retained rows. Failed or partial runs never lower it. A failure
measured from start to end, such as a red test, is neutral: it neither lowers
the reservation nor returns it to the fixed size. A fast or partially sampled success neither advances nor breaks the
streak. A killed or partially measured failure returns the reservation to at least the fixed size.
See [project reductions](CALIBRATION.md#project-reductions).

The usage tracker tolerates process churn. Short-lived children that appear
and exit between scans no longer discard the reading of stable jobs measured
in the same pass. `backfill_mib` accepts 0 to 4096.

## Live scope and OOM check

`scripts/verify_live_scope_oom.py` checks the two Linux claims that fixtures
cannot: that a `--scope` run really carries its limits, and that exceeding
them is a kernel OOM kill Puffkip records. Run it by hand from a checkout on
a Linux host with a systemd user manager.

```sh
python3 -B scripts/verify_live_scope_oom.py target/release/puffkip
```

It creates one temporary directory for HOME, PUFFKIP_HOME, the socket and the
database, and starts a private daemon there. An installed or running Puffkip
is never contacted. It starts `run --scope --mib 128`, reads `memory.high`,
`memory.max` and `memory.swap.max` from the transient scope and expects
exactly 134217728 in each. Then a bounded allocator inside a second scope
writes memory until the kernel kills it, the scope's own `memory.events` must
count an `oom_kill`, and `puffkip incidents` must hold one `scope_oom`
row for that ticket. The allocator stops by itself at four times the limit.

The last line starts with `PASS`, `SKIP`, `FAIL` or `INCONCLUSIVE`. It exits 0
on `SKIP`, which covers macOS, root, a missing user bus, cgroup v1, an
undelegated memory controller and less than eight times the limit available.
`INCONCLUSIVE` exits 2, for example when a loaded host never admits the job.
Do not run it in CI or on a host under memory pressure. It has not been
recorded on a Linux host yet, so the compatibility matrix still describes
OOM handling as fixture-verified.

`puffkip doctor` reports observed process coverage. Review `agent_action`
and `coverage_gap` for missing shims or direct Node and runtime invocations.
A partial scan cannot establish complete coverage. Prefer explicit
`puffkip run -- <command>` for builds that bypass a shim. Scans are local,
sampled and advisory. The guard can defer new grants on sustained evidence.

### Interpreting a reservation

Run `puffkip learning explain typecheck` from the package directory. The
nearest Cargo or JS package and project root contribute manifest and lock
contents to the private learning key. Changes start a separate generation.
Restoring the same inputs can recover retained evidence. Statistics still
group by root. Missing inputs retain the original key. Unsafe or unreadable
inputs, files over 4 MiB or inputs over 12 MiB together disable local advice.

With adaptive scheduling, compare `limit`, `configured_limit` and
`slot_reason` in decision evidence. Sustained CPU load, pressure and low
headroom can lower admission. Recovery adds at most one slot per five calm
seconds. Existing work keeps running. Serial stays at one.

Use `puffkip --json plan -- cargo build` or `puffkip why TICKET`. Forecasts
use successful same-project workload durations and elapsed times, with at
least three examples per modeled duration. Pressure, uncertain ordering and
missing data can prevent estimates. Null means unknown. A deficit describes
the current memory gap. Forecasts never grant capacity or promise start times.

### Dashboard and utility

Use Tab and Shift+Tab to change pages. Enter on Overview opens Jobs.
Enter in Jobs toggles the selected ticket detail. PgUp and PgDn scroll
the current panel. The Settings page summarizes daemon policy. Enter or
the s shortcut opens the existing editor. Edits still require confirmation.

The Learning table summarizes host samples. Use the CLI from a package
to see dependency-specific evidence. Reopen History for a new 24-hour
snapshot, or use `puffkip performance --hours 72 --json` for another window.
All measurements come from retained local data. They do not measure
counterfactual time savings.

* Utility includes tickets that started in the window, including running jobs.
  Its cumulative wait sums known queued-to-start intervals. Censored waits
  are reported separately in the main report.
* Groups count attributed starts and report aggregate wait and maximum
  sampled RSS for up to six agents and six short project codes. Missing
  attribution and truncation can make group totals smaller than starts.
* Reservation error compares requested bytes with observed peak RSS.
  Sampling can miss peaks. No measured peaks means no error estimate.
* Pressure waits count affected starts, while incident counts use the time
  of each recorded incident. External episodes have their own bounded ledger.
  Missing legacy timestamps cannot place an incident inside a window.
