# Calibration against fixed FIFO

**Keep admission fixed.** Both offline traces finished 390 ms sooner under predicted reservations, but unexpected peaks consumed the protected margin. The original shadow estimate remains informational. Serial admission is the default. Adaptive slots and the guarded tree-based increases below are independent options.

| Trace | Policy | Completion (ms) | Minimum headroom (MiB) | Sum of absolute errors (MiB) | Largest shortfall (MiB) |
| --- | --- | ---: | ---: | ---: | ---: |
| Cold Cargo | Fixed | 2400 | +146 | 16330 | 1080 |
| Cold Cargo | Predicted | 2010 | −1904 | 13850 | 3560 |
| Incremental rustc | Fixed | 900 | +746 | 6220 | 480 |
| Incremental rustc | Predicted | 510 | −1454 | 3980 | 2720 |

Each run underestimated one job. Its shortfall was also the maximum resident memory outside reservations. Every launch had a grant, every job finished and neither policy launched a duplicate. Negative headroom measures how far available memory fell below the 2048 MiB margin.

## Reproduce the comparison

Run `cargo test --locked --test calibration` from the repository root. [The test](../tests/calibration.rs) drives the production decision function with monotonic time and fresh samples. Each policy starts with 11671 MiB total and 8394 MiB available. The simulator allows two active jobs to expose overlap. Each job holds its full actual peak until completion. There is no background load or kernel pressure simulation.

At each timestamp, release completed jobs, record their observations, process arrivals in order and evaluate the FIFO head. The test reconstructs the history from prior completions at every decision. The model uses the fixed 5120 MiB until three samples are available, then the nearest-rank 90th percentile plus 20% rounded up. Duration uses the nearest-rank median. The live estimator retains 32 samples per profile and mode on each host.

## Cold Cargo

Start with empty history.

| Submit ms | ID | Profile | Mode | Actual peak MiB | Duration ms | Note |
| ---: | ---: | --- | --- | ---: | ---: | --- |
| 0 | 1 | Cargo | Cold | 2000 | 600 | cold fallback |
| 10 | 2 | Cargo | Cold | 2200 | 500 | cold fallback |
| 20 | 3 | Cargo | Cold | 2100 | 400 | cold fallback |
| 1500 | 4 | Cargo | Cold | 2050 | 400 | first adaptive estimate (3 samples) |
| 1510 | 5 | Cargo | Cold | 2000 | 300 | overlaps job 4 under prediction |
| 1520 | 6 | Cargo | Cold | 6200 | 200 | unexpected peak |

Job 6 starts at 1810 ms in the prediction run. Its estimate uses completed jobs 1, 2, 3 and 5. Job 4 is still consuming 2050 MiB when job 6 consumes 6200 MiB, leaving just 144 MiB available.

## Incremental rustc

Seed the history with these measurements.

| Peak MiB | Duration ms |
| ---: | ---: |
| 2100 | 250 |
| 2300 | 350 |
| 2200 | 300 |
| 2400 | 400 |

| Submit ms | ID | Profile | Mode | Actual peak MiB | Duration ms | Note |
| ---: | ---: | --- | --- | ---: | ---: | --- |
| 0 | 1 | Rustc | Incremental | 2200 | 400 | warm history |
| 10 | 2 | Rustc | Incremental | 2300 | 300 | overlaps job 1 under prediction |
| 20 | 3 | Rustc | Incremental | 5600 | 200 | unexpected peak |
| 25 | 2 | Rustc | Incremental | 2300 | 300 | duplicate submission, ignored |

The predicted run starts job 3 at 310 ms after job 2 finishes. Its estimate uses the four initial samples and job 2. Job 1 still holds 2200 MiB. The unexpected 5600 MiB peak leaves 594 MiB available. Both policies ignore the second submission of ID 2.

## Local tree history

Use a running 0.9 daemon on the execution host. Read the dashboard diagnostics with `d` or inspect individual records through the CLI.

