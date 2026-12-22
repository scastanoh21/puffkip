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

const MAX_INPUT: usize = 256 * 1024;
const MAX_DEPTH: usize = 64;

/// List the simple commands in source order. `Err` explains why the text is
/// not understood with certainty. Callers must then leave it unchanged.
pub(crate) fn sites(command: &str) -> Result<Vec<Site>, &'static str> {
    if command.len() > MAX_INPUT {
        return Err("command longer than 256 KiB");
    }
    if command.as_bytes().contains(&0) {
        return Err("NUL byte in command");
    }
    if command.is_empty() {
        return Ok(Vec::new());
    }
    let mut parser = Parser::new(command);
    parser.parse_top()?;
    let mut sites = parser.sites;
    sites.sort_by_key(|site| site.at);
    Ok(sites)
}

fn char_len_at(src: &str, pos: usize) -> usize {
    src[pos..].chars().next().map_or(1, char::len_utf8)
}

#[derive(Clone)]
struct WordTok {
    start: usize,
    end: usize,
    word: Word,
    value: String,
    keyword_eligible: bool,
}

#[derive(Clone)]
enum TokKind {
    Word(WordTok),
    Newline,
    Semi,
    Amp,
    AndIf,
    OrIf,
    Pipe,
    PipeAmp,
    LParen,
    RParen,
    Redir,
    HereDoc(bool),
}

#[derive(Clone)]
struct Token {
    kind: TokKind,
    start: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reserved {
    If,
    Then,
    Elif,
    Else,
    Fi,
    While,
    Until,
    Do,
    Done,
    For,
    In,
    Select,
    Case,
    Function,
    Coproc,
    LBrace,
    RBrace,
    Bang,
    Time,
    Command,
    Builtin,
    Exec,
    Noglob,
    Nocorrect,
    DoubleBracket,
}

fn reserved_word(value: &str) -> Option<Reserved> {
    Some(match value {
        "if" => Reserved::If,
        "then" => Reserved::Then,
        "elif" => Reserved::Elif,
        "else" => Reserved::Else,
        "fi" => Reserved::Fi,
        "while" => Reserved::While,
        "until" => Reserved::Until,
        "do" => Reserved::Do,
        "done" => Reserved::Done,
        "for" => Reserved::For,
        "in" => Reserved::In,
        "select" => Reserved::Select,
        "case" => Reserved::Case,
        "function" => Reserved::Function,
        "coproc" => Reserved::Coproc,
        "{" => Reserved::LBrace,
        "}" => Reserved::RBrace,
        "!" => Reserved::Bang,
        "time" => Reserved::Time,
        "command" => Reserved::Command,
        "builtin" => Reserved::Builtin,
        "exec" => Reserved::Exec,
        "noglob" => Reserved::Noglob,
        "nocorrect" => Reserved::Nocorrect,
        "[[" => Reserved::DoubleBracket,
        _ => return None,
    })
}

fn reserved_name(reserved: Reserved) -> &'static str {
    match reserved {
        Reserved::If => "if",
        Reserved::Then => "then",
        Reserved::Elif => "elif",
        Reserved::Else => "else",
        Reserved::Fi => "fi",
        Reserved::While => "while",
        Reserved::Until => "until",
        Reserved::Do => "do",
        Reserved::Done => "done",
        Reserved::For => "for",
        Reserved::In => "in",
        Reserved::Select => "select",
        Reserved::Case => "case",
        Reserved::Function => "function",
        Reserved::Coproc => "coproc",
        Reserved::LBrace => "{",
        Reserved::RBrace => "}",
        Reserved::Bang => "!",
        Reserved::Time => "time",
        Reserved::Command => "command",
        Reserved::Builtin => "builtin",
        Reserved::Exec => "exec",
        Reserved::Noglob => "noglob",
        Reserved::Nocorrect => "nocorrect",
        Reserved::DoubleBracket => "[[",
    }
}

fn is_closing_reserved(reserved: Reserved) -> bool {
    matches!(
        reserved,
        Reserved::Then
            | Reserved::Elif
            | Reserved::Else
            | Reserved::Fi
            | Reserved::Do
            | Reserved::Done
            | Reserved::RBrace
    )
}

fn assignment_prefix_len(raw: &str) -> Option<usize> {
    let bytes = raw.as_bytes();
    let first = *bytes.first()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut index = 1;
    while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
        index += 1;
    }
    if index + 1 < bytes.len() && bytes[index] == b'+' && bytes[index + 1] == b'=' {
        return Some(index + 2);
    }
    if index < bytes.len() && bytes[index] == b'=' {
        return Some(index + 1);
    }
    None
}

fn is_array_element_assignment(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let first = match bytes.first() {
        Some(&byte) => byte,
        None => return false,
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    let mut index = 1;
    while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
        index += 1;
    }
    if index >= bytes.len() || bytes[index] != b'[' {
        return false;
    }
    let mut close = index + 1;
    while close < bytes.len() && bytes[close] != b']' {
        close += 1;
    }
    if close >= bytes.len() {
        return false;
    }
    let rest = &bytes[close + 1..];
    rest.starts_with(b"=") || rest.starts_with(b"+=")
}

fn is_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    let first = match bytes.first() {
        Some(&byte) => byte,
        None => return false,
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn is_special_param(byte: u8) -> bool {
    matches!(
        byte,
        b'@' | b'*' | b'#' | b'?' | b'-' | b'$' | b'!' | b'0'..=b'9'
    )
}

fn is_double_bracket_closer_after(byte: u8) -> bool {
    matches!(
        byte,
        b' ' | b'\t' | b'\n' | b'\r' | b';' | b'&' | b'|' | b'<' | b'>' | b')'
    )
}

struct Heredoc {
    delim: String,
    strip_tabs: bool,
}

#[derive(Clone, Copy)]
enum Stop {
    Eof,
    RParen,
    RBrace,
    Keywords(&'static [&'static str]),
}

struct SimpleState {
    assignments: Vec<Word>,
    words: Vec<Word>,
    cmd_offset: Option<usize>,
    wrapper_offset: Option<usize>,
    wrapper_words: Vec<Word>,
    force_command_next: bool,
}

