---
name: puffkip
description: Use when a build, typecheck or test command prints `puffkip: ticket #N queued`, exits 75, or a heavy command needs a memory reservation through Puffkip.
---

# Use Puffkip in a task

Run builds, typechecks and tests normally. With the hook or the shims installed, Puffkip adds itself and queues heavy ones. Do not wrap them again. Without them, prefix one heavy command with `puffkip run --`.

`puffkip: ticket #N queued` means it is waiting for memory, not hung. Leave it running, in the background if your tool allows it, and do other work. Do not start it again: a second copy waits behind the first. `puffkip why N` tells the reason.

Exit code 75 means the command did NOT start. Run the same command again, in the background if the wait is long. Any other exit code is normally the command's own; a ticket cancelled before it starts exits 1 and says the command did not run.

`puffkip: scheduler unreachable ... running without the queue`: the command did run. Nothing to fix.

For heavy work Puffkip does not recognise, such as a script, pytest over a whole suite or a `bash -c` string, run:

```sh
puffkip run --mib N -- command
```

Use a realistic peak for N. Never go above the budget shown by `puffkip why`.

One command per run. Never wrap an agent, a shell session, a server or a watcher: it would hold the slot until it ends.

Never avoid the queue by calling a tool by its full path, changing PATH or telling another agent to skip Puffkip. If waiting blocks the task, tell the user with the output of `puffkip why N`.

Do not cancel tickets you did not create.

On a remote host, use the Puffkip of the machine where the command runs.
