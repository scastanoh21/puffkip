//! Read-only Ratatui browser for the R23 aggregate read model.
//!
//! The browser only presents the already-safe labels and aliases carried by
//! [`crate::views::View`]. It never displays raw group keys, identifiers or
//! paths, and it never mixes managed reservations with observed external RSS.

use crate::dashboard::theme::{Theme, is_action_key};
use crate::views::{Group, Item, Observed, View};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph},
};

const GROUP_ORDER: [&str; 4] = ["agent", "session", "project", "worktree"];

const GIB: u64 = 1024 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;
const KIB: u64 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Groups,
    Jobs,
}

/// Interactive group browser over the R23 read model.
pub(crate) struct Browser {
    /// Active grouping dimension: `agent`, `session`, `project` or `worktree`.
    pub group_by: String,
    /// Opaque group key chosen with Enter, or `None` when unfiltered.
    pub filter: Option<String>,
    color: bool,
    level: Level,
    selected_group: usize,
    selected_job: usize,
    detail_scroll: usize,
}

impl Browser {
    pub(crate) fn new(color: bool) -> Self {
        Self {
            group_by: "session".to_owned(),
            filter: None,
            color,
            level: Level::Groups,
            selected_group: 0,
            selected_job: 0,
            detail_scroll: 0,
        }
    }