impl SimpleState {
    fn new() -> Self {
        Self {
            assignments: Vec::new(),
            words: Vec::new(),
            cmd_offset: None,
            wrapper_offset: None,
            wrapper_words: Vec::new(),
            force_command_next: false,
        }
    }
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    sites: Vec<Site>,
    pending: Vec<Heredoc>,
    depth: usize,
    peeked: Option<Token>,
    has_peek: bool,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            sites: Vec::new(),
            pending: Vec::new(),
            depth: 0,
            peeked: None,
            has_peek: false,
        }
    }

    fn parse_top(&mut self) -> Result<(), &'static str> {
        let _ = self.parse_list(Stop::Eof)?;
        if !self.pending.is_empty() {
            return Err("unterminated heredoc");
        }
        Ok(())
    }

    fn enter_depth(&mut self) -> Result<(), &'static str> {
        if self.depth >= MAX_DEPTH {
            return Err("nesting too deep");
        }
        self.depth += 1;
        Ok(())
    }

    fn fill_peek(&mut self) -> Result<(), &'static str> {
        if !self.has_peek {
            self.peeked = self.lex()?;
            self.has_peek = true;
        }
        Ok(())
    }

    fn peek_token(&mut self) -> Result<Option<Token>, &'static str> {
        self.fill_peek()?;
        Ok(self.peeked.clone())
    }

    fn take(&mut self) -> Result<Option<Token>, &'static str> {
        self.fill_peek()?;
        self.has_peek = false;
        Ok(self.peeked.take())
    }

    fn skip_newlines(&mut self) -> Result<(), &'static str> {
        loop {
            let peek = self.peek_token()?;
            if matches!(
                peek.as_ref().map(|token| &token.kind),
                Some(TokKind::Newline)
            ) {
                self.take()?;
            } else {
                return Ok(());
            }
        }
    }

    fn peek_reserved(&mut self) -> Result<Option<Reserved>, &'static str> {
        let peek = self.peek_token()?;
        if let Some(Token {
            kind: TokKind::Word(word),
            ..
        }) = peek
            && word.keyword_eligible
        {
            return Ok(reserved_word(&word.value));
        }
        Ok(None)
    }

    fn peek_word_keyword(&mut self, keyword: &str) -> Result<bool, &'static str> {
        let peek = self.peek_token()?;
        Ok(matches!(
            peek,
            Some(Token {
                kind: TokKind::Word(word),
                ..
            }) if word.keyword_eligible && word.value == keyword
        ))
    }

    fn peek_literal_word(&mut self, text: &str) -> Result<bool, &'static str> {
        let peek = self.peek_token()?;
        Ok(matches!(
            peek,
            Some(Token {
                kind: TokKind::Word(word),
                ..
            }) if word.word.literal && word.word.text == text
        ))
    }

    fn skip_bangs(&mut self) -> Result<(), &'static str> {
        loop {
            if self.peek_reserved()? == Some(Reserved::Bang) {
                self.take()?;
            } else {
                return Ok(());
            }
        }
    }

    fn at_command_start(&mut self) -> Result<bool, &'static str> {
        let peek = self.peek_token()?;
        let token = match peek {
            Some(token) => token,
            None => return Ok(false),
        };
        match token.kind {
            TokKind::RParen
            | TokKind::Semi
            | TokKind::Amp
            | TokKind::AndIf
            | TokKind::OrIf
            | TokKind::Pipe
            | TokKind::PipeAmp
            | TokKind::Newline => Ok(false),
            TokKind::Word(word) if word.keyword_eligible => {
                if let Some(reserved) = reserved_word(&word.value) {
                    Ok(!is_closing_reserved(reserved))
                } else {
                    Ok(true)
                }
            }
            _ => Ok(true),
        }
    }

    fn parse_list(&mut self, stop: Stop) -> Result<bool, &'static str> {
        let mut any = false;
        loop {
            while matches!(
                self.peek_token()?.as_ref().map(|token| &token.kind),
                Some(TokKind::Newline)
            ) {
                self.take()?;
            }
            let peek = self.peek_token()?;
            match peek {
                None => {
                    if matches!(stop, Stop::Eof) {
                        return Ok(any);
                    }
                    return Err("unexpected end of input");
                }
                Some(Token {
                    kind: TokKind::RParen,
                    ..
                }) => {
                    if matches!(stop, Stop::RParen) {
                        return Ok(any);
                    }
                    return Err("unexpected )");
                }
                Some(Token {
                    kind: TokKind::Word(ref word),
                    ..
                }) if word.keyword_eligible => {
                    if let Some(reserved) = reserved_word(&word.value) {
                        if reserved == Reserved::RBrace {
                            if matches!(stop, Stop::RBrace) {
                                return Ok(any);
                            }
                            return Err("unexpected }");
                        }
                        if is_closing_reserved(reserved) {
                            if let Stop::Keywords(keywords) = stop
                                && keywords.contains(&reserved_name(reserved))
                            {
                                return Ok(any);
                            }
                            return Err("unexpected reserved word");
                        }
                    }
                }
                _ => {}
            }
            let bad_separator = matches!(
                peek.as_ref().map(|token| &token.kind),
                Some(TokKind::Semi)
                    | Some(TokKind::Amp)
                    | Some(TokKind::AndIf)
                    | Some(TokKind::OrIf)
                    | Some(TokKind::Pipe)
                    | Some(TokKind::PipeAmp)
            );
            if bad_separator {
                return Err("unexpected separator");
            }
            self.parse_list_item()?;
            any = true;
            match self.peek_token()? {
                None => {}
                Some(Token {
                    kind: TokKind::Newline,
                    ..
                }) => {
                    self.take()?;
                }
                Some(Token {
                    kind: TokKind::Semi | TokKind::Amp,
                    ..
                }) => {
                    self.take()?;
                }
                Some(Token {
                    kind: TokKind::RParen,
                    ..
                }) => {}
                Some(Token {
                    kind: TokKind::Word(ref word),
                    ..
                }) if word.keyword_eligible
                    && reserved_word(&word.value).is_some_and(is_closing_reserved) => {}
                Some(_) => return Err("expected command separator"),
            }
        }
    }

    fn parse_list_item(&mut self) -> Result<(), &'static str> {
        self.parse_pipeline()?;
        loop {
            let peek = self.peek_token()?;
            let is_logical = matches!(
                peek.as_ref().map(|token| &token.kind),
                Some(TokKind::AndIf) | Some(TokKind::OrIf)
            );
            if !is_logical {
                return Ok(());
            }
            self.take()?;
            self.skip_newlines()?;
            if !self.at_command_start()? {
                return Err("expected command after logical operator");
            }
            self.parse_pipeline()?;
        }
    }

    fn parse_pipeline(&mut self) -> Result<(), &'static str> {
        self.skip_bangs()?;
        if !self.at_command_start()? {
            return Err("expected command");
        }
        self.parse_command()?;
        loop {
            let peek = self.peek_token()?;
            let is_pipe = matches!(
                peek.as_ref().map(|token| &token.kind),
                Some(TokKind::Pipe) | Some(TokKind::PipeAmp)
            );
            if !is_pipe {
                return Ok(());
            }
            self.take()?;
            self.skip_newlines()?;
            self.skip_bangs()?;
            if !self.at_command_start()? {
                return Err("expected command after pipe");
            }
            self.parse_command()?;
        }
    }

    fn parse_command(&mut self) -> Result<(), &'static str> {
        let token = self.take()?.ok_or("expected command")?;
        match token.kind {
            TokKind::LParen => self.parse_subshell(),
            TokKind::Redir => {
                self.consume_redir_target()?;
                self.parse_simple_command(None)
            }
            TokKind::HereDoc(strip_tabs) => {
                self.consume_heredoc_delimiter(strip_tabs)?;
                self.parse_simple_command(None)
            }
            TokKind::Word(word) => {
                if word.keyword_eligible
                    && let Some(reserved) = reserved_word(&word.value)
                {
                    match reserved {
                        Reserved::If => return self.parse_if(),
                        Reserved::While | Reserved::Until => return self.parse_loop(),
                        Reserved::For => return self.parse_for(),
                        Reserved::LBrace => return self.parse_brace(),
                        Reserved::DoubleBracket => {
                            self.consume_double_bracket()?;
                            return self.parse_trailing_redirs();
                        }
                        Reserved::Function
                        | Reserved::Select
                        | Reserved::Case
                        | Reserved::Coproc => {
                            return Err("unsupported shell construct");
                        }
                        Reserved::In => return Err("unexpected reserved word"),
                        reserved if is_closing_reserved(reserved) => {
                            return Err("unexpected reserved word");
                        }
                        _ => {}
                    }
                }
                self.parse_simple_command(Some((token.start, word)))
            }
            _ => Err("unexpected token at command position"),
        }
    }

    fn parse_subshell(&mut self) -> Result<(), &'static str> {
        self.enter_depth()?;
        let any = self.parse_list(Stop::RParen)?;
        if !any {
            return Err("empty subshell");
        }
        let token = self.take()?.ok_or("unterminated subshell")?;
        if !matches!(token.kind, TokKind::RParen) {
            return Err("expected )");
        }
        self.depth -= 1;
        self.parse_trailing_redirs()
    }

    fn parse_brace(&mut self) -> Result<(), &'static str> {
        self.enter_depth()?;
        let any = self.parse_list(Stop::RBrace)?;
        if !any {
            return Err("empty brace group");
        }
        let token = self.take()?.ok_or("unterminated brace group")?;
        let ok = matches!(
            token.kind,
            TokKind::Word(ref word)
                if word.keyword_eligible && reserved_word(&word.value) == Some(Reserved::RBrace)
        );
        if !ok {
            return Err("expected }");
        }
        self.depth -= 1;
        self.parse_trailing_redirs()
    }

    fn expect_reserved(&mut self, expected: Reserved) -> Result<(), &'static str> {
        let token = self.take()?.ok_or("unexpected end of input")?;
        let ok = matches!(
            token.kind,
            TokKind::Word(ref word)
                if word.keyword_eligible && reserved_word(&word.value) == Some(expected)
        );
        if ok {
            Ok(())
        } else {
            Err("expected reserved word")
        }
    }

    fn parse_if(&mut self) -> Result<(), &'static str> {
        self.enter_depth()?;
        let any = self.parse_list(Stop::Keywords(&["then"]))?;
        if !any {
            return Err("empty if condition");
        }
        self.expect_reserved(Reserved::Then)?;
        let any = self.parse_list(Stop::Keywords(&["elif", "else", "fi"]))?;
        if !any {
            return Err("empty if body");
        }
        loop {
            match self.peek_reserved()? {
                Some(Reserved::Elif) => {
                    self.take()?;
                    let any = self.parse_list(Stop::Keywords(&["then"]))?;
                    if !any {
                        return Err("empty elif condition");
                    }
                    self.expect_reserved(Reserved::Then)?;
                    let any = self.parse_list(Stop::Keywords(&["elif", "else", "fi"]))?;
                    if !any {
                        return Err("empty elif body");
                    }
                }
                Some(Reserved::Else) => {
                    self.take()?;
                    let any = self.parse_list(Stop::Keywords(&["fi"]))?;
                    if !any {
                        return Err("empty else body");
                    }
                    self.expect_reserved(Reserved::Fi)?;
                    break;
                }
                Some(Reserved::Fi) => {
                    self.take()?;
                    break;
                }
                _ => return Err("expected fi"),
            }
        }
        self.depth -= 1;
        self.parse_trailing_redirs()
    }

    fn parse_loop(&mut self) -> Result<(), &'static str> {
        self.enter_depth()?;
        let any = self.parse_list(Stop::Keywords(&["do"]))?;
        if !any {
            return Err("empty loop condition");
        }
        self.expect_reserved(Reserved::Do)?;
        let any = self.parse_list(Stop::Keywords(&["done"]))?;
        if !any {
            return Err("empty loop body");
        }
        self.expect_reserved(Reserved::Done)?;
        self.depth -= 1;
        self.parse_trailing_redirs()
    }

    fn parse_for(&mut self) -> Result<(), &'static str> {
        self.enter_depth()?;
        let token = self.take()?.ok_or("expected loop variable")?;
        let valid_name = matches!(
            token.kind,
            TokKind::Word(ref word) if word.keyword_eligible && is_name(&word.value)
        );
        if !valid_name {
            return Err("invalid for loop");
        }
        if self.peek_word_keyword("in")? {
            self.take()?;
            loop {
                let peek = self.peek_token()?;
                match peek {
                    None => return Err("missing do"),
                    Some(Token {
                        kind: TokKind::Newline | TokKind::Semi,
                        ..
                    }) => break,
                    Some(Token {
                        kind: TokKind::Word(word),
                        ..
                    }) => {
                        if word.keyword_eligible && word.value == "}" {
                            return Err("unexpected }");
                        }
                        self.take()?;
                    }
                    Some(Token {
                        kind: TokKind::Redir,
                        ..
                    }) => {
                        self.take()?;
                        self.consume_redir_target()?;
                    }
                    Some(Token {
                        kind: TokKind::HereDoc(strip_tabs),
                        ..
                    }) => {
                        self.take()?;
                        self.consume_heredoc_delimiter(strip_tabs)?;
                    }
                    Some(_) => return Err("invalid for word list"),
                }
            }
        }
        let sep = self.take()?.ok_or("missing do")?;
        if !matches!(sep.kind, TokKind::Semi | TokKind::Newline) {
            return Err("invalid for loop");
        }
        self.skip_newlines()?;
        self.expect_reserved(Reserved::Do)?;
        let any = self.parse_list(Stop::Keywords(&["done"]))?;
        if !any {
            return Err("empty loop body");
        }
        self.expect_reserved(Reserved::Done)?;
        self.depth -= 1;
        self.parse_trailing_redirs()
    }

    fn parse_trailing_redirs(&mut self) -> Result<(), &'static str> {
        loop {
            let peek = self.peek_token()?;
            match peek {
                Some(Token {
                    kind: TokKind::Redir,
                    ..
                }) => {
                    self.take()?;
                    self.consume_redir_target()?;
                }
                Some(Token {
                    kind: TokKind::HereDoc(strip_tabs),
                    ..
                }) => {
                    self.take()?;
                    self.consume_heredoc_delimiter(strip_tabs)?;
                }
                _ => return Ok(()),
            }
        }
    }

    fn parse_simple_command(
        &mut self,
        first: Option<(usize, WordTok)>,
    ) -> Result<(), &'static str> {
        let mut state = SimpleState::new();
        if let Some((start, word)) = first {
            self.simple_process_word(&mut state, start, word)?;
        }
        loop {
            let peek = self.peek_token()?;
            let ends = matches!(
                peek.as_ref().map(|token| &token.kind),
                None | Some(TokKind::Newline)
                    | Some(TokKind::Semi)
                    | Some(TokKind::Amp)
                    | Some(TokKind::AndIf)
                    | Some(TokKind::OrIf)
                    | Some(TokKind::Pipe)
                    | Some(TokKind::PipeAmp)
                    | Some(TokKind::RParen)
            );
            if ends {
                break;
            }
            let token = self.take()?.ok_or("unexpected end of input")?;
            match token.kind {
                TokKind::Word(word) => {
                    self.simple_process_word(&mut state, token.start, word)?;
                }
                TokKind::Redir => {
                    self.consume_redir_target()?;
                }
                TokKind::HereDoc(strip_tabs) => {
                    self.consume_heredoc_delimiter(strip_tabs)?;
                }
                TokKind::LParen => return Err("unexpected ("),
                _ => return Err("unexpected token in command"),
            }
        }
        if let Some(at) = state.cmd_offset {
            let site = Site {
                at,
                assignments: state.assignments,
                words: state.words,
            };
            self.push_site(site)?;
        } else if let Some(at) = state.wrapper_offset {
            let site = Site {
                at,
                assignments: state.assignments,
                words: state.wrapper_words,
            };
            self.push_site(site)?;
        }
        Ok(())
    }

    fn push_site(&mut self, site: Site) -> Result<(), &'static str> {
        if let Some(first) = site.words.first()
            && first.literal
            && first.text == "alias"
        {
            return Err("alias definitions are not supported");
        }
        self.sites.push(site);
        Ok(())
    }

    fn simple_process_word(
        &mut self,
        state: &mut SimpleState,
        start: usize,
        word: WordTok,
    ) -> Result<(), &'static str> {
        if word.keyword_eligible && word.value == "}" {
            return Err("unexpected }");
        }
        if state.cmd_offset.is_some() {
            state.words.push(word.word);
            return Ok(());
        }
        if state.force_command_next {
            state.cmd_offset = Some(start);
            state.words.clear();
            state.words.push(word.word);
            state.wrapper_words.clear();
            state.wrapper_offset = None;
            state.force_command_next = false;
            return Ok(());
        }
        if word.keyword_eligible
            && let Some(reserved) = reserved_word(&word.value)
        {
            match reserved {
                Reserved::Time => {
                    self.record_wrapper(state, start, word.word);
                    if self.peek_literal_word("-p")? {
                        let token = self.take()?.ok_or("unexpected end of input")?;
                        if let TokKind::Word(extra) = token.kind {
                            state.wrapper_words.push(extra.word);
                        }
                    }
                    return Ok(());
                }
                Reserved::Command | Reserved::Exec => {
                    self.record_wrapper(state, start, word.word);
                    let has_option = match self.peek_token()? {
                        Some(Token {
                            kind: TokKind::Word(next),
                            ..
                        }) => {
                            let raw = &self.src[next.start..next.end];
                            raw.starts_with('-')
                                || next.value.starts_with('-')
                                || !next.word.literal
                        }
                        _ => false,
                    };
                    if has_option {
                        let wrapper = state.wrapper_words.last().cloned().unwrap_or_else(|| Word {
                            text: reserved_name(reserved).to_string(),
                            literal: true,
                        });
                        state.cmd_offset = Some(start);
                        state.words = vec![wrapper];
                        state.wrapper_words.clear();
                        state.wrapper_offset = None;
                        state.force_command_next = false;
                    } else {
                        state.force_command_next = true;
                    }
                    return Ok(());
                }
                Reserved::Builtin => {
                    state.cmd_offset = Some(start);
                    state.words = vec![word.word];
                    state.wrapper_words.clear();
                    state.wrapper_offset = None;
                    return Ok(());
                }
                Reserved::Noglob | Reserved::Nocorrect => {
                    self.record_wrapper(state, start, word.word);
                    return Ok(());
                }
                Reserved::Bang => return Err("unexpected !"),
                Reserved::In
                | Reserved::If
                | Reserved::Then
                | Reserved::Elif
                | Reserved::Else
                | Reserved::Fi
                | Reserved::While
                | Reserved::Until
                | Reserved::Do
                | Reserved::Done
                | Reserved::For
                | Reserved::Select
                | Reserved::Case
                | Reserved::Function
                | Reserved::Coproc
                | Reserved::LBrace
                | Reserved::RBrace
                | Reserved::DoubleBracket => {
                    return Err("unexpected reserved word");
                }
            }
        }
        let raw_len = word.end - start;
        let raw_slice = &self.src[start..word.end];
        if is_array_element_assignment(raw_slice) {
            return Err("array element assignments are not supported");
        }
        let prefix = assignment_prefix_len(raw_slice);
        let symbol = Some(b'(');
        let next_is_lparen =
            self.pos < self.src.len() && self.src.as_bytes().get(self.pos).copied() == symbol;
        if let Some(prefix_len) = prefix {
            if raw_len == prefix_len && word.end == self.pos && next_is_lparen {
                let after = self.consume_array_assignment()?;
                let raw = self.src[start..after].to_string();
                state.assignments.push(Word {
                    text: raw,
                    literal: false,
                });
                return Ok(());
            }
            let mut converted = word.word;
            if converted.literal {
                let value_start = start + prefix_len;
                if self.src.as_bytes().get(value_start).copied() == Some(b'~') {
                    converted.literal = false;
                    converted.text = self.src[start..word.end].to_string();
                }
            }
            state.assignments.push(converted);
            return Ok(());
        }
        state.cmd_offset = Some(start);
        state.words = vec![word.word];
        state.wrapper_words.clear();
        state.wrapper_offset = None;
        Ok(())
    }

    fn record_wrapper(&mut self, state: &mut SimpleState, start: usize, word: Word) {
        if state.wrapper_offset.is_none() {
            state.wrapper_offset = Some(start);
        }
        state.wrapper_words.push(word);
    }

    fn consume_redir_target(&mut self) -> Result<(), &'static str> {
        let token = self.take()?.ok_or("missing redirection target")?;
        match token.kind {
            TokKind::Word(word) if word.keyword_eligible && word.value == "}" => {
                Err("unexpected }")
            }
            TokKind::Word(_) => Ok(()),
            _ => Err("missing redirection target"),
        }
    }

    fn consume_heredoc_delimiter(&mut self, strip_tabs: bool) -> Result<(), &'static str> {
        loop {
            if self.pos >= self.src.len() {
                return Err("missing heredoc delimiter");
            }
            let byte = self.src.as_bytes()[self.pos];
            if byte == b' ' || byte == b'\t' {
                self.pos += 1;
            } else if byte == b'\\' && self.src.as_bytes().get(self.pos + 1).copied() == Some(b'\n')
            {
                self.pos += 2;
            } else {
                break;
            }
        }
        if self.pos >= self.src.len() {
            return Err("missing heredoc delimiter");
        }
        let byte = self.src.as_bytes()[self.pos];
        if matches!(
            byte,
            b'\n' | b'\r' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')' | b'#'
        ) {
            return Err("missing heredoc delimiter");
        }
        let word = self.scan_word(false)?;
        if word.value.is_empty() {
            return Err("empty heredoc delimiter");
        }
        self.pending.push(Heredoc {
            delim: word.value,
            strip_tabs,
        });
        Ok(())
    }

    fn consume_heredoc_bodies(&mut self) -> Result<(), &'static str> {
        let heredocs = std::mem::take(&mut self.pending);
        for heredoc in heredocs {
            loop {
                if self.pos >= self.src.len() {
                    return Err("unterminated heredoc");
                }
                let line_start = self.pos;
                let mut line_end = line_start;
                let bytes = self.src.as_bytes();
                while line_end < bytes.len() && bytes[line_end] != b'\n' {
                    if bytes[line_end] == b'\r' {
                        return Err("carriage return outside quotes");
                    }
                    line_end += 1;
                }
                let mut compare_start = line_start;
                if heredoc.strip_tabs {
                    while compare_start < line_end && bytes[compare_start] == b'\t' {
                        compare_start += 1;
                    }
                }
                let matched = self.src[compare_start..line_end] == heredoc.delim;
                self.pos = if line_end < bytes.len() {
                    line_end + 1
                } else {
                    line_end
                };
                if matched {
                    break;
                }
                if self.pos >= self.src.len() {
                    return Err("unterminated heredoc");
                }
            }
        }
        Ok(())
    }

    fn consume_array_assignment(&mut self) -> Result<usize, &'static str> {
        if self.src.as_bytes().get(self.pos).copied() != Some(b'(') {
            return Err("unbalanced array assignment");
        }
        self.pos += 1;
        let mut depth = 1usize;
        let mut at_token_start = true;
        while self.pos < self.src.len() {
            let byte = self.src.as_bytes()[self.pos];
            match byte {
                b'(' => {
                    depth += 1;
                    self.pos += 1;
                    at_token_start = false;
                }
                b')' => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        return Ok(self.pos);
                    }
                    at_token_start = false;
                }
                b'\'' => {
                    let _ = self.scan_single_quote_indices()?;
                    at_token_start = false;
                }
                b'"' => {
                    let mut temp = String::new();
                    let _ = self.scan_double_body(&mut temp, false)?;
                    at_token_start = false;
                }
                b'`' => {
                    self.skip_backtick()?;
                    at_token_start = false;
                }
                b'$' => {
                    self.consume_dollar_raw(false)?;
                    at_token_start = false;
                }
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.src.len() {
                        return Err("unterminated escape");
                    }
                    if self.src.as_bytes()[self.pos] == b'\r' {
                        return Err("carriage return outside quotes");
                    }
                    self.pos += char_len_at(self.src, self.pos);
                    at_token_start = false;
                }
                b'\r' => return Err("carriage return outside quotes"),
                b'\n' => {
                    self.pos += 1;
                    at_token_start = true;
                }
                b' ' | b'\t' => {
                    self.pos += 1;
                    at_token_start = true;
                }
                b'#' if at_token_start => {
                    self.pos += 1;
                    while self.pos < self.src.len() && self.src.as_bytes()[self.pos] != b'\n' {
                        if self.src.as_bytes()[self.pos] == b'\r' {
                            return Err("carriage return outside quotes");
                        }
                        self.pos += 1;
                    }
                }
                _ => {
                    self.pos += char_len_at(self.src, self.pos);
                    at_token_start = false;
                }
            }
        }
        Err("unbalanced array assignment")
    }

    fn consume_double_bracket(&mut self) -> Result<(), &'static str> {
        let mut prev_was_space = true;
        while self.pos < self.src.len() {
            let bytes = self.src.as_bytes();
            let byte = bytes[self.pos];
            if byte == b']'
                && self.pos + 1 < bytes.len()
                && bytes[self.pos + 1] == b']'
                && prev_was_space
            {
                let after = self.pos + 2;
                if after >= bytes.len() || is_double_bracket_closer_after(bytes[after]) {
                    self.pos = after;
                    return Ok(());
                }
            }
            match byte {
                b' ' | b'\t' | b'\n' => {
                    self.pos += 1;
                    prev_was_space = true;
                }
                b'\r' => return Err("carriage return outside quotes"),
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.src.len() {
                        return Err("unterminated escape");
                    }
                    let next = self.src.as_bytes()[self.pos];
                    if next == b'\r' {
                        return Err("carriage return outside quotes");
                    }
                    self.pos += char_len_at(self.src, self.pos);
                    prev_was_space = false;
                }
                b'\'' => {
                    let _ = self.scan_single_quote_indices()?;
                    prev_was_space = false;
                }
                b'"' => {
                    let mut temp = String::new();
                    let _ = self.scan_double_body(&mut temp, true)?;
                    prev_was_space = false;
                }
                b'`' => {
                    self.skip_backtick()?;
                    prev_was_space = false;
                }
                b'$' => {
                    self.consume_dollar_raw(true)?;
                    prev_was_space = false;
                }
                _ => {
                    self.pos += char_len_at(self.src, self.pos);
                    prev_was_space = false;
                }
            }
        }
        Err("unterminated [[")
    }

    fn consume_dollar_raw(&mut self, scan_sub: bool) -> Result<(), &'static str> {
        let next = self.src.as_bytes().get(self.pos + 1).copied();
        match next {
            Some(b'\'') => {
                let _ = self.scan_ansi_c_indices()?;
            }
            Some(b'"') => {
                self.pos += 1;
                let mut temp = String::new();
                let _ = self.scan_double_body(&mut temp, scan_sub)?;
            }
            Some(b'(') => {
                self.pos += 2;
                if self.src.as_bytes().get(self.pos).copied() == Some(b'(') {
                    self.pos += 1;
                    self.scan_arithmetic()?;
                } else if scan_sub {
                    self.parse_command_substitution_body()?;
                } else {
                    self.skip_balanced_parens_raw(1)?;
                }
            }
            Some(b'{') => {
                self.pos += 2;
                self.scan_braced(scan_sub)?;
            }
            Some(byte) if byte.is_ascii_alphabetic() || byte == b'_' => {
                self.pos += 1;
                while self.pos < self.src.len() {
                    let b = self.src.as_bytes()[self.pos];
                    if b.is_ascii_alphanumeric() || b == b'_' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
            }
            Some(byte) if byte.is_ascii_digit() || is_special_param(byte) => {
                self.pos += 2;
            }
            _ => {
                self.pos += 1;
            }
        }
        Ok(())
    }

    fn scan_braced(&mut self, scan_sub: bool) -> Result<(), &'static str> {
        self.enter_depth()?;
        let result = self.scan_braced_inner(scan_sub);
        if result.is_ok() {
            self.depth -= 1;
        }
        result
    }

    fn scan_braced_inner(&mut self, scan_sub: bool) -> Result<(), &'static str> {
        loop {
            if self.pos >= self.src.len() {
                return Err("unterminated parameter expansion");
            }
            let byte = self.src.as_bytes()[self.pos];
            match byte {
                b'}' => {
                    self.pos += 1;
                    return Ok(());
                }
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.src.len() {
                        return Err("unterminated escape");
                    }
                    if self.src.as_bytes()[self.pos] == b'\r' {
                        return Err("carriage return outside quotes");
                    }
                    self.pos += char_len_at(self.src, self.pos);
                }
                b'\'' => {
                    let _ = self.scan_single_quote_indices()?;
                }
                b'"' => {
                    let mut temp = String::new();
                    let _ = self.scan_double_body(&mut temp, scan_sub)?;
                }
                b'`' => self.skip_backtick()?,
                b'$' => self.consume_dollar_raw(scan_sub)?,
                b'<' | b'>' if self.src.as_bytes().get(self.pos + 1).copied() == Some(b'(') => {
                    self.pos += 2;
                    if scan_sub {
                        self.parse_command_substitution_body()?;
                    } else {
                        self.skip_balanced_parens_raw(1)?;
                    }
                }
                b'\r' => return Err("carriage return outside quotes"),
                _ => {
                    self.pos += char_len_at(self.src, self.pos);
                }
            }
        }
    }

    fn scan_arithmetic(&mut self) -> Result<(), &'static str> {
        let mut depth = 2usize;
        while self.pos < self.src.len() {
            let byte = self.src.as_bytes()[self.pos];
            match byte {
                b'(' => {
                    depth += 1;
                    self.pos += 1;
                }
                b')' => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.src.len() {
                        return Err("unterminated escape");
                    }
                    if self.src.as_bytes()[self.pos] == b'\r' {
                        return Err("carriage return outside quotes");
                    }
                    self.pos += char_len_at(self.src, self.pos);
                }
                b'\'' => {
                    let _ = self.scan_single_quote_indices()?;
                }
                b'"' => {
                    let mut temp = String::new();
                    let _ = self.scan_double_body(&mut temp, false)?;
                }
                b'`' => self.skip_backtick()?,
                b'$' if self.src.as_bytes().get(self.pos + 1).copied() == Some(b'{') => {
                    self.pos += 2;
                    self.scan_braced(false)?;
                }
                b'\r' => return Err("carriage return outside quotes"),
                _ => {
                    self.pos += char_len_at(self.src, self.pos);
                }
            }
        }
        Err("unterminated arithmetic expansion")
    }

    fn skip_balanced_parens_raw(&mut self, initial_depth: usize) -> Result<(), &'static str> {
        let mut depth = initial_depth;
        while self.pos < self.src.len() {
            let byte = self.src.as_bytes()[self.pos];
            match byte {
                b'(' => {
                    depth += 1;
                    self.pos += 1;
                }
                b')' => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.src.len() {
                        return Err("unterminated escape");
                    }
                    let next = self.src.as_bytes()[self.pos];
                    if next == b'\r' {
                        return Err("carriage return outside quotes");
                    }
                    self.pos += char_len_at(self.src, self.pos);
                }
                b'\'' => {
                    let _ = self.scan_single_quote_indices()?;
                }
                b'"' => {
                    self.skip_double_quote_raw()?;
                }
                b'`' => self.skip_backtick()?,
                b'$' if self.src.as_bytes().get(self.pos + 1).copied() == Some(b'{') => {
                    self.pos += 2;
                    self.scan_braced(false)?;
                }
                b'\r' => return Err("carriage return outside quotes"),
                _ => {
                    self.pos += char_len_at(self.src, self.pos);
                }
            }
        }
        Err("unterminated substitution")
    }

    fn skip_double_quote_raw(&mut self) -> Result<(), &'static str> {
        if self.src.as_bytes().get(self.pos).copied() != Some(b'"') {
            return Err("expected quote");
        }
        self.pos += 1;
        while self.pos < self.src.len() {
            let byte = self.src.as_bytes()[self.pos];
            if byte == b'"' {
                self.pos += 1;
                return Ok(());
            }
            if byte == b'\\' {
                self.pos += 1;
                if self.pos >= self.src.len() {
                    return Err("unterminated double quote");
                }
                self.pos += char_len_at(self.src, self.pos);
            } else {
                self.pos += char_len_at(self.src, self.pos);
            }
        }
        Err("unterminated double quote")
    }

    fn skip_backtick(&mut self) -> Result<(), &'static str> {
        if self.src.as_bytes().get(self.pos).copied() != Some(b'`') {
            return Err("expected backtick");
        }
        self.pos += 1;
        while self.pos < self.src.len() {
            let byte = self.src.as_bytes()[self.pos];
            if byte == b'`' {
                self.pos += 1;
                return Ok(());
            }
            if byte == b'\\' {
                self.pos += 1;
                if self.pos >= self.src.len() {
                    return Err("unterminated backtick");
                }
                let next = self.src.as_bytes()[self.pos];
                if next == b'\r' {
                    return Err("carriage return outside quotes");
                }
                self.pos += char_len_at(self.src, self.pos);
            } else {
                if byte == b'\r' {
                    return Err("carriage return outside quotes");
                }
                self.pos += char_len_at(self.src, self.pos);
            }
        }
        Err("unterminated backtick")
    }

    fn scan_single_quote_indices(&mut self) -> Result<(usize, usize), &'static str> {
        if self.src.as_bytes().get(self.pos).copied() != Some(b'\'') {
            return Err("expected quote");
        }
        let content_start = self.pos + 1;
        let bytes = self.src.as_bytes();
        let mut end = content_start;
        while end < bytes.len() && bytes[end] != b'\'' {
            end += 1;
        }
        if end >= bytes.len() {
            return Err("unterminated single quote");
        }
        self.pos = end + 1;
        Ok((content_start, end))
    }

    fn scan_ansi_c_indices(&mut self) -> Result<(usize, usize, bool), &'static str> {
        if self.src.as_bytes().get(self.pos).copied() != Some(b'$')
            || self.src.as_bytes().get(self.pos + 1).copied() != Some(b'\'')
        {
            return Err("expected ANSI-C quote");
        }
        let content_start = self.pos + 2;
        let mut cursor = content_start;
        let mut escaped = false;
        let bytes = self.src.as_bytes();
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if byte == b'\'' {
                self.pos = cursor + 1;
                return Ok((content_start, cursor, escaped));
            }
            if byte == b'\\' {
                escaped = true;
                cursor += 1;
                if cursor >= bytes.len() {
                    return Err("unterminated ANSI-C quote");
                }
                cursor += char_len_at(self.src, cursor);
            } else {
                cursor += char_len_at(self.src, cursor);
            }
        }
        Err("unterminated ANSI-C quote")
    }

    fn scan_double_body(&mut self, out: &mut String, scan_sub: bool) -> Result<bool, &'static str> {
        if self.src.as_bytes().get(self.pos).copied() != Some(b'"') {
            return Err("expected quote");
        }
        self.pos += 1;
        let mut had_expansion = false;
        while self.pos < self.src.len() {
            let byte = self.src.as_bytes()[self.pos];
            match byte {
                b'"' => {
                    self.pos += 1;
                    return Ok(had_expansion);
                }
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.src.len() {
                        return Err("unterminated escape");
                    }
                    let next = self.src.as_bytes()[self.pos];
                    if next == b'\n' {
                        self.pos += 1;
                    } else if matches!(next, b'$' | b'`' | b'"' | b'\\') {
                        out.push(next as char);
                        self.pos += 1;
                    } else {
                        out.push('\\');
                    }
                }
                b'$' => {
                    let piece_start = self.pos;
                    let next = self.src.as_bytes().get(self.pos + 1).copied();
                    match next {
                        Some(b'(') => {
                            had_expansion = true;
                            self.pos += 2;
                            if self.src.as_bytes().get(self.pos).copied() == Some(b'(') {
                                self.pos += 1;
                                self.scan_arithmetic()?;
                            } else if scan_sub {
                                self.parse_command_substitution_body()?;
                            } else {
                                self.skip_balanced_parens_raw(1)?;
                            }
                            out.push_str(&self.src[piece_start..self.pos]);
                        }
                        Some(b'{') => {
                            had_expansion = true;
                            self.pos += 2;
                            self.scan_braced(scan_sub)?;
                            out.push_str(&self.src[piece_start..self.pos]);
                        }
                        Some(b'`') => {
                            had_expansion = true;
                            self.pos += 1;
                            self.skip_backtick()?;
                            out.push_str(&self.src[piece_start..self.pos]);
                        }
                        Some(next_byte)
                            if next_byte.is_ascii_alphabetic()
                                || next_byte == b'_'
                                || next_byte.is_ascii_digit()
                                || is_special_param(next_byte) =>
                        {
                            had_expansion = true;
                            self.pos += 1;
                            if next_byte.is_ascii_alphabetic() || next_byte == b'_' {
                                while self.pos < self.src.len() {
                                    let b = self.src.as_bytes()[self.pos];
                                    if b.is_ascii_alphanumeric() || b == b'_' {
                                        self.pos += 1;
                                    } else {
                                        break;
                                    }
                                }
                            } else {
                                self.pos += 1;
                            }
                            out.push_str(&self.src[piece_start..self.pos]);
                        }
                        _ => {
                            out.push('$');
                            self.pos += 1;
                        }
                    }
                }
                b'`' => {
                    had_expansion = true;
                    let piece_start = self.pos;
                    self.skip_backtick()?;
                    out.push_str(&self.src[piece_start..self.pos]);
                }
                b'\r' => {
                    out.push('\r');
                    self.pos += 1;
                }
                _ => {
                    let ch = self.src[self.pos..].chars().next().ok_or("invalid input")?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err("unterminated double quote")
    }

    fn parse_command_substitution_body(&mut self) -> Result<(), &'static str> {
        self.enter_depth()?;
        let saved_pending = std::mem::take(&mut self.pending);
        let result = self.parse_substitution_inner();
        self.pending = saved_pending;
        if result.is_ok() {
            self.depth -= 1;
        }
        result
    }

    fn parse_substitution_inner(&mut self) -> Result<(), &'static str> {
        let _ = self.parse_list(Stop::RParen)?;
        if !self.pending.is_empty() {
            return Err("unterminated heredoc");
        }
        let token = self.take()?.ok_or("unterminated substitution")?;
        if matches!(token.kind, TokKind::RParen) {
            Ok(())
        } else {
            Err("expected )")
        }
    }

    fn scan_word(&mut self, scan_sub: bool) -> Result<WordTok, &'static str> {
        let start = self.pos;
        self.scan_word_inner(scan_sub, start)
    }

    fn scan_word_inner(&mut self, scan_sub: bool, start: usize) -> Result<WordTok, &'static str> {
        let mut value = String::new();
        let mut literal = true;
        let mut keyword_eligible = true;
        if self.src.as_bytes().get(start).copied() == Some(b'~') {
            literal = false;
        }
        let mut braces: Vec<BraceFrame> = Vec::new();
        while self.pos < self.src.len() {
            let byte = self.src.as_bytes()[self.pos];
            match byte {
                b' ' | b'\t' | b'\n' => break,
                b'\r' => return Err("carriage return outside quotes"),
                b';' | b'&' | b'|' | b')' | b'(' => break,
                b'<' | b'>' => {
                    if self.src.as_bytes().get(self.pos + 1).copied() == Some(b'(') {
                        let piece_start = self.pos;
                        literal = false;
                        keyword_eligible = false;
                        self.pos += 2;
                        if scan_sub {
                            self.parse_command_substitution_body()?;
                        } else {
                            self.skip_balanced_parens_raw(1)?;
                        }
                        let raw = self.src[piece_start..self.pos].to_string();
                        value.push_str(&raw);
                        reset_brace_dot(&mut braces);
                    } else {
                        break;
                    }
                }
                b'\'' => {
                    keyword_eligible = false;
                    let (content_start, content_end) = self.scan_single_quote_indices()?;
                    let content = self.src[content_start..content_end].to_string();
                    value.push_str(&content);
                    reset_brace_dot(&mut braces);
                }
                b'"' => {
                    keyword_eligible = false;
                    let had = self.scan_double_body(&mut value, scan_sub)?;
                    if had {
                        literal = false;
                    }
                    reset_brace_dot(&mut braces);
                }
                b'`' => {
                    keyword_eligible = false;
                    literal = false;
                    let piece_start = self.pos;
                    self.skip_backtick()?;
                    let raw = self.src[piece_start..self.pos].to_string();
                    value.push_str(&raw);
                    reset_brace_dot(&mut braces);
                }
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.src.len() {
                        return Err("unterminated escape");
                    }
                    let next = self.src.as_bytes()[self.pos];
                    if next == b'\n' {
                        self.pos += 1;
                    } else if next == b'\r' {
                        return Err("carriage return outside quotes");
                    } else {
                        keyword_eligible = false;
                        let ch = self.src[self.pos..].chars().next().ok_or("invalid input")?;
                        value.push(ch);
                        self.pos += ch.len_utf8();
                        reset_brace_dot(&mut braces);
                    }
                }
                b'$' => {
                    keyword_eligible = false;
                    let piece_start = self.pos;
                    let next = self.src.as_bytes().get(self.pos + 1).copied();
                    match next {
                        Some(b'\'') => {
                            let (content_start, content_end, escaped) =
                                self.scan_ansi_c_indices()?;
                            if escaped {
                                literal = false;
                                let raw = self.src[piece_start..self.pos].to_string();
                                value.push_str(&raw);
                            } else {
                                let content = self.src[content_start..content_end].to_string();
                                value.push_str(&content);
                            }
                        }
                        Some(b'"') => {
                            self.pos += 1;
                            let mut inner = String::new();
                            let had = self.scan_double_body(&mut inner, scan_sub)?;
                            if had {
                                literal = false;
                            }
                            value.push_str(&inner);
                        }
                        Some(b'(') => {
                            literal = false;
                            self.pos += 2;
                            if self.src.as_bytes().get(self.pos).copied() == Some(b'(') {
                                self.pos += 1;
                                self.scan_arithmetic()?;
                            } else if scan_sub {
                                self.parse_command_substitution_body()?;
                            } else {
                                self.skip_balanced_parens_raw(1)?;
                            }
                            let raw = self.src[piece_start..self.pos].to_string();
                            value.push_str(&raw);
                        }
                        Some(b'{') => {
                            literal = false;
                            self.pos += 2;
                            self.scan_braced(scan_sub)?;
                            let raw = self.src[piece_start..self.pos].to_string();
                            value.push_str(&raw);
                        }
                        Some(next_byte) if next_byte.is_ascii_alphabetic() || next_byte == b'_' => {
                            literal = false;
                            self.pos += 1;
                            while self.pos < self.src.len() {
                                let b = self.src.as_bytes()[self.pos];
                                if b.is_ascii_alphanumeric() || b == b'_' {
                                    self.pos += 1;
                                } else {
                                    break;
                                }
                            }
                            let raw = self.src[piece_start..self.pos].to_string();
                            value.push_str(&raw);
                        }
                        Some(next_byte)
                            if next_byte.is_ascii_digit() || is_special_param(next_byte) =>
                        {
                            literal = false;
                            self.pos += 2;
                            let raw = self.src[piece_start..self.pos].to_string();
                            value.push_str(&raw);
                        }
                        _ => {
                            self.pos += 1;
                            value.push('$');
                        }
                    }
                    reset_brace_dot(&mut braces);
                }
                b'*' | b'?' | b'[' => {
                    literal = false;
                    value.push(byte as char);
                    self.pos += 1;
                    reset_brace_dot(&mut braces);
                }
                b'{' => {
                    if let Some(frame) = braces.last_mut() {
                        frame.prev_dot = false;
                    }
                    braces.push(BraceFrame::default());
                    value.push('{');
                    self.pos += 1;
                }
                b'}' => {
                    if let Some(frame) = braces.pop()
                        && (frame.has_comma || frame.has_dotdot)
                    {
                        literal = false;
                    }
                    value.push('}');
                    self.pos += 1;
                    reset_brace_dot(&mut braces);
                }
                b',' => {
                    if let Some(frame) = braces.last_mut() {
                        frame.has_comma = true;
                        frame.prev_dot = false;
                    }
                    value.push(',');
                    self.pos += 1;
                }
                b'.' => {
                    if let Some(frame) = braces.last_mut() {
                        if frame.prev_dot {
                            frame.has_dotdot = true;
                        }
                        frame.prev_dot = true;
                    }
                    value.push('.');
                    self.pos += 1;
                }
                _ => {
                    let ch = self.src[self.pos..].chars().next().ok_or("invalid input")?;
                    value.push(ch);
                    self.pos += ch.len_utf8();
                    reset_brace_dot(&mut braces);
                }
            }
        }
        let end = self.pos;
        if end == start {
            return Err("empty word");
        }
        let text = if literal {
            value.clone()
        } else {
            self.src[start..end].to_string()
        };
        Ok(WordTok {
            start,
            end,
            word: Word { text, literal },
            value,
            keyword_eligible,
        })
    }

    fn lex(&mut self) -> Result<Option<Token>, &'static str> {
        loop {
            if self.pos >= self.src.len() {
                return Ok(None);
            }
            let bytes = self.src.as_bytes();
            let byte = bytes[self.pos];
            match byte {
                b' ' | b'\t' => {
                    self.pos += 1;
                }
                b'\\' => match bytes.get(self.pos + 1).copied() {
                    Some(b'\n') => {
                        self.pos += 2;
                    }
                    Some(b'\r') => {
                        return Err("carriage return outside quotes");
                    }
                    _ => break,
                },
                b'\r' => return Err("carriage return outside quotes"),
                b'\n' => {
                    let start = self.pos;
                    self.pos += 1;
                    self.consume_heredoc_bodies()?;
                    return Ok(Some(Token {
                        kind: TokKind::Newline,
                        start,
                    }));
                }
                b'#' => {
                    self.pos += 1;
                    while self.pos < self.src.len() {
                        let current = self.src.as_bytes()[self.pos];
                        if current == b'\n' {
                            break;
                        }
                        if current == b'\r' {
                            return Err("carriage return outside quotes");
                        }
                        self.pos += 1;
                    }
                }
                b';' => {
                    let start = self.pos;
                    self.pos += 1;
                    if let Some(next) = self.src.as_bytes().get(self.pos).copied()
                        && (next == b';' || next == b'&')
                    {
                        return Err("case terminator is not supported");
                    }
                    return Ok(Some(Token {
                        kind: TokKind::Semi,
                        start,
                    }));
                }
                b'&' => {
                    let start = self.pos;
                    let rest = &self.src[self.pos..];
                    let (kind, len) = if rest.starts_with("&>>") {
                        (TokKind::Redir, 3)
                    } else if rest.starts_with("&>") {
                        (TokKind::Redir, 2)
                    } else if rest.starts_with("&&") {
                        (TokKind::AndIf, 2)
                    } else {
                        (TokKind::Amp, 1)
                    };
                    self.pos += len;
                    return Ok(Some(Token { kind, start }));
                }
                b'|' => {
                    let start = self.pos;
                    let rest = &self.src[self.pos..];
                    let (kind, len) = if rest.starts_with("||") {
                        (TokKind::OrIf, 2)
                    } else if rest.starts_with("|&") {
                        (TokKind::PipeAmp, 2)
                    } else {
                        (TokKind::Pipe, 1)
                    };
                    self.pos += len;
                    return Ok(Some(Token { kind, start }));
                }
                b'(' => {
                    if self.src.as_bytes().get(self.pos + 1).copied() == Some(b'(') {
                        return Err("arithmetic command is not supported");
                    }
                    let start = self.pos;
                    self.pos += 1;
                    return Ok(Some(Token {
                        kind: TokKind::LParen,
                        start,
                    }));
                }
                b')' => {
                    let start = self.pos;
                    self.pos += 1;
                    return Ok(Some(Token {
                        kind: TokKind::RParen,
                        start,
                    }));
                }
                b'<' | b'>' => {
                    if self.src.as_bytes().get(self.pos + 1).copied() == Some(b'(') {
                        break;
                    }
                    let start = self.pos;
                    let kind = self.lex_redirection_op()?;
                    return Ok(Some(Token { kind, start }));
                }
                _ => {
                    if byte.is_ascii_digit() {
                        let mut end_digits = self.pos;
                        while end_digits < self.src.len()
                            && self.src.as_bytes()[end_digits].is_ascii_digit()
                        {
                            end_digits += 1;
                        }
                        if end_digits < self.src.len()
                            && matches!(self.src.as_bytes()[end_digits], b'<' | b'>')
                        {
                            let after_op = end_digits + 1;
                            let is_process_sub =
                                self.src.as_bytes().get(after_op).copied() == Some(b'(');
                            if !is_process_sub {
                                let start = self.pos;
                                self.pos = end_digits;
                                let kind = self.lex_redirection_op()?;
                                return Ok(Some(Token { kind, start }));
                            }
                        }
                    }
                    if byte == b'{' && self.is_brace_fd_redirection() {
                        return Err("variable file descriptor redirection is not supported");
                    }
                    let word = self.scan_word(true)?;
                    let start = word.start;
                    return Ok(Some(Token {
                        kind: TokKind::Word(word),
                        start,
                    }));
                }
            }
        }
        let word = self.scan_word(true)?;
        let start = word.start;
        Ok(Some(Token {
            kind: TokKind::Word(word),
            start,
        }))
    }

    fn is_brace_fd_redirection(&self) -> bool {
        let bytes = self.src.as_bytes();
        let mut index = self.pos + 1;
        match bytes.get(index).copied() {
            Some(byte) if byte.is_ascii_alphabetic() || byte == b'_' => index += 1,
            _ => return false,
        }
        while let Some(byte) = bytes.get(index).copied() {
            if byte.is_ascii_alphanumeric() || byte == b'_' {
                index += 1;
            } else {
                break;
            }
        }
        if bytes.get(index).copied() != Some(b'}') {
            return false;
        }
        matches!(bytes.get(index + 1).copied(), Some(b'<' | b'>'))
    }

    fn lex_redirection_op(&mut self) -> Result<TokKind, &'static str> {
        let rest = &self.src[self.pos..];
        let byte = self.src.as_bytes()[self.pos];
        if byte == b'<' {
            let (kind, len) = if rest.starts_with("<<<") {
                (TokKind::Redir, 3)
            } else if rest.starts_with("<<-") {
                (TokKind::HereDoc(true), 3)
            } else if rest.starts_with("<<") {
                (TokKind::HereDoc(false), 2)
            } else if rest.starts_with("<>") || rest.starts_with("<&") {
                (TokKind::Redir, 2)
            } else {
                (TokKind::Redir, 1)
            };
            self.pos += len;
            Ok(kind)
        } else {
            let len = if rest.starts_with(">>") || rest.starts_with(">|") || rest.starts_with(">&")
            {
                2
            } else {
                1
            };
            self.pos += len;
            Ok(TokKind::Redir)
        }
    }
}

