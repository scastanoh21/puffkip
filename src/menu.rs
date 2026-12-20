//! Keyboard-navigable Ratatui setup checklist for `puffkip init`.
//!
//! The checklist only collects explicit choices. It never writes files, starts
//! services or talks to the daemon; the coordinator previews the returned
//! [`Choices`] and asks for confirmation separately.

use std::io::{self, IsTerminal};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Terminal,
    backend::CrosstermBackend,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Paragraph},
};

// The palette, NO_COLOR handling and terminal guard are shared with the
// dashboard, Groups and Settings.
use crate::dashboard::theme::{SIGNATURE, TerminalGuard, Theme, is_action_key, terminal_attached};

/// Explicit selections returned by the setup checklist.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choices {
    /// Client names explicitly selected for local MCP and the shared skill.
    pub clients: Vec<String>,
    /// Client names explicitly selected for guidance only.
    pub instructions: Vec<String>,
    /// Whether to offer starting the per-user service (only offered offline).
    pub start: bool,
    /// Whether identical existing R11 entries may be adopted.
    pub adopt: bool,
    /// `None` for Off, `Some("standard")` or `Some("extended")`.
    pub shims: Option<String>,
    /// Whether to add the managed shim directory to PATH for the given shell.
    pub path: bool,
}

/// Run the interactive setup checklist on a terminal.
///
/// `clients` carries each client name and whether it was detected, including a
/// possible `codex-active` profile. `offline` means no local daemon is running,
/// which enables the optional user-service row. `shell` enables the PATH row
/// for that shell when supplied.
pub fn choose(
    clients: &[(String, bool)],
    offline: bool,
    shell: Option<&str>,
) -> io::Result<Option<Choices>> {
    if !terminal_attached(io::stdin().is_terminal(), io::stdout().is_terminal()) {
        return Err(io::Error::other(
            "setup checklist requires an interactive terminal",
        ));
    }
    let mut app = App::new(Theme::from_env(), clients, offline, shell);
    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;
    loop {
        terminal.draw(|frame| render(frame, &mut app))?;
        match event::read()? {
            Event::Key(key) if is_action_key(&key) => match handle_key(&mut app, key) {
                KeyOutcome::Unchanged | KeyOutcome::Changed => {}
                KeyOutcome::Submit(choices) => return Ok(Some(choices)),
                KeyOutcome::Abort => return Ok(None),
            },
            _ => {}
        }
    }
}

#[derive(Clone, Debug)]
struct ClientEntry {
    name: String,
    detected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShimsProfile {
    Off,
    Standard,
    Extended,
}

impl ShimsProfile {
    fn cycle(self) -> Self {
        match self {
            Self::Off => Self::Standard,
            Self::Standard => Self::Extended,
            Self::Extended => Self::Off,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Standard => "Standard",
            Self::Extended => "Extended",
        }
    }