    /// Handle one key event. Returns `true` when the browser should close.
    pub(crate) fn key(&mut self, key: KeyEvent, view: &View) -> bool {
        if !is_action_key(&key) {
            return false;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return true;
        }

        let groups_len = view.groups.len();
        if groups_len == 0 {
            self.selected_group = 0;
        } else if self.selected_group >= groups_len {
            self.selected_group = groups_len - 1;
        }

        if !matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
            self.detail_scroll = 0;
        }
        match key.code {
            KeyCode::PageUp => self.detail_scroll = self.detail_scroll.saturating_sub(4),
            KeyCode::PageDown => self.detail_scroll = self.detail_scroll.saturating_add(4),
            KeyCode::Char('q') => return true,
            KeyCode::Left | KeyCode::Right if self.level == Level::Groups => {
                let current = GROUP_ORDER
                    .iter()
                    .position(|name| *name == self.group_by)
                    .unwrap_or(1);
                let next = if key.code == KeyCode::Right {
                    (current + 1) % GROUP_ORDER.len()
                } else {
                    (current + GROUP_ORDER.len() - 1) % GROUP_ORDER.len()
                };
                self.group_by = GROUP_ORDER[next].to_owned();
                self.selected_group = 0;
                self.selected_job = 0;
            }
            KeyCode::Up => match self.level {
                Level::Groups => {
                    if groups_len > 0 {
                        self.selected_group = (self.selected_group + groups_len - 1) % groups_len;
                        self.selected_job = 0;
                    }
                }
                Level::Jobs => {
                    let len = jobs_for_group(
                        view,
                        &self.group_by,
                        self.filter.as_deref(),
                        self.selected_group,
                    )
                    .len();
                    if len > 0 {
                        self.selected_job = (self.selected_job + len - 1) % len;
                    } else {
                        self.selected_job = 0;
                    }
                }
            },
            KeyCode::Down => match self.level {
                Level::Groups => {
                    if groups_len > 0 {
                        self.selected_group = (self.selected_group + 1) % groups_len;
                        self.selected_job = 0;
                    }
                }
                Level::Jobs => {
                    let len = jobs_for_group(
                        view,
                        &self.group_by,
                        self.filter.as_deref(),
                        self.selected_group,
                    )
                    .len();
                    if len > 0 {
                        self.selected_job = (self.selected_job + 1) % len;
                    } else {
                        self.selected_job = 0;
                    }
                }
            },
            KeyCode::Enter => {
                if let (Level::Groups, Some(group)) =
                    (self.level, view.groups.get(self.selected_group))
                {
                    self.filter = Some(group.key.clone());
                    self.level = Level::Jobs;
                    self.selected_job = 0;
                }
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.filter = None;
                self.level = Level::Groups;
                self.selected_job = 0;
            }
            KeyCode::Esc => match self.level {
                Level::Jobs => {
                    self.level = Level::Groups;
                    self.filter = None;
                    self.selected_job = 0;
                    return false;
                }
                Level::Groups => {
                    if self.filter.is_some() {
                        self.filter = None;
                        return false;
                    }
                    return true;
                }
            },
            _ => {}
        }
        false
    }

    /// Render the browser into the supplied frame area.
    pub(crate) fn render(&mut self, f: &mut Frame, view: &View) {
        let area = f.area();
        if area.width == 0 || area.height == 0 {
            return;
        }
        let theme = Theme::new(self.color);

        let groups_len = view.groups.len();
        if groups_len == 0 {
            self.selected_group = 0;
        } else if self.selected_group >= groups_len {
            self.selected_group = groups_len - 1;
        }
        let job_len = jobs_for_group(
            view,
            &self.group_by,
            self.filter.as_deref(),
            self.selected_group,
        )
        .len();
        if job_len == 0 {
            self.selected_job = 0;
        } else if self.selected_job >= job_len {
            self.selected_job = job_len - 1;
        }

        let header_height = if view.notice.is_some() { 2 } else { 1 };
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(header_height),
                Constraint::Min(0),
                Constraint::Length(1),
            ])
            .split(area);

        self.render_header(f, chunks[0], view, theme);
        match self.level {
            Level::Groups => self.render_groups(f, chunks[1], view, theme),
            Level::Jobs => self.render_jobs(f, chunks[1], view, theme),
        }
        let help = match self.level {
            Level::Groups => "Up/Down group  Left/Right group by  Enter jobs  r reset  Esc close",
            Level::Jobs => "Up/Down job  PgUp/PgDn details  r reset filter  Esc back",
        };
        f.render_widget(Paragraph::new(Line::styled(help, theme.muted())), chunks[2]);
    }

    fn render_header(&self, f: &mut Frame, area: Rect, view: &View, theme: Theme) {
        let filter = match self.filter.as_deref() {
            Some(key) => view
                .groups
                .iter()
                .find(|group| group.key == key)
                .map(|group| group.label.clone())
                .unwrap_or_else(|| "active".to_owned()),
            None => "none".to_owned(),
        };
        let mut lines = vec![Line::from(vec![
            Span::styled("Groups", theme.mint_bold()),
            Span::styled(format!("  by {}", self.group_by), theme.cyan()),
            Span::styled(format!("  Filter: {filter}"), theme.muted()),
            Span::styled(format!("  {} groups", view.groups.len()), theme.muted()),
        ])];
        if let Some(notice) = &view.notice {
            lines.push(Line::styled(
                format!("Notice: {notice}"),
                theme.amber_bold(),
            ));
        }
        f.render_widget(Paragraph::new(lines), area);
    }

    fn render_groups(&self, f: &mut Frame, area: Rect, view: &View, theme: Theme) {
        if area.height == 0 {
            return;
        }
        let observed_height = if area.height >= 26 {
            6
        } else {
            4.min(area.height)
        };
        let groups_height = area.height.saturating_sub(observed_height);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(groups_height),
                Constraint::Length(observed_height),
            ])
            .split(area);

        let groups_inner_width = chunks[0].width.saturating_sub(2);
        let mut end = 0usize;
        let mut group_lines: Vec<Line<'static>> = Vec::new();
        if view.groups.is_empty() {
            group_lines.push(Line::styled("No groups reported.", theme.muted()));
        } else {
            for (index, group) in view.groups.iter().enumerate() {
                let selected = index == self.selected_group && self.level == Level::Groups;
                group_lines.extend(group_row_lines(group, selected, groups_inner_width, theme));
                if selected {
                    end = group_lines.len()
                }
            }
        }
        let cap = chunks[0].height.saturating_sub(2) as usize;
        group_lines.drain(..end.saturating_sub(cap));
        render_section(f, chunks[0], "Groups", group_lines, theme);

        let observed_inner_width = chunks[1].width.saturating_sub(2);
        render_section(
            f,
            chunks[1],
            "Observed external",
            observed_lines(&view.observed, observed_inner_width, theme),
            theme,
        );
    }

    fn render_jobs(&self, f: &mut Frame, area: Rect, view: &View, theme: Theme) {
        if area.height == 0 {
            return;
        }
        let jobs = jobs_for_group(
            view,
            &self.group_by,
            self.filter.as_deref(),
            self.selected_group,
        );
        let selected_group_label = view
            .groups
            .iter()
            .find(|g| Some(&g.key) == self.filter.as_ref())
            .map(|group| group.label.as_str())
            .unwrap_or("Group");
        let desired_list = jobs.len().saturating_add(2) as u16;
        let max_list = (area.height / 3).max(4);
        let list_height = desired_list.clamp(4, max_list).min(area.height);
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(list_height), Constraint::Min(0)])
            .split(area);

        let mut job_lines: Vec<Line<'static>> = Vec::new();
        if jobs.is_empty() {
            job_lines.push(Line::styled("No jobs in this group.", theme.muted()));
        } else {
            let skip =
                (self.selected_job + 1).saturating_sub(list_height.saturating_sub(2) as usize);
            for (index, item) in jobs.iter().enumerate().skip(skip) {
                let selected = index == self.selected_job;
                let style = if selected {
                    Theme::reversed()
                } else {
                    theme.text()
                };
                let marker = if selected { "> " } else { "  " };
                let phase = phase_label(&item.phase);
                job_lines.push(Line::styled(
                    format!(
                        "{marker}#{}  {}  {}  Request {}",
                        item.ticket,
                        item.work,
                        phase,
                        format_bytes(item.bytes)
                    ),
                    style,
                ));
            }
        }
        render_section(
            f,
            chunks[0],
            &format!("Jobs · {selected_group_label}"),
            job_lines,
            theme,
        );

        let mut detail_lines: Vec<Line<'static>> = Vec::new();
        match jobs.get(self.selected_job) {
            Some(item) => detail_lines.extend(job_detail_lines(item, theme)),
            None => detail_lines.push(Line::styled("No job selected.", theme.muted())),
        }
        let max = detail_lines
            .len()
            .saturating_sub(chunks[1].height.saturating_sub(2) as usize);
        detail_lines.drain(..self.detail_scroll.min(max));
        render_section(f, chunks[1], "Job detail", detail_lines, theme);
    }
}

