// Managed by Puffkip. Removed with: puffkip integrations disable __CLIENT__ --hooks
import { execFile } from "node:child_process";

const EXE = __PUFFKIP_EXE__;
const CLIENT = "__CLIENT__";

// The only output accepted from Puffkip is a replacement shell command.
// Let the agent execute it with its own approval, timeout and output handling.
export default function register(pi) {
  pi.on("tool_call", async (event, ctx) => {
    if (event.toolName !== "bash" || typeof event.input?.command !== "string") return;
    const command = await query(event.input.command, ctx.cwd);
    if (!command) return;
    if (CLIENT === "omp") return { input: { ...event.input, command } };
    event.input.command = command;
  });
}

function query(command, cwd) {
  return new Promise((resolve) => {
    try {
      const child = execFile(
        EXE,
        ["hook", CLIENT],
        { cwd, timeout: 3000, maxBuffer: 2 * 1024 * 1024, encoding: "utf8" },
        (error, stdout) => {
          if (error || !stdout) return resolve(null);
          try {
            const answer = JSON.parse(stdout);
            resolve(typeof answer?.command === "string" ? answer.command : null);
          } catch {
            resolve(null);
          }
        },
      );
      child.stdin.on("error", () => resolve(null));
      child.stdin.end(JSON.stringify({ command, cwd }));
    } catch {
      resolve(null);
    }
  });
}
