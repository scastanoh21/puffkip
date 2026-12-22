//! Pre-shell hooks that place `puffkip run --agent` before recognized builds.

use clap::{Subcommand, ValueEnum};
use std::io;

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
    Opencode,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Answer one Claude Code PreToolUse event from standard input.
    #[command(hide = true)]
    Claude,
    /// Answer one Codex PreToolUse event from standard input.
    #[command(hide = true)]
    Codex,
    /// Answer one OpenCode shell event from standard input.
    #[command(hide = true)]
    Opencode,
    /// Show what the hook would do with a shell command, without running it.
    Explain {
        /// The complete shell command, as one argument.
        command: String,
    },
}

pub fn execute(_command: Command, _json: bool) -> io::Result<i32> {
    Err(io::Error::other("not implemented"))
}

/// The text of the managed OpenCode plugin for this executable.
#[allow(dead_code)]
pub(crate) fn opencode_plugin(_exe: &str) -> String {
    String::new()
}

/// The shell command that Claude Code or Codex runs for each event.
#[allow(dead_code)]
pub(crate) fn installed_command(_agent: Agent, _exe: &str) -> String {
    String::new()
}