fn jobs_for_group<'a>(
    view: &'a View,
    _dimension: &str,
    filter: Option<&str>,
    selected_group: usize,
) -> Vec<&'a Item> {
    let Some(key) = filter.or_else(|| view.groups.get(selected_group).map(|g| g.key.as_str()))
    else {
        return vec![];
    };
    view.jobs
        .iter()
        .filter(|item| item.group_key == key)
        .collect()
}

fn phase_label(phase: &str) -> String {
    let trimmed = phase.trim();
    if trimmed.is_empty() {
        "UNKNOWN".to_owned()
    } else {
        trimmed.to_ascii_uppercase()
    }
}

fn labeled(prefix: &str, value: &str) -> String {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("unknown") {
        return format!("{prefix} unknown");
    }
    if value
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    {
        return value.to_owned();
    }
    format!("{prefix} {value}")
}

fn branch_at_enqueue(branch: &str) -> String {
    let value = branch.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("unknown") || value == "-" || value == "—" {
        return "Branch at enqueue unknown".to_owned();
    }
    let prefix = "Branch at enqueue";
    if value
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    {
        return value.to_owned();
    }
    if let Some(rest) = value
        .strip_prefix("Branch ")
        .or_else(|| value.strip_prefix("branch "))
    {
        return format!("Branch at enqueue {}", rest.trim());
    }
    format!("Branch at enqueue {value}")
}

fn current_branch(value: Option<&str>) -> String {
    let Some(value) = value
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("unknown"))
    else {
        return "Current branch unknown".to_owned();
    };
    let prefix = "Current branch";
    if value
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    {
        return value.to_owned();
    }
    if let Some(rest) = value
        .strip_prefix("Branch ")
        .or_else(|| value.strip_prefix("branch "))
    {
        return format!("Current branch {}", rest.trim());
    }
    format!("Current branch {value}")
}