```sh
puffkip learning status
puffkip learning show typecheck
puffkip learning show cargo-incremental --json
puffkip plan --mode cold -- cargo build
puffkip run --mode incremental -- cargo check
```

The default mode is `observe`. Use `puffkip learning set apply --yes` to allow increases, `puffkip learning set observe --yes` to stop applying them or `puffkip learning set off --yes` to stop recording and applying. Off retains earlier data. `puffkip learning clear --yes` erases both tree and legacy calibration history and retains the selected mode. Clear and off discard in-flight measurements. To keep history empty, turn learning off before clearing.

The private learning tables in `puffkip.db` contain settings, at most 32 recent samples per workload, qualification and high-water values. No paths, argv, project names, job IDs or agent IDs are stored there. Typecheck, lint, test, build, Vite, Vitest, rustc and Cargo use separate buckets. Label cold and incremental Cargo explicitly. Unlabelled Cargo has its own bucket. `learning show` combines host-wide evidence. Project learning uses separate bounded series. Docker runs outside the attributed tree and receives no learned adjustment.

The daemon samples tree RSS approximately every half second. A row contains the greatest observed tree sum, elapsed milliseconds since binding, reading count and outcome flags. Short-lived children, pages shared across processes and missed intervals can distort sums. A complete row requires at least three readings, bounded gaps and a recent final reading. This does not prove a continuous peak. Only successful complete rows with positive duration and peak enter the nearest-rank P90 and median duration. Confidence is none, low at one sample, medium at three and high at five. Confidence counts observations and cannot predict an unseen outlier.

* `empirical_bytes` is P90 plus 25% rounded up, with no floor. It is informational and can be null.
* `report.recommended_bytes` protects the fixed base, P90 plus 25%, all observed peaks plus 10% and the previous high-water recommendation. Partial or failed runs can raise the bound but never reduce it. Each trusted run lowers an outdated high-water value by a sixteenth of its distance to the current evidence.
* `automatic_bytes` is the current default request. Apply mode requires five qualifying rows before the first increase. Once qualified, the high-water protection survives eviction and then fades with trusted runs. Explicit `--mib` and adapter overrides keep their exact values. Sampled peaks never provide resident-memory credit.