#[derive(Default)]
struct BraceFrame {
    has_comma: bool,
    has_dotdot: bool,
    prev_dot: bool,
}

fn reset_brace_dot(braces: &mut [BraceFrame]) {
    if let Some(frame) = braces.last_mut() {
        frame.prev_dot = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const PREFIX: &str = "/path/puffkip run --agent -- ";

    fn inserted(command: &str) -> Result<String, &'static str> {
        let sites = sites(command)?;
        let mut result = command.to_string();
        for site in sites.iter().rev() {
            result.insert_str(site.at, PREFIX);
        }
        Ok(result)
    }

    fn expand_markers(text: &str) -> String {
        text.replace("@P@", PREFIX)
    }

    #[derive(Debug)]
    enum Expected {
        Text(&'static str),
        Error,
    }

    fn check_table(table: &[(&str, Expected)]) {
        for (command, expected) in table {
            let actual = inserted(command);
            match expected {
                Expected::Text(marked) => {
                    let wanted = expand_markers(marked);
                    assert_eq!(
                        actual.as_deref(),
                        Ok(wanted.as_str()),
                        "for input {command:?}"
                    );
                }
                Expected::Error => {
                    assert!(
                        actual.is_err(),
                        "expected Err for {command:?}, got {actual:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn insertion_table() {
        use Expected::{Error, Text};
        let table: &[(&str, Expected)] = &[
            ("", Text("")),
            (
                "cd a && FOO=1 pnpm typecheck 2>&1 | tail -5",
                Text("@P@cd a && FOO=1 @P@pnpm typecheck 2>&1 | @P@tail -5"),
            ),
            (
                "(cd x; pnpm test) > log 2>&1",
                Text("(@P@cd x; @P@pnpm test) > log 2>&1"),
            ),
            (
                "for p in a b; do pnpm --filter $p test || exit 1; done",
                Text("for p in a b; do @P@pnpm --filter $p test || @P@exit 1; done"),
            ),
            (
                "out=$(pnpm test 2>&1); echo \"$out\"",
                Text("out=$(@P@pnpm test 2>&1); @P@echo \"$out\""),
            ),
            (
                "echo \"result: $(pnpm test)\"",
                Text("@P@echo \"result: $(@P@pnpm test)\""),
            ),
            (
                "cat > f <<'EOF'\npnpm test && $(x\nEOF\npnpm test",
                Text("@P@cat > f <<'EOF'\npnpm test && $(x\nEOF\n@P@pnpm test"),
            ),
            (
                "git commit -m \"run pnpm test; cargo build\"",
                Text("@P@git commit -m \"run pnpm test; cargo build\""),
            ),
            (
                "if pnpm typecheck; then echo ok; else echo ko; fi",
                Text("if @P@pnpm typecheck; then @P@echo ok; else @P@echo ko; fi"),
            ),
            ("time pnpm build", Text("time @P@pnpm build")),
            ("time -p pnpm build", Text("time -p @P@pnpm build")),
            ("! pnpm test", Text("! @P@pnpm test")),
            (
                "node_modules/.bin/vitest run a.test.ts &",
                Text("@P@node_modules/.bin/vitest run a.test.ts &"),
            ),
            (
                "echo 'it'\"'\"'s'; cargo build",
                Text("@P@echo 'it'\"'\"'s'; @P@cargo build"),
            ),
            (
                "X=\"$(a \"b $(c)\")\" pnpm test",
                Text("X=\"$(@P@a \"b $(@P@c)\")\" @P@pnpm test"),
            ),
            ("echo a # ; pnpm test", Text("@P@echo a # ; pnpm test")),
            ("echo a#b; pnpm test", Text("@P@echo a#b; @P@pnpm test")),
            ("é echo; pnpm test", Text("@P@é echo; @P@pnpm test")),
            ("echo 日本; pnpm 語", Text("@P@echo 日本; @P@pnpm 語")),
            ("echo a; pnpm b", Text("@P@echo a; @P@pnpm b")),
            ("echo a\npnpm b", Text("@P@echo a\n@P@pnpm b")),
            ("echo a | pnpm b", Text("@P@echo a | @P@pnpm b")),
            ("echo a |& pnpm b", Text("@P@echo a |& @P@pnpm b")),
            ("echo a || pnpm b", Text("@P@echo a || @P@pnpm b")),
            ("echo a && pnpm b", Text("@P@echo a && @P@pnpm b")),
            ("echo a & pnpm b", Text("@P@echo a & @P@pnpm b")),
            ("echo a; pnpm b &", Text("@P@echo a; @P@pnpm b &")),
            (
                "echo a 2>&1 > out >> more >| force <> both <& 0 <<< \"here\" &> all &>> app",
                Text(
                    "@P@echo a 2>&1 > out >> more >| force <> both <& 0 <<< \"here\" &> all &>> app",
                ),
            ),
            ("> out pnpm test", Text("> out @P@pnpm test")),
            ("2>&1 pnpm test", Text("2>&1 @P@pnpm test")),
            ("FOO=1 BAR=2 pnpm test", Text("FOO=1 BAR=2 @P@pnpm test")),
            ("FOO=\"a b\" pnpm test", Text("FOO=\"a b\" @P@pnpm test")),
            ("FOO=bar", Text("FOO=bar")),
            ("> out", Text("> out")),
            ("echo `pnpm test`", Text("@P@echo `pnpm test`")),
            ("echo $((pnpm test))", Text("@P@echo $((pnpm test))")),
            (
                "echo <(pnpm a) >(pnpm b)",
                Text("@P@echo <(@P@pnpm a) >(@P@pnpm b)"),
            ),
            ("echo \"$(pnpm test)\"", Text("@P@echo \"$(@P@pnpm test)\"")),
            (
                "echo ${x:-\"a}\"} pnpm test",
                Text("@P@echo ${x:-\"a}\"} pnpm test"),
            ),
            (
                "echo ${x:-$(pnpm a)}; pnpm b",
                Text("@P@echo ${x:-$(@P@pnpm a)}; @P@pnpm b"),
            ),
            ("echo ${x:-${y}}", Text("@P@echo ${x:-${y}}")),
            ("echo $'a\\nb'", Text("@P@echo $'a\\nb'")),
            ("echo $'abc'", Text("@P@echo $'abc'")),
            ("echo $\"a b\"", Text("@P@echo $\"a b\"")),
            ("echo 'a b'\"c\"", Text("@P@echo 'a b'\"c\"")),
            ("echo a\\\nb", Text("@P@echo a\\\nb")),
            ("echo a \\\n pnpm b", Text("@P@echo a \\\n pnpm b")),
            (
                "echo a # comment\npnpm b",
                Text("@P@echo a # comment\n@P@pnpm b"),
            ),
            ("(echo a)", Text("(@P@echo a)")),
            ("{ echo a; }", Text("{ @P@echo a; }")),
            (
                "(echo a; pnpm b) > log",
                Text("(@P@echo a; @P@pnpm b) > log"),
            ),
            (
                "{ echo a; pnpm b; } 2>&1 | cat",
                Text("{ @P@echo a; @P@pnpm b; } 2>&1 | @P@cat"),
            ),
            (
                "if a; then b; elif c; then d; else e; fi",
                Text("if @P@a; then @P@b; elif @P@c; then @P@d; else @P@e; fi"),
            ),
            ("while a; do b; done", Text("while @P@a; do @P@b; done")),
            ("until a; do b; done", Text("until @P@a; do @P@b; done")),
            (
                "for p in a b; do pnpm test; done",
                Text("for p in a b; do @P@pnpm test; done"),
            ),
            (
                "for p; do pnpm test; done",
                Text("for p; do @P@pnpm test; done"),
            ),
            (
                "for p in a b\ndo pnpm test\ndone",
                Text("for p in a b\ndo @P@pnpm test\ndone"),
            ),
            (
                "for p in $(pnpm list); do pnpm test; done",
                Text("for p in $(@P@pnpm list); do @P@pnpm test; done"),
            ),
            (
                "[[ -f x ]] && pnpm test",
                Text("[[ -f x ]] && @P@pnpm test"),
            ),
            ("[[ -n \"$(pnpm x)\" ]]", Text("[[ -n \"$(@P@pnpm x)\" ]]")),
            ("command pnpm test", Text("command @P@pnpm test")),
            ("command -v pnpm", Text("@P@command -v pnpm")),
            ("builtin cd x", Text("@P@builtin cd x")),
            ("exec pnpm test", Text("exec @P@pnpm test")),
            ("exec -a name pnpm test", Text("@P@exec -a name pnpm test")),
            ("noglob pnpm test", Text("noglob @P@pnpm test")),
            ("nocorrect pnpm test", Text("nocorrect @P@pnpm test")),
            ("env pnpm test", Text("@P@env pnpm test")),
            ("nice pnpm test", Text("@P@nice pnpm test")),
            ("timeout 5 pnpm test", Text("@P@timeout 5 pnpm test")),
            ("nohup pnpm test", Text("@P@nohup pnpm test")),
            ("sudo pnpm test", Text("@P@sudo pnpm test")),
            (
                "pnpm test 2>&1 | tail -5",
                Text("@P@pnpm test 2>&1 | @P@tail -5"),
            ),
            ("echo a >f 2>&1", Text("@P@echo a >f 2>&1")),
            ("echo a &>f", Text("@P@echo a &>f")),
            ("echo a &>>f", Text("@P@echo a &>>f")),
            ("echo a >&2", Text("@P@echo a >&2")),
            ("echo a >| f", Text("@P@echo a >| f")),
            ("echo a <> f", Text("@P@echo a <> f")),
            ("echo a <<< hi", Text("@P@echo a <<< hi")),
            ("cat <<EOF\nhi\nEOF", Text("@P@cat <<EOF\nhi\nEOF")),
            (
                "cat <<-EOF\n\thi\n\tEOF\npnpm test",
                Text("@P@cat <<-EOF\n\thi\n\tEOF\n@P@pnpm test"),
            ),
            (
                "cat <<A <<B\na\nA\nb\nB\npnpm test",
                Text("@P@cat <<A <<B\na\nA\nb\nB\n@P@pnpm test"),
            ),
            (
                "cat <<EOF > f && pnpm test\nbody\nEOF",
                Text("@P@cat <<EOF > f && @P@pnpm test\nbody\nEOF"),
            ),
            (
                "cat <<\\EOF\nhi\nEOF\npnpm test",
                Text("@P@cat <<\\EOF\nhi\nEOF\n@P@pnpm test"),
            ),
            ("cat <<\"EOF\"\nhi\nEOF", Text("@P@cat <<\"EOF\"\nhi\nEOF")),
            (
                "out=$(cat <<EOF\nhi\nEOF\n); pnpm test",
                Text("out=$(@P@cat <<EOF\nhi\nEOF\n); @P@pnpm test"),
            ),
            (
                "a=(1 \")\" 2) pnpm test",
                Text("a=(1 \")\" 2) @P@pnpm test"),
            ),
            ("a+=(x y) pnpm test", Text("a+=(x y) @P@pnpm test")),
            ("a= pnpm test", Text("a= @P@pnpm test")),
            ("FOO=~ pnpm test", Text("FOO=~ @P@pnpm test")),
            (
                "echo a > \"$(pnpm b)\"",
                Text("@P@echo a > \"$(@P@pnpm b)\""),
            ),
            ("echo a >> $(pnpm b)", Text("@P@echo a >> $(@P@pnpm b)")),
            ("echo ~/x", Text("@P@echo ~/x")),
            ("echo a{b}", Text("@P@echo a{b}")),
            ("echo a{b,c}", Text("@P@echo a{b,c}")),
            ("echo a~b", Text("@P@echo a~b")),
            (
                "echo `echo \\`pnpm\\``; pnpm z",
                Text("@P@echo `echo \\`pnpm\\``; @P@pnpm z"),
            ),
            ("FOO=1; pnpm test", Text("FOO=1; @P@pnpm test")),
            (
                "echo a > discard.txt 2>&1",
                Text("@P@echo a > discard.txt 2>&1"),
            ),
            ("time", Text("@P@time")),
            ("command", Text("@P@command")),
            ("exec", Text("@P@exec")),
            ("exec -- pnpm", Text("@P@exec -- pnpm")),
            ("builtin", Text("@P@builtin")),
            ("noglob", Text("@P@noglob")),
            ("echo }", Error),
            ("echo a; }", Error),
            (")", Error),
            ("}", Error),
            ("{fd}>file", Error),
            ("\n", Text("\n")),
            ("   ", Text("   ")),
            ("# only a comment", Text("# only a comment")),
            ("cat <<EOF\nhi", Error),
            ("cat <<EOF", Error),
            ("out=$(cat <<EOF)\n; pnpm z", Error),
            ("echo ${x", Error),
            ("echo $(pnpm", Error),
            ("echo $((1+2", Error),
            ("echo \"unterminated", Error),
            ("echo 'unterminated", Error),
            ("echo `unterminated", Error),
            ("echo <(pnpm", Error),
            ("alias ll='ls -l'", Error),
            ("alias", Error),
            ("\\alias x=y", Error),
            ("command alias x=y", Error),
            ("case x in a) echo;; esac", Error),
            ("select x in a; do echo; done", Error),
            ("function f { echo; }", Error),
            ("coproc cat", Error),
            ("((1+2))", Error),
            ("foo() { echo hi; }", Error),
            ("foo () { echo hi; }", Error),
            ("a[1]=x", Error),
            ("a[1]+=x", Error),
            ("a=(1 2", Error),
            ("a= (echo hi)", Error),
            ("echo =(x)", Error),
            ("echo foo(bar)", Error),
            ("for ((i=0;i<3;i++)); do echo; done", Error),
            ("echo a\rpnpm z", Error),
            ("echo a\0pnpm z", Error),
            ("echo \"a\rb\"", Text("@P@echo \"a\rb\"")),
            ("if a; then echo;", Error),
            ("if a; then echo; fi extra", Error),
            ("if a; then echo; done", Error),
            ("while a; do echo; fi", Error),
            ("for p in a b; do echo;", Error),
            ("for p in a b; do done", Error),
            ("for 1x; do echo; done", Error),
            ("echo a &&", Error),
            ("echo a |", Error),
            ("echo a && ; echo b", Error),
            ("echo a;; echo b", Error),
            ("{ echo a; } foo", Error),
            ("(echo a) foo", Error),
            ("echo a ||", Error),
            ("echo a &&", Error),
        ];
        assert!(table.len() >= 80, "table has {} entries", table.len());
        check_table(table);
    }

    #[test]
    fn word_values_and_literals() {
        let single = |command: &str| -> Site {
            let mut list = sites(command).expect("valid command");
            assert_eq!(list.len(), 1, "one site for {command:?}");
            list.remove(0)
        };

        let site = single("\"a b\"'c'");
        assert_eq!(
            site.words[0],
            Word {
                text: "a bc".to_string(),
                literal: true
            }
        );

        let site = single("git commit -m \"run pnpm test; cargo build\"");
        assert_eq!(site.words.len(), 4);
        assert_eq!(
            site.words[3],
            Word {
                text: "run pnpm test; cargo build".to_string(),
                literal: true
            }
        );

        let site = single("echo $HOME");
        assert_eq!(
            site.words[1],
            Word {
                text: "$HOME".to_string(),
                literal: false
            }
        );

        let site = single("echo \"$HOME\"");
        assert_eq!(
            site.words[1],
            Word {
                text: "\"$HOME\"".to_string(),
                literal: false
            }
        );

        let site = single("echo '*.txt'");
        assert_eq!(
            site.words[1],
            Word {
                text: "*.txt".to_string(),
                literal: true
            }
        );

        let site = single("echo *.txt");
        assert_eq!(
            site.words[1],
            Word {
                text: "*.txt".to_string(),
                literal: false
            }
        );

        let site = single("echo a\\*b");
        assert_eq!(
            site.words[1],
            Word {
                text: "a*b".to_string(),
                literal: true
            }
        );

        let site = single("echo a{b,c}");
        assert_eq!(
            site.words[1],
            Word {
                text: "a{b,c}".to_string(),
                literal: false
            }
        );

        let site = single("echo a{b}");
        assert_eq!(
            site.words[1],
            Word {
                text: "a{b}".to_string(),
                literal: true
            }
        );

        let site = single("echo a{1..3}");
        assert_eq!(
            site.words[1],
            Word {
                text: "a{1..3}".to_string(),
                literal: false
            }
        );

        let site = single("echo a{.b.c}");
        assert_eq!(
            site.words[1],
            Word {
                text: "a{.b.c}".to_string(),
                literal: true
            }
        );

        let site = single("echo ~/x");
        assert_eq!(
            site.words[1],
            Word {
                text: "~/x".to_string(),
                literal: false
            }
        );

        let site = single("echo a~b");
        assert_eq!(
            site.words[1],
            Word {
                text: "a~b".to_string(),
                literal: true
            }
        );

        let site = single("echo $'abc'");
        assert_eq!(
            site.words[1],
            Word {
                text: "abc".to_string(),
                literal: true
            }
        );

        let site = single("echo $'a\\nb'");
        assert_eq!(
            site.words[1],
            Word {
                text: "$'a\\nb'".to_string(),
                literal: false
            }
        );

        let site = single("echo $\"a b\"");
        assert_eq!(
            site.words[1],
            Word {
                text: "a b".to_string(),
                literal: true
            }
        );

        let site = single("echo \"a\\$b\" \"a\\\\b\" \"a\\qb\" 'a\\b' a\\ b");
        assert_eq!(
            site.words[1],
            Word {
                text: "a$b".to_string(),
                literal: true
            }
        );
        assert_eq!(
            site.words[2],
            Word {
                text: "a\\b".to_string(),
                literal: true
            }
        );
        assert_eq!(
            site.words[3],
            Word {
                text: "a\\qb".to_string(),
                literal: true
            }
        );
        assert_eq!(
            site.words[4],
            Word {
                text: "a\\b".to_string(),
                literal: true
            }
        );
        assert_eq!(
            site.words[5],
            Word {
                text: "a b".to_string(),
                literal: true
            }
        );

        let site = single("echo \">\" '<' '('");
        assert_eq!(
            site.words[1],
            Word {
                text: ">".to_string(),
                literal: true
            }
        );
        assert_eq!(
            site.words[2],
            Word {
                text: "<".to_string(),
                literal: true
            }
        );
        assert_eq!(
            site.words[3],
            Word {
                text: "(".to_string(),
                literal: true
            }
        );
    }

    #[test]
    fn assignments_offsets_and_redirections() {
        let list = sites("FOO=\"a b\" BAR=$x pnpm test").expect("valid");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].at, 17);
        assert_eq!(
            list[0].assignments,
            vec![
                Word {
                    text: "FOO=a b".to_string(),
                    literal: true
                },
                Word {
                    text: "BAR=$x".to_string(),
                    literal: false
                }
            ]
        );
        assert_eq!(
            list[0].words,
            vec![
                Word {
                    text: "pnpm".to_string(),
                    literal: true
                },
                Word {
                    text: "test".to_string(),
                    literal: true
                }
            ]
        );

        let list = sites("> f FOO=1 < g pnpm a b > h").expect("valid");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].at, 14);
        assert_eq!(list[0].assignments.len(), 1);
        assert_eq!(
            list[0].words,
            vec![
                Word {
                    text: "pnpm".to_string(),
                    literal: true
                },
                Word {
                    text: "a".to_string(),
                    literal: true
                },
                Word {
                    text: "b".to_string(),
                    literal: true
                }
            ]
        );

        let list = sites("a=(1 \")\" 2) pnpm test").expect("valid");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].at, 12);
        assert_eq!(
            list[0].assignments,
            vec![Word {
                text: "a=(1 \")\" 2)".to_string(),
                literal: false
            }]
        );

        let list = sites("a=($(pnpm inner)) pnpm outer").expect("valid array");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].assignments.len(), 1);
        assert!(!list[0].assignments[0].literal);
        assert_eq!(list[0].words[0].text, "pnpm");
        assert_eq!(list[0].words[1].text, "outer");

        let list = sites("echo a > f pnpm b").expect("valid");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].words.len(), 4);
        assert_eq!(list[0].words[0].text, "echo");
        assert_eq!(list[0].words[1].text, "a");
        assert_eq!(list[0].words[2].text, "pnpm");
        assert_eq!(list[0].words[3].text, "b");
    }

    #[test]
    fn wrappers_keep_their_position() {
        let one = |command: &str| -> Site {
            let mut list = sites(command).expect("valid");
            assert_eq!(list.len(), 1, "{command:?}");
            list.remove(0)
        };
        assert_eq!(one("time pnpm build").at, 5);
        assert_eq!(one("time -p pnpm build").at, 8);
        assert_eq!(one("command pnpm build").at, 8);
        let site = one("command -v pnpm");
        assert_eq!(site.at, 0);
        assert_eq!(site.words[0].text, "command");
        assert_eq!(one("builtin cd x").at, 0);
        assert_eq!(one("exec pnpm build").at, 5);
        let site = one("exec -a name pnpm");
        assert_eq!(site.at, 0);
        assert_eq!(site.words[0].text, "exec");
        assert_eq!(one("noglob pnpm build").at, 7);
        assert_eq!(one("nocorrect pnpm build").at, 10);
        for name in ["env", "nice", "timeout", "nohup", "sudo"] {
            let command = format!("{name} pnpm build");
            let site = one(&command);
            assert_eq!(site.at, 0);
            assert_eq!(site.words[0].text, name);
        }
    }

    #[test]
    fn nested_substitutions_and_expansions() {
        let list = sites("X=\"$(a \"b $(c)\")\" pnpm test").expect("valid");
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].at, 5);
        assert_eq!(
            list[0].words,
            vec![
                Word {
                    text: "a".to_string(),
                    literal: true
                },
                Word {
                    text: "\"b $(c)\"".to_string(),
                    literal: false
                }
            ]
        );
        assert_eq!(list[1].at, 12);
        assert_eq!(list[1].words[0].text, "c");
        assert_eq!(list[2].at, 18);
        assert_eq!(list[2].words[0].text, "pnpm");
        assert_eq!(list[2].assignments.len(), 1);
        assert!(!list[2].assignments[0].literal);

        let list = sites("echo ${x:-$(a \"b\")}").expect("valid");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].words[0].text, "echo");
        assert_eq!(list[1].words[0].text, "a");
        assert_eq!(list[1].words[1].text, "b");

        let list = sites("echo `pnpm test` $((pnpm test))").expect("valid");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].words.len(), 3);
        assert!(!list[0].words[1].literal);
        assert!(!list[0].words[2].literal);
        assert_eq!(list[0].words[1].text, "`pnpm test`");
        assert_eq!(list[0].words[2].text, "$((pnpm test))");

        let list = sites("echo <(pnpm a) >(pnpm b) | tail").expect("valid");
        let ats: Vec<usize> = list.iter().map(|site| site.at).collect();
        assert_eq!(ats, vec![0, 7, 17, 27]);
    }

    #[test]
    fn heredocs_are_data_and_keep_offsets() {
        let script = "cat <<'EOF'\n$(pnpm fake) ; pnpm fake2\nEOF\npnpm real";
        let list = sites(script).expect("valid");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].at, 0);
        assert_eq!(list[0].words.len(), 1);
        assert_eq!(list[1].words[0].text, "pnpm");
        assert_eq!(list[1].words[1].text, "real");
        assert!(script[list[1].at..].starts_with("pnpm real"));

        let script = "cat <<EOF > f && pnpm one\ntext $(pnpm fake)\nEOF\npnpm two";
        let list = sites(script).expect("valid");
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].words[0].text, "cat");
        assert_eq!(list[1].words[0].text, "pnpm");
        assert_eq!(list[1].words[1].text, "one");
        assert_eq!(list[2].words[0].text, "pnpm");
        assert_eq!(list[2].words[1].text, "two");

        let script = "out=$(cat <<EOF\nnot a site $(x)\nEOF\n); echo \"$out\"";
        let list = sites(script).expect("valid");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].words[0].text, "cat");
        assert_eq!(list[1].words[0].text, "echo");

        let script = "cat <<A <<B\na\nA\nb $(pnpm fake)\nB\npnpm ok";
        let list = sites(script).expect("valid");
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].words[0].text, "pnpm");
        assert_eq!(list[1].words[1].text, "ok");
    }

    #[test]
    fn rejects_long_and_deep_inputs_without_panicking() {
        assert_eq!(sites(""), Ok(Vec::new()));
        let long = format!("echo {}", "a".repeat(MAX_INPUT));
        assert!(sites(&long).is_err());
        let limit = "a".repeat(MAX_INPUT);
        assert!(sites(&limit).is_ok());

        let deep_subst = format!(
            "{}echo hi{}",
            "$(".repeat(MAX_DEPTH + 5),
            ")".repeat(MAX_DEPTH + 5)
        );
        assert!(sites(&deep_subst).is_err());

        let deep_brace = format!(
            "{}x{}",
            "${".repeat(MAX_DEPTH + 5),
            "}".repeat(MAX_DEPTH + 5)
        );
        assert!(sites(&deep_brace).is_err());

        let deep_subshell = format!(
            "(echo hi{}{})",
            "; (echo hi".repeat(MAX_DEPTH + 5),
            ")".repeat(MAX_DEPTH + 5)
        );
        assert!(sites(&deep_subshell).is_err());

        assert!(sites("echo a\r\n").is_err());
        assert!(sites("echo a\0b").is_err());
        assert!(sites("echo \"a\rb\"").is_ok());
        assert!(sites("echo é\n").is_ok());
    }

    fn is_shell_builtin(name: &str) -> bool {
        matches!(
            name,
            "alias"
                | "bg"
                | "bind"
                | "break"
                | "builtin"
                | "caller"
                | "cd"
                | "command"
                | "compgen"
                | "complete"
                | "continue"
                | "declare"
                | "dirs"
                | "disown"
                | "echo"
                | "enable"
                | "eval"
                | "exec"
                | "exit"
                | "export"
                | "false"
                | "fc"
                | "fg"
                | "getopts"
                | "hash"
                | "help"
                | "history"
                | "jobs"
                | "kill"
                | "let"
                | "local"
                | "logout"
                | "mapfile"
                | "popd"
                | "printf"
                | "pushd"
                | "pwd"
                | "read"
                | "readarray"
                | "readonly"
                | "return"
                | "set"
                | "shift"
                | "shopt"
                | "source"
                | "suspend"
                | "test"
                | "times"
                | "trap"
                | "true"
                | "type"
                | "typeset"
                | "ulimit"
                | "umask"
                | "unalias"
                | "unset"
                | "wait"
                | "."
                | "["
                | ":"
        )
    }

    fn is_external_in_bin(word: &Word) -> bool {
        if !word.literal {
            return false;
        }
        let name = word.text.as_str();
        if name.is_empty() || name.contains('/') || is_shell_builtin(name) {
            return false;
        }
        ["/bin", "/usr/bin"]
            .iter()
            .any(|dir| Path::new(dir).join(name).is_file())
    }

    fn wrap_external_commands(script: &str) -> String {
        let list = sites(script).expect("behavior script must scan");
        let mut offsets = Vec::new();
        for site in list {
            if let Some(word) = site.words.first()
                && is_external_in_bin(word)
            {
                offsets.push(site.at);
            }
        }
        let mut result = script.to_string();
        for at in offsets.into_iter().rev() {
            result.insert_str(at, "/usr/bin/env ");
        }
        result
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "puffkip-shell-test-{}-{}-{}",
                std::process::id(),
                number,
                tag
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temporary directory");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Entry {
        Dir,
        File(Vec<u8>),
    }

    fn snapshot(root: &Path) -> BTreeMap<String, Entry> {
        fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Entry>) {
            let mut entries: Vec<_> = fs::read_dir(dir)
                .expect("read directory")
                .filter_map(|entry| entry.ok())
                .collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let path = entry.path();
                let relative = path
                    .strip_prefix(base)
                    .expect("relative path")
                    .to_string_lossy()
                    .into_owned();
                let metadata = match fs::symlink_metadata(&path) {
                    Ok(metadata) => metadata,
                    Err(_) => continue,
                };
                if metadata.is_dir() {
                    out.insert(relative, Entry::Dir);
                    walk(base, &path, out);
                } else if metadata.is_file() {
                    let bytes = fs::read(&path).expect("read created file");
                    out.insert(relative, Entry::File(bytes));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    fn run_bash(dir: &Path, script: &str) -> (Vec<u8>, Option<i32>) {
        let output = Command::new("/bin/bash")
            .arg("-c")
            .arg(script)
            .current_dir(dir)
            .output()
            .expect("run /bin/bash");
        (output.stdout, output.status.code())
    }

    #[test]
    fn behavior_matches_direct_bash() {
        let scripts: &[&str] = &[
            "echo hello\n",
            "printf '%s\\n' a b c\n",
            "true && echo ok\n",
            "false || echo fallback\n",
            "cat <<'EOF'\nline one\nline two\nEOF\n",
            "cat <<EOF\nhello world\nEOF\n",
            "cat > out.txt <<'EOF'\nalpha\nbeta\nEOF\ncat out.txt\n",
            "printf 'b\\na\\n' > data.txt\nsort data.txt > sorted.txt\ncat sorted.txt\n",
            "for x in a b c; do echo $x; done\n",
            "for x in 1 2 3; do printf '%s ' $x; done\necho\n",
            "i=0\nwhile test $i -lt 3; do echo $i; i=$((i + 1)); done\n",
            "if test -f missing.txt; then echo yes; else echo no; fi\n",
            "mkdir sub && touch sub/a.txt && cp sub/a.txt sub/b.txt && cat sub/b.txt\n",
            "printf 'one\\ntwo\\nthree\\n' > lines.txt\nwc -l lines.txt\n",
            "printf 'a\\nb\\na\\n' | sort | uniq\n",
            "echo 'hello world' | tr a-z A-Z\n",
            "printf 'x\\ny\\n' | grep y\n",
            "printf '1\\n2\\n3\\n' | head -n 2\n",
            "printf '1\\n2\\n3\\n' | tail -n 1\n",
            "printf 'a:b:c\\n' | cut -d: -f2\n",
            "out=$(printf 'hi\\nthere\\n' | wc -l); echo \"count=$out\"\n",
            "echo \"result: $(printf 'x')\"\n",
            "x=$(cat <<'EOF'\nheredoc body\nEOF\n); echo \"$x\"\n",
            "cat <<EOF > h.txt && echo done\nbody line\nEOF\ncat h.txt\n",
            "cat <<-EOF > tab.txt\n\tindented\n\tEOF\ncat tab.txt\n",
            "cat <<A <<B > discard.txt\na\nA\nb\nB\n",
            "FOO=one sh -c 'echo $FOO'\n",
            "cd sub 2>/dev/null || mkdir sub\ncd sub && printf 'x' > f.txt && cat f.txt\n",
            "echo a | cat > out.txt\ncat out.txt\n",
            "echo start; (echo inner; printf 'x\\n' > side.txt); cat side.txt\n",
            "{ echo group; cat > g.txt; } <<'EOF'\ngroup data\nEOF\ncat g.txt\n",
            "echo one > a.txt\necho two >> a.txt\ncat a.txt | wc -l\n",
            "echo overwrite > x.txt\ncat < x.txt\n",
            "echo here > here.txt\ncat here.txt > discard.txt 2>&1 || true\n",
            "printf 'a\\nb\\n' > in.txt\nwhile read line; do echo \"got:$line\"; done < in.txt\n",
            "for p in a b; do echo $p; done\n",
            "if echo trigger | grep -q trigger; then echo found; fi\n",
            "printf 'c\\nb\\na\\n' | sort -r\n",
            "cat > f1.txt <<'EOF'\n1\n2\n3\nEOF\nsed -n '2p' f1.txt\n",
            "printf 'foo bar\\n' | cut -d' ' -f1\n",
            "x=$(echo hi); printf '%s\\n' \"$x\"\n",
            "echo a > f && cat f && echo b >> f && tail -n 1 f\n",
            "cat <<'EOF' | wc -c\nabc\nEOF\n",
            "mkdir -p layers/a && printf 'x\\n' > layers/a/file && cat layers/a/file\n",
            "printf 'x\\ny\\n' | sed 's/x/z/' | tr y Y\n",
            "true | false | true; echo $?\n",
            "for n in 1 2; do if test $n -eq 1; then echo one; else echo other; fi; done\n",
            "echo before; out=$(cat <<EOF\nsub body\nEOF\n); echo \"$out\"; echo after\n",
            "cat <<EOF > discard.txt || echo fail\nok\nEOF\necho end\n",
            "printf 'z\\na\\n' > in.txt && sort < in.txt > out.txt && cat out.txt\n",
        ];
        assert!(scripts.len() >= 40);
        let mut inserted_total = 0;
        for (index, script) in scripts.iter().enumerate() {
            let wrapped = wrap_external_commands(script);
            inserted_total += (wrapped.matches("/usr/bin/env ").count()
                - script.matches("/usr/bin/env ").count())
            .max(0);

            let syntax = Command::new("/bin/bash")
                .args(["-n", "-c", &wrapped])
                .output()
                .expect("bash -n");
            assert!(
                syntax.status.success(),
                "bash -n rejected script {index}: {wrapped:?}: {}",
                String::from_utf8_lossy(&syntax.stderr)
            );

            let original_dir = TempDir::new("orig");
            let wrapped_dir = TempDir::new("wrapped");
            let (original_stdout, original_status) = run_bash(original_dir.path(), script);
            let (wrapped_stdout, wrapped_status) = run_bash(wrapped_dir.path(), &wrapped);
            assert_eq!(
                original_status, wrapped_status,
                "status differs for script {index}: {script:?} -> {wrapped:?}"
            );
            assert_eq!(
                original_stdout, wrapped_stdout,
                "stdout differs for script {index}: {script:?} -> {wrapped:?}"
            );
            assert_eq!(
                snapshot(original_dir.path()),
                snapshot(wrapped_dir.path()),
                "files differ for script {index}: {script:?} -> {wrapped:?}"
            );
        }
        assert!(
            inserted_total >= 20,
            "too few wrapped commands: {inserted_total}"
        );
    }

    #[test]
    fn robustness_loop_on_random_fragments() {
        let fragments: &[&str] = &[
            "echo",
            "pnpm",
            "test",
            " ",
            "  ",
            "\t",
            "\n",
            ";",
            "&",
            "&&",
            "||",
            "|",
            "|&",
            "; ",
            "&& ",
            "| ",
            "(",
            ")",
            "{",
            "}",
            "{ ",
            " }",
            "if ",
            "then ",
            "fi",
            "for ",
            "for p in a b; do ",
            "done",
            "while ",
            "do ",
            "[[ ",
            " ]]",
            "time ",
            "command ",
            "exec ",
            "builtin ",
            "noglob ",
            "nocorrect ",
            "FOO=1 ",
            "a=(",
            "a[1]=x",
            "a+=",
            "<<EOF\n",
            "EOF\n",
            "<<-X\n",
            "X\n",
            "<<<",
            ">",
            ">>",
            "<",
            ">&",
            "<&",
            "&>",
            "&>>",
            "2>&1",
            "2>",
            "\\",
            "\\\n",
            "'",
            "\"",
            "$",
            "$(",
            "$((",
            "))",
            "${",
            "}",
            "$'",
            "$'a\\n'",
            "`",
            "`x`",
            "#",
            "# c\n",
            "~",
            "*",
            "?",
            "[",
            "a{b,c}",
            "a{b}",
            "=(x)",
            "<(",
            ">(",
            "alias ",
            "=",
            "\r",
            "\0",
            "é",
            "日本",
            "FOO=~ ",
            "sudo ",
            "env ",
            "!",
            "if true; then echo; fi",
            "cat <<EOF\n",
            "EOF",
            ">out",
            " 2>&1",
            "\"$x\"",
            "'$x'",
            "a\\ b",
            "\\$",
            "$((1+2))",
            "${x:-\"}\"}",
        ];
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let next = |state: &mut u64| -> u64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        };
        let started = Instant::now();
        for _ in 0..4000 {
            let count = (next(&mut state) % 11) as usize;
            let mut input = String::new();
            for _ in 0..count {
                let index = (next(&mut state) as usize) % fragments.len();
                input.push_str(fragments[index]);
            }
            if let Ok(list) = sites(&input) {
                let mut previous: Option<usize> = None;
                for site in &list {
                    assert!(
                        site.at < input.len(),
                        "offset out of bounds for {input:?}: {}",
                        site.at
                    );
                    assert!(
                        input.is_char_boundary(site.at),
                        "offset not on char boundary for {input:?}: {}",
                        site.at
                    );
                    if let Some(prev) = previous {
                        assert!(
                            prev < site.at,
                            "offsets not strictly increasing for {input:?}: {prev} then {}",
                            site.at
                        );
                    }
                    assert!(!site.words.is_empty(), "site without words for {input:?}");
                    previous = Some(site.at);
                }
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "robustness loop took {:?}",
            started.elapsed()
        );
    }
}