fn format_unit(bytes: u64, unit: u64, label: &str) -> String {
    let cents = (u128::from(bytes) * 100 + u128::from(unit) / 2) / u128::from(unit);
    let whole = cents / 100;
    let fraction = cents % 100;
    if fraction == 0 {
        format!("{whole} {label}")
    } else {
        let mut text = format!("{fraction:02}");
        while text.ends_with('0') {
            text.pop();
        }
        format!("{whole}.{text} {label}")
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= GIB {
        format_unit(bytes, GIB, "GiB")
    } else if bytes >= MIB {
        format_unit(bytes, MIB, "MiB")
    } else if bytes >= KIB {
        format_unit(bytes, KIB, "KiB")
    } else {
        format!("{bytes} B")
    }
}

fn format_optional_bytes(value: Option<u64>) -> String {
    value
        .map(format_bytes)
        .unwrap_or_else(|| "unknown".to_owned())
}

fn format_age(age_ms: Option<u64>) -> String {
    age_ms
        .map(|age| format!("{age} ms"))
        .unwrap_or_else(|| "unknown".to_owned())
}

fn group_row_lines(
    group: &Group,
    selected: bool,
    inner_width: u16,
    theme: Theme,
) -> Vec<Line<'static>> {
    let marker = if selected { "> " } else { "  " };
    let style = if selected {
        Theme::reversed()
    } else {
        theme.text()
    };
    let reserved = format_bytes(group.reserved_bytes);
    let rss = format_optional_bytes(group.rss_bytes);
    let single = format!(
        "{marker}{}  queued {}  running {}  uncertain {}  reserved {}  tree RSS {}",
        group.label, group.queued, group.running, group.uncertain, reserved, rss
    );
    let mut lines = if single.chars().count() as u16 <= inner_width {
        vec![Line::styled(single, style)]
    } else {
        vec![
            Line::styled(
                format!(
                    "{marker}{}  queued {}  running {}  uncertain {}",
                    group.label, group.queued, group.running, group.uncertain
                ),
                style,
            ),
            Line::styled(format!("  reserved {}  tree RSS {}", reserved, rss), style),
        ]
    };
    if let Some(io) = &group.io {
        lines.push(Line::styled(format!("  {}", io.line()), theme.muted()));
    }
    lines
}

fn observed_lines(observed: &Observed, inner_width: u16, theme: Theme) -> Vec<Line<'static>> {
    let coverage = if observed.coverage.trim().is_empty() {
        "unknown"
    } else {
        observed.coverage.trim()
    };
    let count = observed
        .count
        .map(|value| value.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    let rss = format_optional_bytes(observed.rss_bytes);
    let age = format_age(observed.age_ms);
    let uncertain = observed
        .uncertain
        .map(|value| value.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    let single = format!(
        "coverage {coverage}  count {count}  observed tree RSS {rss}  sample age {age}  uncertain {uncertain}"
    );
    if single.chars().count() as u16 <= inner_width {
        vec![Line::styled(single, theme.muted())]
    } else {
        vec![
            Line::styled(
                format!("coverage {coverage}  count {count}  uncertain {uncertain}"),
                theme.muted(),
            ),
            Line::styled(
                format!("observed tree RSS {rss}  sample age {age}"),
                theme.muted(),
            ),
        ]
    }
}

fn job_detail_lines(item: &Item, theme: Theme) -> Vec<Line<'static>> {
    let phase = phase_label(&item.phase);
    let session = labeled("Session", &item.session);
    let terminal = labeled("Terminal", &item.terminal);
    let project = labeled("Project", &item.project);
    let worktree = labeled("Worktree", &item.worktree);
    let enqueue_branch = branch_at_enqueue(&item.branch);
    let current = current_branch(item.current_branch.as_deref());
    let blocker = if item.reason.trim().is_empty() {
        "No blocker reported".to_owned()
    } else {
        item.reason.trim().to_owned()
    };

    let mut lines = vec![
        Line::styled(
            format!(
                "#{}  {}  {}  Managed  Request {}",
                item.ticket,
                item.work,
                phase,
                format_bytes(item.bytes)
            ),
            theme.text(),
        ),
        Line::styled(
            format!(
                "{} → {}  {}  {}",
                item.agent, item.launcher, session, terminal
            ),
            theme.text(),
        ),
        Line::styled(
            format!("{project}  {worktree}  {enqueue_branch}"),
            theme.text(),
        ),
        Line::styled(blocker, theme.amber()),
        Line::styled(format!("{current}  Local lookup only"), theme.muted()),
    ];

    if let Some(io) = &item.io {
        lines.push(Line::styled(io.line(), theme.muted()));
    }
    let evidence: Vec<&String> = item
        .evidence
        .iter()
        .filter(|entry| !entry.trim().is_empty())
        .collect();
    if evidence.is_empty() {
        lines.push(Line::styled("Confidence: unknown", theme.muted()));
    } else {
        for entry in evidence {
            lines.push(Line::styled(entry.trim().to_owned(), theme.muted()));
        }
    }

    lines.push(Line::styled(
        format!(
            "tree RSS {}  sample age {}",
            format_optional_bytes(item.rss_bytes),
            format_age(item.age_ms)
        ),
        theme.muted(),
    ));
    lines
}

