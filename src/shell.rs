//! Locate simple commands inside a shell command line without executing it.
//!
//! The scanner only reports byte offsets. Callers insert text there and leave
//! every other byte alone, so quoting, redirections and operators survive.

/// One shell word as written, quotes removed when `literal`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Word {
    /// The value for a literal word. The raw source text otherwise.
    pub text: String,
    /// False when the shell would expand any part of the word.
    pub literal: bool,
}

/// One simple command that a prefix can safely precede.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Site {
    /// Byte offset of the command word, after assignments and shell keywords.
    pub at: usize,
    /// Leading `NAME=value` words.
    pub assignments: Vec<Word>,
    /// The command word and its arguments, without redirections.
    pub words: Vec<Word>,
}

/// List the simple commands in source order. `Err` explains why the text is
/// not understood with certainty. Callers must then leave it unchanged.
pub(crate) fn sites(_command: &str) -> Result<Vec<Site>, &'static str> {
    Err("not implemented")
}