    fn choice(self) -> Option<String> {
        match self {
            Self::Off => None,
            Self::Standard => Some("standard".to_owned()),
            Self::Extended => Some("extended".to_owned()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Item {
    Connect(usize),
    Guidance(usize),
    Service,
    Adopt,
    Shims,
    Path,
}

impl Item {
    fn section(self) -> Section {
        match self {
            Self::Connect(_) | Self::Guidance(_) => Section::Clients,
            Self::Service | Self::Adopt => Section::Entries,
            Self::Shims | Self::Path => Section::Shims,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Clients,
    Entries,
    Shims,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Checklist,
    Review,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Viewport {
    total: usize,
    visible: usize,
    offset: usize,
}

impl Viewport {
    fn max_scroll(&self) -> usize {
        self.total.saturating_sub(self.visible)
    }
}

struct App {
    theme: Theme,
    clients: Vec<ClientEntry>,
    offline: bool,
    shell: Option<String>,
    connect: Vec<bool>,
    guidance: Vec<bool>,
    start: bool,
    adopt: bool,
    shims: ShimsProfile,
    path: bool,
    items: Vec<Item>,
    selected: usize,
    mode: Mode,
    scroll: usize,
    review_scroll: usize,
    viewport: Viewport,
}

impl App {
    fn new(theme: Theme, clients: &[(String, bool)], offline: bool, shell: Option<&str>) -> Self {
        let entries: Vec<ClientEntry> = clients
            .iter()
            .map(|(name, detected)| ClientEntry {
                name: name.clone(),
                detected: *detected,
            })
            .collect();
        let shell = shell.filter(|s| !s.is_empty()).map(str::to_owned);
        let mut items = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            items.push(Item::Connect(index));
            if entry.name != "agy" {
                items.push(Item::Guidance(index));
            }
        }
        if offline {
            items.push(Item::Service);
        }
        items.push(Item::Adopt);
        items.push(Item::Shims);
        if shell.is_some() {
            items.push(Item::Path);
        }
        let connect = vec![false; entries.len()];
        let guidance = vec![false; entries.len()];
        Self {
            theme,
            clients: entries,
            offline,
            shell,
            connect,
            guidance,
            start: false,
            adopt: false,
            shims: ShimsProfile::Off,
            path: false,
            items,
            selected: 0,
            mode: Mode::Checklist,
            scroll: 0,
            review_scroll: 0,
            viewport: Viewport::default(),
        }
    }

    fn choices(&self) -> Choices {
        let mut clients = Vec::new();
        let mut instructions = Vec::new();
        for (index, client) in self.clients.iter().enumerate() {
            if self.connect[index] {
                clients.push(client.name.clone());
            }
            if self.guidance[index] {
                instructions.push(client.name.clone());
            }
        }
        Choices {
            clients,
            instructions,
            start: self.offline && self.start,
            adopt: self.adopt,
            shims: self.shims.choice(),
            path: self.shell.is_some() && self.path,
        }
    }

    fn selected_item(&self) -> Option<Item> {
        self.items.get(self.selected).copied()
    }

    fn toggle(&mut self) {
        let Some(item) = self.selected_item() else {
            return;
        };
        match item {
            Item::Connect(index) => self.connect[index] = !self.connect[index],
            Item::Guidance(index) => self.guidance[index] = !self.guidance[index],
            Item::Service => {
                if self.offline {
                    self.start = !self.start;
                }
            }
            Item::Adopt => self.adopt = !self.adopt,
            Item::Shims => self.shims = self.shims.cycle(),
            Item::Path => {
                if self.shell.is_some() {
                    self.path = !self.path;
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum KeyOutcome {
    Unchanged,
    Changed,
    Submit(Choices),
    Abort,
}

fn handle_key(app: &mut App, key: KeyEvent) -> KeyOutcome {
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'C'))
    {
        return KeyOutcome::Abort;
    }
    match app.mode {
        Mode::Checklist => match key.code {
            KeyCode::Char('q' | 'Q') | KeyCode::Esc => KeyOutcome::Abort,
            KeyCode::Up | KeyCode::Char('k') => {
                if app.selected > 0 {
                    app.selected -= 1;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if app.selected + 1 < app.items.len() {
                    app.selected += 1;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            KeyCode::Home => {
                if app.selected > 0 {
                    app.selected = 0;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            KeyCode::End => {
                let last = app.items.len().saturating_sub(1);
                if app.selected < last {
                    app.selected = last;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            KeyCode::PageUp => {
                let next = app.selected.saturating_sub(5);
                if next != app.selected {
                    app.selected = next;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            KeyCode::PageDown => {
                let next = app
                    .selected
                    .saturating_add(5)
                    .min(app.items.len().saturating_sub(1));
                if next != app.selected {
                    app.selected = next;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            KeyCode::Char(' ') => {
                app.toggle();
                KeyOutcome::Changed
            }
            KeyCode::Enter => {
                app.mode = Mode::Review;
                app.review_scroll = 0;
                KeyOutcome::Changed
            }
            _ => KeyOutcome::Unchanged,
        },
        Mode::Review => match key.code {
            KeyCode::Char('q' | 'Q') | KeyCode::Esc => KeyOutcome::Abort,
            KeyCode::Left | KeyCode::Backspace => {
                app.mode = Mode::Checklist;
                KeyOutcome::Changed
            }
            KeyCode::Enter => KeyOutcome::Submit(app.choices()),
            KeyCode::Up | KeyCode::Char('k') => {
                if app.review_scroll > 0 {
                    app.review_scroll -= 1;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if app.review_scroll < app.viewport.max_scroll() {
                    app.review_scroll += 1;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            KeyCode::PageUp => {
                let next = app.review_scroll.saturating_sub(5);
                if next != app.review_scroll {
                    app.review_scroll = next;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            KeyCode::PageDown => {
                let next = app
                    .review_scroll
                    .saturating_add(5)
                    .min(app.viewport.max_scroll());
                if next != app.review_scroll {
                    app.review_scroll = next;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            KeyCode::Home => {
                if app.review_scroll > 0 {
                    app.review_scroll = 0;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            KeyCode::End => {
                let last = app.viewport.max_scroll();
                if app.review_scroll < last {
                    app.review_scroll = last;
                    KeyOutcome::Changed
                } else {
                    KeyOutcome::Unchanged
                }
            }
            _ => KeyOutcome::Unchanged,
        },
    }
}

fn render(frame: &mut ratatui::Frame<'_>, app: &mut App) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let header_h = if area.height >= 10 && area.width >= 40 {
        2
    } else {
        1
    };
    let footer_h = if area.height >= 16 && area.width >= 40 {
        2
    } else {
        1
    };
    let header_h = header_h.min(area.height);
    let footer_h = footer_h.min(area.height.saturating_sub(header_h));
    let body_h = area.height.saturating_sub(header_h + footer_h);
    let header_area = Rect::new(area.x, area.y, area.width, header_h);
    let body_area = Rect::new(area.x, area.y + header_h, area.width, body_h);
    let footer_area = Rect::new(area.x, area.y + header_h + body_h, area.width, footer_h);
    render_header(frame, app, header_area);
    if body_h > 0 {
        render_body(frame, app, body_area);
    }
    render_footer(frame, app, footer_area);
}

fn brand_spans(theme: Theme, tagline: bool) -> (Vec<Span<'static>>, usize) {
    let mut spans = vec![Span::raw(" ")];
    for (index, symbol) in SIGNATURE.iter().enumerate() {
        let style = if index == 0 || index == 2 {
            theme.mint_bold()
        } else {
            theme.cyan_bold()
        };
        spans.push(Span::styled(symbol.to_string(), style));
    }
    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        crate::brand::NAME.to_owned(),
        theme.text_bold(),
    ));
    if tagline {
        spans.push(Span::styled(" · ".to_owned(), theme.slate()));
        spans.push(Span::styled("setup checklist".to_owned(), theme.muted()));
    }
    let len = spans.iter().map(|span| span.width()).sum();
    (spans, len)
}

fn brand_line(theme: Theme, width: usize, offline: bool) -> Line<'static> {
    let (status, status_style) = if offline {
        ("○ daemon offline", theme.amber_bold())
    } else {
        ("● daemon online", theme.mint_bold())
    };
    let status_len = status.chars().count();
    for tagline in [true, false] {
        let (mut spans, left_len) = brand_spans(theme, tagline);
        let minimum = if tagline { 56 } else { 0 };
        if width >= minimum && left_len + 2 + status_len <= width {
            let pad = width.saturating_sub(left_len + status_len);
            if pad > 0 {
                spans.push(Span::raw(" ".repeat(pad)));
            }
            spans.push(Span::styled(status.to_owned(), status_style));
            return Line::from(spans);
        }
    }
    let (spans, _) = brand_spans(theme, false);
    Line::from(spans)
}

fn render_header(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    let width = usize::from(area.width);
    let mut lines = vec![brand_line(theme, width, app.offline)];
    if area.height >= 2 {
        let subtitle = if width >= 70 {
            " Opt in explicitly. Nothing is written until you confirm the preview."
        } else if width >= 44 {
            " Nothing is written until you confirm the preview."
        } else {
            " Opt in explicitly."
        };
        lines.push(Line::from(Span::styled(subtitle.to_owned(), theme.muted())));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn inset_h(area: Rect, columns: u16) -> Rect {
    if area.width <= columns.saturating_mul(2) {
        return Rect::new(area.x, area.y, 0, area.height);
    }
    Rect::new(
        area.x + columns,
        area.y,
        area.width - columns.saturating_mul(2),
        area.height,
    )
}

fn render_body(frame: &mut ratatui::Frame<'_>, app: &mut App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    let bordered = area.width >= 12 && area.height >= 3;
    let mut block = Block::default()
        .border_type(BorderType::Rounded)
        .border_style(theme.border());
    if bordered {
        block = block.borders(Borders::ALL);
    }
    let inner = block.inner(area);
    let content = if bordered { inset_h(inner, 1) } else { inner };
    if content.width == 0 || content.height == 0 {
        if bordered {
            frame.render_widget(block, area);
        }
        return;
    }
    let width = usize::from(content.width);
    let (lines, selected_line) = match app.mode {
        Mode::Checklist => build_checklist_lines(app, width),
        Mode::Review => build_review_lines(app, width),
    };
    let total = lines.len();
    let visible = usize::from(content.height);
    let offset = match app.mode {
        Mode::Checklist => {
            let mut offset = app.scroll;
            if let Some(selected) = selected_line {
                if selected < offset {
                    offset = selected;
                }
                let end = offset.saturating_add(visible);
                if selected >= end {
                    offset = selected + 1 - visible;
                }
            }
            offset = offset.min(total.saturating_sub(visible));
            app.scroll = offset;
            offset
        }
        Mode::Review => {
            let max = total.saturating_sub(visible);
            if app.review_scroll > max {
                app.review_scroll = max;
            }
            app.review_scroll
        }
    };
    app.viewport = Viewport {
        total,
        visible,
        offset,
    };
    if bordered {
        let title = match app.mode {
            Mode::Checklist => " Setup checklist ",
            Mode::Review => " Review selections ",
        };
        block = block.title(Line::from(Span::styled(
            title.to_owned(),
            theme.cyan_bold(),
        )));
        if total > visible && area.width >= 46 {
            let rows = format!(
                " rows {}-{} of {} ",
                offset + 1,
                (offset + visible).min(total),
                total
            );
            block = block.title(Line::styled(rows, theme.amber_bold()).right_aligned());
        }
        frame.render_widget(block, area);
    }
    let shown: Vec<Line<'static>> = lines.into_iter().skip(offset).take(visible).collect();
    frame.render_widget(Paragraph::new(shown), content);
}

fn section_line(theme: Theme, section: Section) -> Line<'static> {
    let label = match section {
        Section::Clients => "CLIENT INTEGRATIONS",
        Section::Entries => "SERVICE & EXISTING ENTRIES",
        Section::Shims => "SHIMS & PATH",
    };
    Line::from(Span::styled(label.to_owned(), theme.cyan_bold()))
}

fn padded_line(mut spans: Vec<Span<'static>>, width: usize, base: Style) -> Line<'static> {
    let used: usize = spans.iter().map(|span| span.width()).sum();
    if used < width {
        spans.push(Span::styled(" ".repeat(width - used), base));
    }
    Line::from(spans)
}

fn row_style(selected: bool, selected_style: Style, semantic: Style) -> Style {
    if selected { selected_style } else { semantic }
}

fn client_line(
    theme: Theme,
    selected: bool,
    checked: bool,
    client: &ClientEntry,
    name_width: usize,
    action: &'static str,
    width: usize,
) -> Line<'static> {
    let chosen = theme.selected();
    let base = row_style(selected, chosen, Style::default());
    let pointer = row_style(selected, chosen, theme.amber_bold());
    let check = row_style(
        selected,
        chosen,
        if checked {
            theme.mint_bold()
        } else {
            theme.slate()
        },
    );
    let name_style = row_style(selected, chosen, theme.text_bold());
    let action_style = row_style(selected, chosen, theme.text());
    let badge = row_style(
        selected,
        chosen,
        if client.detected {
            theme.mint()
        } else {
            theme.muted()
        },
    );
    let spans = vec![
        Span::styled((if selected { "▸ " } else { "  " }).to_owned(), pointer),
        Span::styled(format!("[{}] ", if checked { 'x' } else { ' ' }), check),
        Span::styled(
            format!("{:<width$}  ", client.name, width = name_width),
            name_style,
        ),
        Span::styled(format!("{action:<18} "), action_style),
        Span::styled(
            (if client.detected {
                "detected"
            } else {
                "not detected"
            })
            .to_owned(),
            badge,
        ),
    ];
    padded_line(spans, width, base)
}

fn toggle_line(
    theme: Theme,
    selected: bool,
    checked: bool,
    label: &str,
    width: usize,
) -> Line<'static> {
    let chosen = theme.selected();
    let base = row_style(selected, chosen, Style::default());
    let pointer = row_style(selected, chosen, theme.amber_bold());
    let check = row_style(
        selected,
        chosen,
        if checked {
            theme.mint_bold()
        } else {
            theme.slate()
        },
    );
    let label_style = row_style(selected, chosen, theme.text());
    let spans = vec![
        Span::styled((if selected { "▸ " } else { "  " }).to_owned(), pointer),
        Span::styled(format!("[{}] ", if checked { 'x' } else { ' ' }), check),
        Span::styled(label.to_owned(), label_style),
    ];
    padded_line(spans, width, base)
}

fn shims_line(theme: Theme, selected: bool, current: ShimsProfile, width: usize) -> Line<'static> {
    let chosen = theme.selected();
    let base = row_style(selected, chosen, Style::default());
    let pointer = row_style(selected, chosen, theme.amber_bold());
    let label = row_style(selected, chosen, theme.text());
    let mut spans = vec![
        Span::styled((if selected { "▸ " } else { "  " }).to_owned(), pointer),
        Span::styled(format!("{:<20}", "Shims profile"), label),
    ];
    for (index, profile) in [
        ShimsProfile::Off,
        ShimsProfile::Standard,
        ShimsProfile::Extended,
    ]
    .into_iter()
    .enumerate()
    {
        let active = profile == current;
        let text = if active {
            format!("[ {} ]", profile.label())
        } else {
            format!("  {}  ", profile.label())
        };
        let style = row_style(
            selected,
            chosen,
            if active {
                theme.mint_bold()
            } else {
                theme.muted()
            },
        );
        spans.push(Span::styled(text, style));
        if index < 2 {
            spans.push(Span::styled(" ".to_owned(), base));
        }
    }
    padded_line(spans, width, base)
}

fn build_checklist_lines(app: &App, width: usize) -> (Vec<Line<'static>>, Option<usize>) {
    let theme = app.theme;
    let name_width = app
        .clients
        .iter()
        .map(|client| client.name.chars().count())
        .max()
        .unwrap_or(8)
        .clamp(8, 16);
    let mut lines = Vec::new();
    let mut selected_line = None;
    if app.clients.is_empty() {
        lines.push(section_line(theme, Section::Clients));
        lines.push(Line::from(Span::styled(
            "  No supported clients were supplied.".to_owned(),
            theme.muted(),
        )));
    }
    let mut current_section = None;
    for (index, item) in app.items.iter().enumerate() {
        let section = item.section();
        if current_section != Some(section) {
            current_section = Some(section);
            lines.push(section_line(theme, section));
        }
        let selected = index == app.selected;
        if selected {
            selected_line = Some(lines.len());
        }
        let line = match *item {
            Item::Connect(client) => client_line(
                theme,
                selected,
                app.connect[client],
                &app.clients[client],
                name_width,
                "MCP + shared skill",
                width,
            ),
            Item::Guidance(client) => client_line(
                theme,
                selected,
                app.guidance[client],
                &app.clients[client],
                name_width,
                "Guidance",
                width,
            ),
            Item::Service => toggle_line(theme, selected, app.start, "Start user service", width),
            Item::Adopt => toggle_line(
                theme,
                selected,
                app.adopt,
                "Adopt exact existing entries",
                width,
            ),
            Item::Shims => shims_line(theme, selected, app.shims, width),
            Item::Path => {
                let label = match &app.shell {
                    Some(shell) => format!("Add shims to PATH in .{shell}rc"),
                    None => "Add shims to PATH".to_owned(),
                };
                toggle_line(theme, selected, app.path, &label, width)
            }
        };
        lines.push(line);
    }
    (lines, selected_line)
}

fn review_option_line(theme: Theme, label: &str, on: bool, width: usize) -> Line<'static> {
    let (value, style) = if on {
        ("On", theme.mint_bold())
    } else {
        ("Off", theme.muted())
    };
    let spans = vec![
        Span::raw("  "),
        Span::styled(format!("{label}: "), theme.text()),
        Span::styled(value.to_owned(), style),
    ];
    padded_line(spans, width, Style::default())
}

fn build_review_lines(app: &App, width: usize) -> (Vec<Line<'static>>, Option<usize>) {
    let theme = app.theme;
    let mut lines = Vec::new();
    lines.push(section_line(theme, Section::Clients));
    if app.clients.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No supported clients were supplied.".to_owned(),
            theme.muted(),
        )));
    } else {
        let name_width = app
            .clients
            .iter()
            .map(|client| client.name.chars().count())
            .max()
            .unwrap_or(8)
            .clamp(8, 16);
        for (index, client) in app.clients.iter().enumerate() {
            let mut parts = Vec::new();
            if app.connect[index] {
                parts.push("MCP + shared skill");
            }
            if app.guidance[index] {
                parts.push("Guidance");
            }
            let selected = !parts.is_empty();
            let symbol = if selected { "●" } else { "○" };
            let symbol_style = if selected {
                theme.mint_bold()
            } else {
                theme.slate()
            };
            let name_style = if selected {
                theme.text_bold()
            } else {
                theme.muted()
            };
            let detail = if selected {
                parts.join(" · ")
            } else {
                "not selected".to_owned()
            };
            let detail_style = if selected {
                theme.text()
            } else {
                theme.muted()
            };
            let detected = if client.detected {
                "detected"
            } else {
                "not detected"
            };
            let detected_style = if client.detected {
                theme.mint()
            } else {
                theme.muted()
            };
            let spans = vec![
                Span::styled(format!("  {symbol} "), symbol_style),
                Span::styled(
                    format!("{:<width$}  ", client.name, width = name_width),
                    name_style,
                ),
                Span::styled(detail, detail_style),
                Span::styled(format!("  ({detected})"), detected_style),
            ];
            lines.push(padded_line(spans, width, Style::default()));
        }
    }
    lines.push(section_line(theme, Section::Entries));
    if app.offline {
        lines.push(review_option_line(
            theme,
            "Start user service",
            app.start,
            width,
        ));
    } else {
        lines.push(Line::from(Span::styled(
            "  Start user service: unavailable (daemon online)".to_owned(),
            theme.muted(),
        )));
    }
    lines.push(review_option_line(
        theme,
        "Adopt exact existing entries",
        app.adopt,
        width,
    ));
    lines.push(section_line(theme, Section::Shims));
    let shims_on = app.shims != ShimsProfile::Off;
    let shims_style = if shims_on {
        theme.mint_bold()
    } else {
        theme.muted()
    };
    lines.push(Line::from(vec![
        Span::raw("  "),
        Span::styled("Shims profile: ".to_owned(), theme.muted()),
        Span::styled(app.shims.label().to_owned(), shims_style),
    ]));
    if let Some(shell) = &app.shell {
        lines.push(review_option_line(
            theme,
            &format!("Add shims to PATH in .{shell}rc"),
            app.path,
            width,
        ));
        if app.path && !shims_on {
            lines.push(Line::from(Span::styled(
                "  Note: PATH is on while shims are Off; the preview shows effective changes."
                    .to_owned(),
                theme.amber_bold(),
            )));
        }
    } else {
        lines.push(Line::from(Span::styled(
            "  PATH integration: unavailable (no supported shell)".to_owned(),
            theme.muted(),
        )));
    }
    lines.push(Line::from(Span::styled(
        "  Nothing is written yet. Preview and confirmation follow.".to_owned(),
        theme.mint(),
    )));
    (lines, None)
}

fn selected_hint(app: &App) -> String {
    match app.selected_item() {
        Some(Item::Connect(index)) => {
            let name = app
                .clients
                .get(index)
                .map(|client| client.name.as_str())
                .unwrap_or("client");
            if app.offline {
                format!("Connect {name} via local MCP + shared skill. Start the daemon if offline.")
            } else {
                format!("Connect {name} via local MCP + shared skill; previews before writing.")
            }
        }
        Some(Item::Guidance(index)) => {
            let name = app
                .clients
                .get(index)
                .map(|client| client.name.as_str())
                .unwrap_or("client");
            format!("Guidance for {name} only; independent of MCP and other clients.")
        }
        Some(Item::Service) => {
            "Start the per-user Puffkip service; previewed and confirmed separately.".to_owned()
        }
        Some(Item::Adopt) => {
            "Accept exact identical existing entries from earlier setup; previews first.".to_owned()
        }
        Some(Item::Shims) => {
            "Cycle shims: Off, Standard, Extended. Standard covers common build tools.".to_owned()
        }
        Some(Item::Path) => match &app.shell {
            Some(shell) => format!("Add the managed shim directory to PATH in ~/.{shell}rc."),
            None => String::new(),
        },
        None => String::new(),
    }
}

fn hints_line(theme: Theme, mode: Mode) -> Line<'static> {
    let key = theme.cyan_bold();
    let desc = theme.muted();
    let sep = theme.slate();
    let mut spans = vec![Span::raw(" ")];
    let items: Vec<(&str, &str)> = match mode {
        Mode::Checklist => vec![
            ("↑/↓", " move"),
            ("Space", " toggle"),
            ("Enter", " review"),
            ("q/Esc", " abort"),
        ],
        Mode::Review => vec![
            ("↑/↓", " scroll"),
            ("←/Bksp", " edit"),
            ("Enter", " confirm"),
            ("q/Esc", " abort"),
        ],
    };
    for (index, (key_label, description)) in items.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  · ".to_owned(), sep));
        }
        spans.push(Span::styled(key_label.to_owned(), key));
        spans.push(Span::styled(description.to_owned(), desc));
    }
    Line::from(spans)
}

fn render_footer(frame: &mut ratatui::Frame<'_>, app: &App, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme;
    let mut lines = vec![hints_line(theme, app.mode)];
    if area.height >= 2 {
        let hint = match app.mode {
            Mode::Checklist => selected_hint(app),
            Mode::Review => {
                "Review only · the coordinator previews changes and asks before applying anything."
                    .to_owned()
            }
        };
        lines.push(Line::from(Span::styled(format!(" {hint}"), theme.muted())));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::theme::{AMBER, CYAN, INK, MINT, PETROL, SLATE, color_enabled};
    use ratatui::{
        backend::TestBackend,
        style::{Color, Modifier},
    };
    use std::{ffi::OsStr, fs, path::Path};

    fn clients() -> Vec<(String, bool)> {
        vec![
            ("claude".to_owned(), false),
            ("codex".to_owned(), true),
            ("codex-active".to_owned(), true),
            ("opencode".to_owned(), false),
            ("pi".to_owned(), true),
        ]
    }

    fn many_clients(count: usize) -> Vec<(String, bool)> {
        (0..count)
            .map(|index| (format!("client-{index:02}"), index % 2 == 0))
            .collect()
    }

    fn test_app(offline: bool, shell: Option<&str>) -> App {
        App::new(Theme::plain(), &clients(), offline, shell)
    }

    fn press(app: &mut App, code: KeyCode) -> KeyOutcome {
        handle_key(app, KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn space(app: &mut App) -> KeyOutcome {
        press(app, KeyCode::Char(' '))
    }

    fn focus(app: &mut App, item: Item) {
        app.selected = app
            .items
            .iter()
            .position(|candidate| *candidate == item)
            .expect("synthetic item exists");
    }

    fn render_text(app: &mut App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("synthetic test terminal");
        terminal
            .draw(|frame| render(frame, app))
            .expect("synthetic draw");
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..height {
            for x in 0..width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    fn tree(root: &Path) -> Vec<(String, Vec<u8>)> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            let mut entries: Vec<_> = fs::read_dir(dir)
                .expect("synthetic directory")
                .map(|entry| entry.expect("synthetic entry"))
                .collect();
            entries.sort_by_key(|entry| entry.path());
            for entry in entries {
                let path = entry.path();
                let relative = path
                    .strip_prefix(root)
                    .expect("entry below root")
                    .to_string_lossy()
                    .into_owned();
                if entry.file_type().expect("synthetic type").is_dir() {
                    out.push((format!("{relative}/"), Vec::new()));
                    walk(root, &path, out);
                } else {
                    out.push((relative, fs::read(&path).expect("synthetic file")));
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out
    }

    #[test]
    fn initial_choices_are_all_off_and_include_codex_active() {
        let app = test_app(true, Some("zsh"));
        assert_eq!(
            app.items,
            vec![
                Item::Connect(0),
                Item::Guidance(0),
                Item::Connect(1),
                Item::Guidance(1),
                Item::Connect(2),
                Item::Guidance(2),
                Item::Connect(3),
                Item::Guidance(3),
                Item::Connect(4),
                Item::Guidance(4),
                Item::Service,
                Item::Adopt,
                Item::Shims,
                Item::Path,
            ]
        );
        assert_eq!(app.choices(), Choices::default());
        assert_eq!(app.mode, Mode::Checklist);
        assert_eq!(app.selected, 0);
        assert!(
            app.clients
                .iter()
                .any(|client| client.name == "codex-active" && client.detected)
        );
    }

    #[test]
    fn service_is_only_offered_offline_and_path_only_for_a_shell() {
        let online = App::new(Theme::plain(), &clients(), false, Some("bash"));
        assert!(!online.items.contains(&Item::Service));
        assert!(online.items.contains(&Item::Path));
        assert!(!online.choices().start);

        let no_shell = App::new(Theme::plain(), &clients(), true, None);
        assert!(no_shell.items.contains(&Item::Service));
        assert!(!no_shell.items.contains(&Item::Path));
        assert!(!no_shell.choices().path);

        let empty_shell = App::new(Theme::plain(), &clients(), false, Some(""));
        assert!(!empty_shell.items.contains(&Item::Path));
    }

    #[test]
    fn toggles_stay_independent_and_review_returns_explicit_choices() {
        let mut app = test_app(true, Some("zsh"));
        focus(&mut app, Item::Connect(1));
        assert_eq!(space(&mut app), KeyOutcome::Changed);
        focus(&mut app, Item::Guidance(2));
        assert_eq!(space(&mut app), KeyOutcome::Changed);
        assert_eq!(app.choices().clients, vec!["codex".to_owned()]);
        assert_eq!(app.choices().instructions, vec!["codex-active".to_owned()]);

        focus(&mut app, Item::Service);
        space(&mut app);
        focus(&mut app, Item::Adopt);
        space(&mut app);
        focus(&mut app, Item::Shims);
        assert_eq!(app.choices().shims, None);
        space(&mut app);
        assert_eq!(app.choices().shims.as_deref(), Some("standard"));
        space(&mut app);
        assert_eq!(app.choices().shims.as_deref(), Some("extended"));
        space(&mut app);
        assert_eq!(app.choices().shims, None);
        space(&mut app);
        space(&mut app);
        assert_eq!(app.choices().shims.as_deref(), Some("extended"));
        focus(&mut app, Item::Path);
        space(&mut app);

        assert_eq!(press(&mut app, KeyCode::Enter), KeyOutcome::Changed);
        assert_eq!(app.mode, Mode::Review);
        let outcome = press(&mut app, KeyCode::Enter);
        let KeyOutcome::Submit(choices) = outcome else {
            panic!("expected submit, got {outcome:?}");
        };
        assert_eq!(choices.clients, vec!["codex".to_owned()]);
        assert_eq!(choices.instructions, vec!["codex-active".to_owned()]);
        assert!(choices.start);
        assert!(choices.adopt);
        assert_eq!(choices.shims.as_deref(), Some("extended"));
        assert!(choices.path);
    }

    #[test]
    fn arrows_space_review_and_abort_behave() {
        let mut app = test_app(true, Some("bash"));
        assert_eq!(press(&mut app, KeyCode::Up), KeyOutcome::Unchanged);
        assert_eq!(app.selected, 0);
        assert_eq!(press(&mut app, KeyCode::Down), KeyOutcome::Changed);
        assert_eq!(app.selected, 1);
        assert_eq!(press(&mut app, KeyCode::End), KeyOutcome::Changed);
        assert_eq!(app.selected, app.items.len() - 1);
        assert_eq!(press(&mut app, KeyCode::Down), KeyOutcome::Unchanged);
        assert_eq!(press(&mut app, KeyCode::Home), KeyOutcome::Changed);
        assert_eq!(app.selected, 0);
        assert_eq!(press(&mut app, KeyCode::PageDown), KeyOutcome::Changed);
        assert_eq!(app.selected, 5);
        assert_eq!(press(&mut app, KeyCode::PageUp), KeyOutcome::Changed);
        assert_eq!(app.selected, 0);

        assert_eq!(press(&mut app, KeyCode::Enter), KeyOutcome::Changed);
        assert_eq!(app.mode, Mode::Review);
        assert_eq!(press(&mut app, KeyCode::Left), KeyOutcome::Changed);
        assert_eq!(app.mode, Mode::Checklist);
        assert_eq!(press(&mut app, KeyCode::Enter), KeyOutcome::Changed);
        assert_eq!(press(&mut app, KeyCode::Backspace), KeyOutcome::Changed);
        assert_eq!(app.mode, Mode::Checklist);
        assert_eq!(press(&mut app, KeyCode::Char('q')), KeyOutcome::Abort);

        let mut escaped = test_app(true, Some("bash"));
        assert_eq!(press(&mut escaped, KeyCode::Esc), KeyOutcome::Abort);

        let mut review_esc = test_app(true, Some("bash"));
        press(&mut review_esc, KeyCode::Enter);
        assert_eq!(press(&mut review_esc, KeyCode::Esc), KeyOutcome::Abort);

        let mut review_quit = test_app(true, Some("bash"));
        press(&mut review_quit, KeyCode::Enter);
        assert_eq!(
            press(&mut review_quit, KeyCode::Char('q')),
            KeyOutcome::Abort
        );
    }

    #[test]
    fn renders_branded_checklist_at_80x24_with_detected_states() {
        let mut app = App::new(Theme::default(), &clients(), true, Some("zsh"));
        let text = render_text(&mut app, 80, 24);
        assert!(text.contains("▂▄▆█"));
        assert!(text.contains("Puffkip"));
        assert!(text.contains("setup checklist"));
        assert!(text.contains("daemon offline"));
        assert!(text.contains("CLIENT INTEGRATIONS"));
        assert!(text.contains("codex-active"));
        assert!(text.contains("detected"));
        assert!(text.contains("not detected"));
        assert!(text.contains("MCP + shared skill"));
        assert!(text.contains("Guidance"));
        assert!(text.contains("Start user service"));
        assert!(text.contains("Adopt exact existing entries"));
        assert!(text.contains("Shims profile"));
        assert!(text.contains("[ Off ]"));
        assert!(text.contains("Standard"));
        assert!(text.contains("Extended"));
        assert!(text.contains("Add shims to PATH in .zshrc"));
        assert!(text.contains("Space"));
        assert!(text.contains("Enter"));
        assert!(text.contains("q/Esc"));
        assert_eq!(app.viewport.total, 17);
        assert_eq!(app.viewport.offset, 0);
        assert_eq!(app.viewport.visible, 18);

        let mut online = App::new(Theme::default(), &clients(), false, Some("bash"));
        let text = render_text(&mut online, 80, 24);
        assert!(text.contains("daemon online"));
        assert!(!text.contains("Start user service"));
        assert!(text.contains("Add shims to PATH in .bashrc"));

        focus(&mut online, Item::Connect(1));
        space(&mut online);
        focus(&mut online, Item::Guidance(1));
        space(&mut online);
        press(&mut online, KeyCode::Enter);
        let review = render_text(&mut online, 80, 24);
        assert!(review.contains("Review selections"));
        assert!(review.contains("MCP + shared skill · Guidance"));
        assert!(review.contains("Start user service: unavailable (daemon online)"));
        assert!(review.contains("Adopt exact existing entries: Off"));
        assert!(review.contains("Shims profile: Off"));
        assert!(review.contains("Add shims to PATH in .bashrc: Off"));
        assert!(review.contains("Nothing is written yet"));
        assert!(review.contains("Enter confirm"));
    }

    #[test]
    fn scrolls_to_keep_selection_visible_at_80x24_and_small_sizes() {
        let mut app = App::new(Theme::plain(), &many_clients(8), true, Some("bash"));
        let initial = render_text(&mut app, 80, 24);
        assert!(initial.contains("CLIENT INTEGRATIONS"));
        assert!(initial.contains("client-00"));
        assert!(initial.contains("rows "));
        assert!(app.viewport.total > app.viewport.visible);
        assert_eq!(app.viewport.offset, 0);

        assert_eq!(press(&mut app, KeyCode::End), KeyOutcome::Changed);
        let last = render_text(&mut app, 80, 24);
        assert!(last.contains("Add shims to PATH in .bashrc"));
        assert!(!last.contains("client-00"));
        assert!(app.scroll > 0);
        assert_eq!(app.viewport.offset, app.scroll);

        let compact = render_text(&mut app, 80, 10);
        assert!(compact.contains("Add shims to PATH in .bashrc"));
        assert!(compact.contains("Enter"));
        let _ = render_text(&mut app, 20, 4);
        let _ = render_text(&mut app, 1, 1);
        let _ = render_text(&mut app, 0, 0);

        let mut review = App::new(Theme::plain(), &many_clients(8), true, Some("bash"));
        press(&mut review, KeyCode::Enter);
        let _ = render_text(&mut review, 80, 14);
        assert!(review.viewport.total > review.viewport.visible);
        assert_eq!(press(&mut review, KeyCode::Down), KeyOutcome::Changed);
        assert_eq!(review.review_scroll, 1);
        assert_eq!(press(&mut review, KeyCode::End), KeyOutcome::Changed);
        assert_eq!(review.review_scroll, review.viewport.max_scroll());
        let bottom = render_text(&mut review, 80, 14);
        assert!(bottom.contains("Nothing is written yet"));
        assert_eq!(press(&mut review, KeyCode::Home), KeyOutcome::Changed);
        assert_eq!(review.review_scroll, 0);
    }

    #[test]
    fn theme_matches_dashboard_palette_and_no_color_collapses_styles() {
        assert!(color_enabled(None));
        assert!(color_enabled(Some(OsStr::new(""))));
        assert!(!color_enabled(Some(OsStr::new("1"))));
        assert!(terminal_attached(true, true));
        assert!(!terminal_attached(true, false));
        assert!(!terminal_attached(false, true));
        assert!(!terminal_attached(false, false));

        assert_eq!(CYAN, Color::Rgb(100, 206, 231));
        assert_eq!(MINT, Color::Rgb(105, 223, 179));
        assert_eq!(AMBER, Color::Rgb(244, 188, 107));
        assert_eq!(SLATE, Color::Rgb(92, 118, 148));
        assert_eq!(PETROL, Color::Rgb(16, 54, 72));

        let color = Theme::default();
        assert_eq!(color.cyan().fg, Some(CYAN));
        assert_eq!(color.mint().fg, Some(MINT));
        assert_eq!(color.amber_bold().fg, Some(AMBER));
        assert_eq!(color.border().fg, Some(SLATE));
        assert_eq!(color.selected().bg, Some(PETROL));
        assert_eq!(color.selected().fg, Some(INK));

        let plain = Theme::plain();
        assert_eq!(plain.cyan(), Style::default());
        assert_eq!(plain.mint(), Style::default());
        assert_eq!(
            plain.amber_bold(),
            Style::default().add_modifier(Modifier::BOLD)
        );
        assert_eq!(plain.border(), Style::default());
        assert_eq!(
            plain.selected(),
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        );
        assert_eq!(plain.selected().bg, None);

        let mut colored = App::new(Theme::default(), &clients(), true, Some("zsh"));
        let mut plain_app = App::new(Theme::plain(), &clients(), true, Some("zsh"));
        assert_eq!(
            render_text(&mut colored, 80, 24),
            render_text(&mut plain_app, 80, 24)
        );
    }

    #[test]
    fn synthetic_tempdir_home_stays_untouched_through_selection_and_review() {
        let temp = tempfile::tempdir().expect("synthetic tempdir");
        let home = temp.path();
        fs::create_dir_all(home.join(".codex")).expect("synthetic codex directory");
        fs::write(home.join(".codex/config.toml"), "[mcp_servers]\n").expect("synthetic config");
        fs::write(home.join(".zshrc"), "# synthetic rc\n").expect("synthetic rc");
        let before = tree(home);
        let synthetic = vec![
            ("codex".to_owned(), home.join(".codex").is_dir()),
            ("codex-active".to_owned(), true),
        ];
        let mut app = App::new(Theme::plain(), &synthetic, true, Some("zsh"));

        focus(&mut app, Item::Connect(0));
        space(&mut app);
        focus(&mut app, Item::Guidance(1));
        space(&mut app);
        focus(&mut app, Item::Service);
        space(&mut app);
        focus(&mut app, Item::Adopt);
        space(&mut app);
        focus(&mut app, Item::Shims);
        space(&mut app);
        space(&mut app);
        focus(&mut app, Item::Path);
        space(&mut app);
        let _ = render_text(&mut app, 80, 24);
        assert_eq!(press(&mut app, KeyCode::Enter), KeyOutcome::Changed);
        let review = render_text(&mut app, 80, 24);
        assert!(review.contains("MCP + shared skill"));
        assert!(review.contains("Guidance"));
        assert!(review.contains("Shims profile: Extended"));
        assert!(review.contains("Add shims to PATH in .zshrc: On"));
        let outcome = press(&mut app, KeyCode::Enter);
        let KeyOutcome::Submit(choices) = outcome else {
            panic!("expected submit, got {outcome:?}");
        };
        assert_eq!(choices.clients, vec!["codex".to_owned()]);
        assert_eq!(choices.instructions, vec!["codex-active".to_owned()]);
        assert!(choices.start);
        assert!(choices.adopt);
        assert_eq!(choices.shims.as_deref(), Some("extended"));
        assert!(choices.path);

        assert_eq!(tree(home), before);
        assert_eq!(fs::read_dir(home).expect("synthetic home").count(), 2);
        assert!(!home.join(".puffkip").exists());
        assert!(!home.join(".local").exists());
    }
}