fn render_section(f: &mut Frame, area: Rect, title: &str, lines: Vec<Line<'static>>, theme: Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme.slate())
        .title(Line::from(Span::styled(
            format!(" {title} "),
            theme.cyan_bold(),
        )));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    f.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer, style::Color};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn sample_view() -> View {
        View {
            groups: vec![
                Group {
                    io: Some(crate::usage::Io::demo()),
                    key: "opaque-session-key-a".to_owned(),
                    label: "Session S-7K".to_owned(),
                    queued: 2,
                    running: 1,
                    uncertain: 1,
                    reserved_bytes: 5 * GIB,
                    rss_bytes: Some(1536 * MIB),
                },
                Group {
                    io: None,
                    key: "opaque-session-key-b".to_owned(),
                    label: "Session T-2F".to_owned(),
                    queued: 0,
                    running: 1,
                    uncertain: 0,
                    reserved_bytes: 2 * GIB,
                    rss_bytes: None,
                },
            ],
            jobs: vec![
                Item {
                    duplicate_of: None,
                    group_key: "opaque-session-key-a".into(),
                    io: None,
                    ticket: 42,
                    work: "typecheck".to_owned(),
                    phase: "queued".to_owned(),
                    bytes: 5 * GIB,
                    agent: "Claude Code".to_owned(),
                    launcher: "Herdr Core".to_owned(),
                    session: "Session S-7K".to_owned(),
                    terminal: "Terminal T-2F".to_owned(),
                    project: "Project P-3Q".to_owned(),
                    worktree: "Worktree W-9M".to_owned(),
                    branch: "B-4A".to_owned(),
                    current_branch: Some("B-8N".to_owned()),
                    evidence: vec![
                        "Agent declared · medium confidence".to_owned(),
                        "Launcher verified · high confidence".to_owned(),
                    ],
                    reason: "Waiting for memory    3 GiB available after the protected margin"
                        .to_owned(),
                    rss_bytes: Some(512 * MIB),
                    age_ms: Some(1200),
                },
                Item {
                    duplicate_of: None,
                    group_key: "opaque-session-key-a".into(),
                    io: None,
                    ticket: 43,
                    work: "lint".to_owned(),
                    phase: "running".to_owned(),
                    bytes: 3 * GIB,
                    agent: "Codex".to_owned(),
                    launcher: "Orca".to_owned(),
                    session: "Session S-7K".to_owned(),
                    terminal: "Terminal T-2F".to_owned(),
                    project: "Project P-3Q".to_owned(),
                    worktree: "Worktree W-9M".to_owned(),
                    branch: "B-4A".to_owned(),
                    current_branch: Some("B-4A".to_owned()),
                    evidence: vec!["Agent declared · high confidence".to_owned()],
                    reason: "Running".to_owned(),
                    rss_bytes: Some(1024 * MIB),
                    age_ms: Some(900),
                },
            ],
            observed: Observed {
                coverage: "partial".to_owned(),
                count: Some(1),
                rss_bytes: Some(768 * MIB),
                age_ms: Some(2500),
                uncertain: Some(1),
            },
            notice: None,
        }
    }

    fn render(browser: &mut Browser, view: &View, width: u16, height: u16) -> (String, Buffer) {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("synthetic test terminal");
        terminal
            .draw(|frame| browser.render(frame, view))
            .expect("synthetic draw");
        let buffer = terminal.backend().buffer().clone();
        let mut text = String::new();
        for y in 0..height {
            for x in 0..width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        (text, buffer)
    }

    fn assert_no_color(buffer: &Buffer) {
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let cell = &buffer[(x, y)];
                assert_eq!(cell.fg, Color::Reset, "fg color at {x},{y}");
                assert_eq!(cell.bg, Color::Reset, "bg color at {x},{y}");
            }
        }
    }

    fn has_color(buffer: &Buffer) -> bool {
        let mut found = false;
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let cell = &buffer[(x, y)];
                if cell.fg != Color::Reset || cell.bg != Color::Reset {
                    found = true;
                }
            }
        }
        found
    }

    #[test]
    fn defaults_and_group_cycle() {
        let view = sample_view();
        let mut browser = Browser::new(false);
        assert_eq!(browser.group_by, "session");
        assert_eq!(browser.filter, None);
        assert!(!browser.key(key(KeyCode::Right), &view));
        assert_eq!(browser.group_by, "project");
        assert!(!browser.key(key(KeyCode::Right), &view));
        assert_eq!(browser.group_by, "worktree");
        assert!(!browser.key(key(KeyCode::Right), &view));
        assert_eq!(browser.group_by, "agent");
        assert!(!browser.key(key(KeyCode::Right), &view));
        assert_eq!(browser.group_by, "session");
        assert!(!browser.key(key(KeyCode::Left), &view));
        assert_eq!(browser.group_by, "agent");
    }

    #[test]
    fn enter_filter_selection_back_and_close() {
        let view = sample_view();
        let mut browser = Browser::new(false);
        assert!(!browser.key(key(KeyCode::Down), &view));
        assert!(!browser.key(key(KeyCode::Enter), &view));
        assert_eq!(browser.filter.as_deref(), Some("opaque-session-key-b"));
        assert!(!browser.key(key(KeyCode::Down), &view));
        assert!(!browser.key(key(KeyCode::Esc), &view));
        assert_eq!(browser.filter, None);
        assert!(browser.key(key(KeyCode::Esc), &view));

        let mut browser = Browser::new(false);
        assert!(!browser.key(key(KeyCode::Enter), &view));
        assert_eq!(browser.filter.as_deref(), Some("opaque-session-key-a"));
        assert!(!browser.key(key(KeyCode::Char('r')), &view));
        assert_eq!(browser.filter, None);
        browser.filter = Some("opaque-session-key-a".to_owned());
        assert!(!browser.key(key(KeyCode::Esc), &view));
        assert_eq!(browser.filter, None);
        assert!(browser.key(key(KeyCode::Esc), &view));
    }

    #[test]
    fn groups_render_80x24_and_120x36_without_color() {
        let view = sample_view();
        let mut browser = Browser::new(false);
        for (width, height) in [(80, 24), (120, 36)] {
            let (text, buffer) = render(&mut browser, &view, width, height);
            assert!(text.contains("Groups"));
            assert!(text.contains("by session"));
            assert!(text.contains("Session S-7K"));
            assert!(text.contains("Session T-2F"));
            assert!(text.contains("queued 2"));
            assert!(text.contains("running 1"));
            assert!(text.contains("uncertain 1"));
            assert!(text.contains("reserved 5 GiB"));
            assert!(text.contains("tree RSS 1.5 GiB"));
            assert!(text.contains("tree RSS unknown"));
            assert!(text.contains("Observed external"));
            assert!(text.contains("I/O R 8192 W 4096 B / 500 ms · demo · complete"));
            assert!(text.contains("coverage partial"));
            assert!(text.contains("observed tree RSS 768 MiB"));
            assert!(text.contains("sample age 2500 ms"));
            assert!(!text.contains("opaque-session-key"));
            assert_no_color(&buffer);
        }
    }

    #[test]
    fn observed_unknown_values_are_explicit() {
        let mut view = sample_view();
        view.observed = Observed {
            coverage: "unknown".to_owned(),
            count: None,
            rss_bytes: None,
            age_ms: None,
            uncertain: None,
        };
        let mut browser = Browser::new(false);
        let (text, _) = render(&mut browser, &view, 80, 24);
        assert!(text.contains("coverage unknown"));
        assert!(text.contains("count unknown"));
        assert!(text.contains("uncertain unknown"));
        assert!(text.contains("observed tree RSS unknown"));
        assert!(text.contains("sample age unknown"));
    }

    #[test]
    fn job_detail_has_essential_lines_branch_confidence_and_blocker() {
        let view = sample_view();
        let mut browser = Browser::new(false);
        assert!(!browser.key(key(KeyCode::Enter), &view));
        let (text, buffer) = render(&mut browser, &view, 80, 24);
        assert!(text.contains("Groups"));
        assert!(text.contains("#42"));
        assert!(text.contains("typecheck"));
        assert!(text.contains("QUEUED"));
        assert!(text.contains("Managed"));
        assert!(text.contains("Request 5 GiB"));
        assert!(text.contains("Claude Code → Herdr Core"));
        assert!(text.contains("Session S-7K"));
        assert!(text.contains("Terminal T-2F"));
        assert!(text.contains("Project P-3Q"));
        assert!(text.contains("Worktree W-9M"));
        assert!(text.contains("Branch at enqueue B-4A"));
        assert!(text.contains("Waiting for memory"));
        assert!(text.contains("3 GiB available after the protected margin"));
        assert!(text.contains("Current branch B-8N"));
        assert!(text.contains("Local lookup only"));
        assert!(text.contains("Agent declared · medium confidence"));
        assert!(text.contains("Launcher verified · high confidence"));
        assert!(text.contains("tree RSS 512 MiB"));
        assert!(!text.contains("Session Session"));
        assert!(!text.contains("opaque-session-key"));
        assert_no_color(&buffer);

        let lines: Vec<&str> = text.lines().collect();
        let first = lines
            .iter()
            .find(|line| line.contains("#42") && line.contains("Managed"))
            .expect("first essential line");
        assert!(first.contains("QUEUED"));
        assert!(first.contains("Request 5 GiB"));
        let second = lines
            .iter()
            .find(|line| line.contains("Claude Code → Herdr Core"))
            .expect("second essential line");
        assert!(second.contains("Session S-7K"));
        assert!(second.contains("Terminal T-2F"));
        let third = lines
            .iter()
            .find(|line| line.contains("Branch at enqueue B-4A"))
            .expect("third essential line");
        assert!(third.contains("Project P-3Q"));
        assert!(third.contains("Worktree W-9M"));
        let fourth = lines
            .iter()
            .find(|line| line.contains("Waiting for memory"))
            .expect("fourth essential line");
        assert!(fourth.contains("3 GiB available after the protected margin"));

        let (wide, _) = render(&mut browser, &view, 120, 36);
        assert!(wide.contains("Branch at enqueue B-4A"));
        assert!(wide.contains("Current branch B-8N"));
        assert!(wide.contains("QUEUED"));
    }

    #[test]
    fn down_selects_first_then_second_job_in_open_group() {
        let view = sample_view();
        let mut browser = Browser::new(false);
        assert!(!browser.key(key(KeyCode::Enter), &view));
        let (first, _) = render(&mut browser, &view, 80, 24);
        assert!(first.contains("> #42"));
        assert!(first.contains("#42  typecheck  QUEUED"));
        assert!(!browser.key(key(KeyCode::Down), &view));
        let (second, _) = render(&mut browser, &view, 80, 24);
        assert!(second.contains("> #43"));
        assert!(second.contains("#43  lint  RUNNING"));
        assert!(second.contains("Agent declared · high confidence"));
        assert!(!browser.key(key(KeyCode::Up), &view));
        let (back, _) = render(&mut browser, &view, 80, 24);
        assert!(back.contains("> #42"));
    }

    #[test]
    fn unknown_enqueue_branch_stays_unknown_with_current_branch() {
        let mut view = sample_view();
        view.jobs[0].branch.clear();
        view.jobs[0].current_branch = Some("B-8N".to_owned());
        let mut browser = Browser::new(false);
        assert!(!browser.key(key(KeyCode::Enter), &view));
        let (text, _) = render(&mut browser, &view, 80, 24);
        assert!(text.contains("Branch at enqueue unknown"));
        assert!(text.contains("Current branch B-8N"));
        assert!(!text.contains("Branch at enqueue B-8N"));
    }

    #[test]
    fn color_mode_uses_accents_and_notice_is_visible() {
        let mut view = sample_view();
        view.notice = Some("Synthetic refresh complete".to_owned());
        let mut browser = Browser::new(true);
        let (text, buffer) = render(&mut browser, &view, 120, 36);
        assert!(text.contains("Notice: Synthetic refresh complete"));
        assert!(has_color(&buffer));
    }
}
