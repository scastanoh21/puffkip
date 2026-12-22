# Execution model

## Locality

Each machine schedules its own work even when offline. Herdr is a primary local client on macOS and Linux. Orca and bare shells are optional peers. One scheduler per user on the execution host, with a private runtime directory and local database. No distributed locks or global scheduler. Memory, pressure, profile samples, grants and job IDs are host-scoped. Separate users consume visible capacity but cannot share a grant in v1. Include the host identity in every client view and event cursor.

A Mac editing a remote project queries a separately selected server via SSH stdio. Resolve repository and revision explicitly before running inside the destination shell. Never infer remote paths from local cwd. Do not start a local reservation for a remote command. Treat a network failure as an unknown outcome.

## Policy and replay

Model monotonic time and input measurements explicitly. A pure decision function returns ordered blockers and evidence. Use saturating integer bytes, a single serialized admission transaction and a stable FIFO ticket. Default to one heavy operation. Ordinary commands bypass scheduling. Fail closed on stale required measurements. Reject impossible requests with a diagnostic. An empty queue never overrides the host margin.

Synthetic Linux scenario: 11671 MiB RAM, 8394 MiB available, 2048 MiB protected. One external build requests 6144 MiB and two compilers request 5120 MiB each. Admit the build only, then each compiler in order after release and fresh samples. At 913 MiB available admit none. Test both an unrelated external process and an idle queue. Free budget equals available less margin and pending reserved growth not yet resident. Respect stricter ancestor limits. Never count observed usage twice.

Linux reads MemAvailable, PSI full avg10, swap-out page deltas and cgroup v2. Pilot knobs include 1% PSI close or 8 MiB/s swap-out sustained for 5 seconds and recovery below 0.5% and 1 MiB/s for 30 seconds. Keep the stable window across idle time. Validate a configurable 1 GiB swap floor only on hosts with configured swap.

macOS needs native memory accounting, pressure notifications and swap activity. Calibrate for unified memory, reclaimable pages, compression and dynamic swap. Do not apply a Linux swap floor or synthesize PSI. Expose metric quality and degraded mode in doctor. Never claim kernel-enforced cgroup limits on macOS.

## Lifecycle

Start with one Rust binary. Suggested modules include policy, coordinator, durable state, protocol, platform, runner and client adapters. Tokio, Clap, SQLite, Serde and a versioned size-bounded Unix socket are reasonable defaults. Keep the daemon outside task limits. Authenticate peer UID. Avoid storing secrets, full argv, environment or output by default.

Client retains cwd, environment, streams and exact argv. Serialize reservations with events and persist a request ID, lifecycle generation and launch identity. Require verified permission before executing. Preserve exit codes, stdout, stderr and signals. A disconnected waiter cancels before grant. Never blindly replay a granted command. Guard against PID reuse using boot and process start identity. Reconcile live workers before granting after restart. Separate main exit from final release, including descendants. Validate nested membership independently of an environment variable. Reject incompatible upgrades without waiting on oneself.

Linux can attach a gated runner to a systemd user scope with MemoryHigh, MemoryMax and MemorySwapMax when available. Check actual controller support. Distinguish OOM by evidence, not exit code alone. macOS needs a process group and descendant reconciliation. Expose uncertainty, retain ambiguous reservations and support explicit audited recovery.

Treat Docker BuildKit as external even if a local docker CLI runs within a scope. Reserve the entire outer operation. Do not assume the builder stopped after a client disconnect. On macOS the engine runs in a virtual machine that keeps its memory. Reserve only what it can still grow. A separate bounded builder is optional. Do not mutate existing Docker state. Distinguish persistent service usage from temporary compilation.

## Integrations

Detect HC_TERMINAL_ID and enrich through hc get only when available. Keep parent relationships and execution host. Distinguish Herdr Core from the Herdr TUI. Orca context can use orca worktree current --json inside a managed workspace. Treat terminal handles as transient. Fall back to Git common directory and worktree or a generic shell. Avoid injecting text into terminals.

The shared skill wraps individual expensive commands, checks why on delays and reuses request IDs. Read-only MCP tools expose status, plan by profile, why and events, with scoped redacted results. No general shell execution through MCP. Skills and MCP do not guarantee command interception. Opt-in adapters require measured coverage and recursion tests.

## Prior art

Study [ATS](https://github.com/Natsuki-Kaede/AgentTaskScheduler/tree/91c75fa69afa6c5f1488ce52176cd9cb9abe24d3) for command prediction and recovery, and [aq](https://github.com/creatorofuniverses/agent-queue/tree/17099b08a179e9e36b34819ea83b57e97328bb26) for resource isolation and external reservations. Develop from these requirements independently. Evaluate total completion time, worst pressure, untracked work and duplicate launches with matching traces.