The older `estimate` uses separate process-level data. Use the [stopped downgrade procedure](OPERATIONS.md#sqlite-storage-and-downgrade) before starting a JSON daemon. Versions before 0.8 ignore the exported learning settings. On downgrade avoid mode-labelled legacy observations when collection must stay off. Recheck the saved mode after returning to 0.8. No legacy peak is promoted into the tree history.

## Project reductions

`puffkip stats --project . --since 7d` counts retained jobs by outcome and workload. `puffkip learning explain typecheck --json` explains sizing in the current directory. Inspect `automatic_bytes`, `reason`, `rows`, `advice.streak` and `advice.p90_bytes`. The report summarizes all trusted retained measurements. Advice evaluates only the trailing clean sequence and applies separate peak guardrails. Use `puffkip plan -- pnpm typecheck` to see the actual decision. Recheck after switching directories or changing the policy.

The CLI finds the nearest Git root, including worktree marker files. Otherwise it prefers a pnpm workspace, then a Cargo or package manifest, then the current canonical directory. The upward search stops after 64 ancestors and skips symlink markers. An installation-specific random salt and canonical root produce a SHA-256 digest locally. No project name or source path is needed in the database. Two installations do not share this key. Treat the database as private because someone holding both salt and digest can test likely paths. Moving a project or exporting and importing JSON starts a new project history.

The 128 most recently used project and repository keys are kept. Each retains up to 32 rows per workload. Job statistics use the separate job retention window. Cold Cargo and incremental Cargo are distinct. Docker never receives project adjustments. A missing project identity cannot authorize a reduction. Off stops recording and applying, including project assignment for new jobs. Clear removes the learning rows and project associations from retained jobs while keeping job outcomes and tickets. Both operations discard in-flight measurements.

* `observe` is the default. `apply` allows host-wide increases only. Only `puffkip learning set reduce --yes` enables project-specific reductions. Explicit `--mib` and nonzero adapter overrides always take precedence.
* In adaptive Reduce with a known project and 2–8 slots, a cold project starts at the per-slot share of total memory after the safety margin, rounded up to 256 MiB and capped at the fixed estimate. Vitest, test and lint keep at least 60% of the fixed estimate. Typecheck, Vite and build keep at least 80%. Missing hardware, serial operation, Docker and other profiles retain the existing sizing rules.
* When this lowers the baseline, the largest retained host peak for that class plus 25% sets a floor until three trusted project samples exist. A local peak plus 50% also sets a floor. A killed or partially measured failure restores at least the fixed amount. A failure measured from start to end changes nothing beyond its peak. See `hardware_bytes`, `bootstrap` and `automatic_bytes` in the explanation. The initial sizing may be lower than the amount allowed after graduation, so a request can grow at sample ten.
* From five consecutive clean measurements the reservation glides from the cold start to the evidence target and reaches it at ten, or at seven when all peaks lie within 15%. Clean means successful, complete, at least one second long and with at least three readings. The target is never below the class floor.
* The request must also cover the streak P90 plus 50% and every retained peak plus 25%. A killed or partially measured failure resets the sequence and restores at least the fixed request. A larger peak can immediately raise the reservation. The peak bound remains until that measurement leaves the window. No historical RSS offsets live reserved growth.
* Since 0.23.2 a standard command started at the root of a package is also recorded under a repository key: a salted digest of the common Git directory, the package path inside it and the command, without manifest contents. `pnpm test` never sizes `pnpm build`. A project whose own clean streak is shorter than ten uses the repository rows when their streak is longer. The high-water floors of both apply. A project that retains a killed or partially measured failure uses only its own rows. Projects outside Git share nothing. Outside bounded Vitest, the standard commands are the `build`, `check`, `lint`, `test` and `typecheck` scripts and plain `next build`, `tsc`, `vite build` and `vitest run`. Apart from the Vitest paths below, a filter, a target, a custom script name such as `test:unit` or an unrecognized option keeps the run in its own project. So does Cargo, because a warm target directory says nothing about a cold one, and `--scope`, because its hard limit must not come from another worktree. Automatic nested work is accepted when it fits what its outer run reserved before any evidence, so a learned reduction does not turn it away.
* `vitest run` limited to paths, without other sizing options, is also recorded under a repository key of its own, one per package and worker limit. The paths themselves are not part of the key, so a new worktree starts from what earlier selections measured, and the largest one protects the rest. Whole suites never use these rows, in this worktree or another: whole suites, path selections and Vitest runs without a standard form keep separate project rows. Rows recorded before the split stay with the last group. Each path must be a test file or lie at least two levels deep, because `packages` alone can match the whole suite. An option that could take the next argument as its value, `--coverage`, `--root` or a path outside the package keeps the run in its own project.
* Vitest with only named test files and `--maxWorkers=1` keeps separate project and repository rows, and starts at 40% of the fixed estimate. The series begins empty after an update, so a bounded run nested in an outer `--mib` below 2048 is rejected until it has evidence. The largest Vitest peak on the host, whole suites included, still sets a floor until three clean bounded runs exist. `learning explain` describes the usual command of a workload, such as `pnpm typecheck` or `vitest run`. Use `puffkip plan -- COMMAND` for a bounded run.
* A sampled tree can miss short spikes. Large inputs, dependency changes and concurrent tools can invalidate past measurements. Use an explicit reservation for atypical work. These settings never override host pressure, drain or uncertainty checks.

Project history is absent from legacy JSON. Stopped export converts `reduce` to `observe` so downgrading and upgrading cannot silently reactivate discounts. Keep a stopped backup before export.
