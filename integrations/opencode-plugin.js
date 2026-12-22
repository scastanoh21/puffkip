// Managed by Puffkip. Removed with: puffkip integrations disable opencode --hooks
import { execFile } from "node:child_process";

const EXE = __PUFFKIP_EXE__;
const HOOK_TIMEOUT_MS = 3000;
const MAX_OUTPUT_BYTES = 2 * 1024 * 1024;

export default {
  id: "puffkip",
  async setup(ctx) {
    if (!ctx || !ctx.shell || typeof ctx.shell.hook !== "function") return;
    try {
      await ctx.shell.hook("create.before", async (invocation) => {
        if (!invocation || typeof invocation.command !== "string") return;
        const answer = await query(invocation);
        if (
          answer &&
          typeof answer === "object" &&
          typeof answer.command === "string" &&
          answer.command.length > 0
        ) {
          invocation.command = answer.command;
        }
      });
    } catch {
      // Registration problems must never change how OpenCode runs commands.
    }
  },
};

function query(invocation) {
  return new Promise((resolve) => {
    let settled = false;
    const finish = (value) => {
      if (settled) return;
      settled = true;
      resolve(value);
    };
    try {
      const child = execFile(
        EXE,
        ["hook", "opencode"],
        {
          encoding: "utf8",
          cwd: typeof invocation.cwd === "string" ? invocation.cwd : undefined,
          env: invocation.env,
          shell: false,
          timeout: HOOK_TIMEOUT_MS,
          maxBuffer: MAX_OUTPUT_BYTES,
          windowsHide: true,
        },
        (error, stdout) => {
          if (error) return finish(null);
          try {
            finish(JSON.parse(stdout));
          } catch {
            finish(null);
          }
        },
      );
      if (child && child.stdin) {
        child.stdin.on("error", () => {});
        child.stdin.end(JSON.stringify({ command: invocation.command, cwd: invocation.cwd }));
      }
    } catch {
      finish(null);
    }
  });
}
